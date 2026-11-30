//! The WebSocket layer: moves bytes between sockets and [`Relay`].
//!
//! TLS is expected to be terminated in front of this (a reverse proxy).

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, StreamExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, mpsc};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use vouch_proto::{ClientMsg, ErrorReason, MAX_BLOB_LEN, ServerMsg, decode, encode};

use crate::relay::{ConnId, Output, Relay};

/// Room for the largest blob plus its envelope.
const MAX_CLIENT_MESSAGE: usize = MAX_BLOB_LEN + 1024;

const PURGE_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub max_connections: usize,
    /// A mailbox whose owner hasn't logged in for this long is dropped.
    pub idle_limit: Duration,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            max_connections: 1024,
            idle_limit: Duration::from_secs(180 * 24 * 60 * 60),
        }
    }
}

/// `None` tells the connection's task to close its socket.
type Outbox = mpsc::UnboundedSender<Option<ServerMsg>>;

struct Shared {
    relay: Relay,
    outboxes: HashMap<ConnId, Outbox>,
}

impl Shared {
    fn route(&self, outputs: Vec<Output>) {
        for output in outputs {
            let (conn, item) = match output {
                Output::Send(conn, msg) => (conn, Some(msg)),
                Output::Close(conn) => (conn, None),
            };
            if let Some(outbox) = self.outboxes.get(&conn) {
                // A closed outbox means that connection is already going away.
                let _ = outbox.send(item);
            }
        }
    }
}

pub async fn serve(listener: TcpListener, relay: Relay, config: Config) -> io::Result<()> {
    let shared = Arc::new(Mutex::new(Shared {
        relay,
        outboxes: HashMap::new(),
    }));
    let slots = Arc::new(Semaphore::new(config.max_connections));

    let purger = shared.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(PURGE_INTERVAL);
        loop {
            tick.tick().await;
            let cutoff = now() - config.idle_limit.as_secs() as i64;
            let purged = purger.lock().unwrap().relay.purge_idle(cutoff);
            if purged > 0 {
                eprintln!("purged {purged} idle mailboxes");
            }
        }
    });

    loop {
        // Waiting for a slot before accepting leaves excess connections in
        // the kernel's backlog instead of in our memory.
        let slot = slots.clone().acquire_owned().await.expect("never closed");
        let (stream, _) = listener.accept().await?;
        let shared = shared.clone();
        tokio::spawn(async move {
            connection(stream, shared).await;
            drop(slot);
        });
    }
}

async fn connection(stream: TcpStream, shared: Arc<Mutex<Shared>>) {
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_CLIENT_MESSAGE))
        .max_frame_size(Some(MAX_CLIENT_MESSAGE));
    let Ok(mut socket) = tokio_tungstenite::accept_async_with_config(stream, Some(config)).await
    else {
        return;
    };

    let (outbox, mut outgoing) = mpsc::unbounded_channel();
    let conn = {
        let mut shared = shared.lock().unwrap();
        let (conn, challenge) = shared.relay.connect();
        let _ = outbox.send(Some(challenge));
        shared.outboxes.insert(conn, outbox);
        conn
    };

    loop {
        tokio::select! {
            item = outgoing.recv() => match item {
                Some(Some(msg)) => {
                    if socket.send(Message::Binary(encode(&msg).into())).await.is_err() {
                        break;
                    }
                }
                Some(None) | None => break,
            },
            frame = socket.next() => match frame {
                Some(Ok(Message::Binary(bytes))) => match decode::<ClientMsg>(&bytes) {
                    Ok(msg) => {
                        let mut shared = shared.lock().unwrap();
                        let outputs = shared.relay.handle(conn, msg, now());
                        shared.route(outputs);
                    }
                    Err(_) => {
                        let error = ServerMsg::Error { reason: ErrorReason::Malformed };
                        let _ = socket.send(Message::Binary(encode(&error).into())).await;
                        break;
                    }
                },
                // Pings are answered by the library; text has no meaning here.
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(_)) => {}
            },
        }
    }

    {
        let mut shared = shared.lock().unwrap();
        shared.relay.disconnect(conn);
        shared.outboxes.remove(&conn);
    }
    let _ = socket.close(None).await;
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}
