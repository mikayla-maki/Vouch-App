//! The relay end to end, over real WebSockets on localhost.

use ed25519_dalek::{Signer, SigningKey};
use futures_util::{SinkExt, StreamExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use vouch_proto::{
    Address, ClientMsg, Entry, ErrorReason, ServerMsg, Signature, auth_payload, decode, encode,
};
use vouch_relay::relay::Relay;
use vouch_relay::server::{Config, serve};
use vouch_relay::store::{Limits, Store};

const HOST: &str = "relay.test";

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn start_relay() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let relay = Relay::new(HOST, Store::in_memory(Limits::default()).unwrap());
    tokio::spawn(serve(listener, relay, Config::default()));
    url
}

async fn send(socket: &mut Socket, msg: ClientMsg) {
    socket
        .send(Message::Binary(encode(&msg).into()))
        .await
        .unwrap();
}

async fn recv(socket: &mut Socket) -> ServerMsg {
    loop {
        match socket.next().await.expect("socket closed").unwrap() {
            Message::Binary(bytes) => return decode(&bytes).unwrap(),
            _ => continue,
        }
    }
}

async fn login(url: &str, seed: u8) -> (Socket, Address) {
    let key = SigningKey::from_bytes(&[seed; 32]);
    let address = Address(key.verifying_key().to_bytes());
    let (mut socket, _) = connect_async(url).await.unwrap();
    let ServerMsg::Challenge { nonce } = recv(&mut socket).await else {
        panic!("expected a challenge");
    };
    let signature = Signature(key.sign(&auth_payload(HOST, &nonce)).to_bytes());
    send(&mut socket, ClientMsg::Auth { address, signature }).await;
    assert!(matches!(recv(&mut socket).await, ServerMsg::Ready { .. }));
    (socket, address)
}

#[tokio::test]
async fn a_reader_follows_an_owner_across_two_sockets() {
    let url = start_relay().await;
    let (mut alice, alice_address) = login(&url, 1).await;
    let (mut bob, bob_address) = login(&url, 2).await;

    send(
        &mut alice,
        ClientMsg::SetGrant {
            reader: bob_address,
            blob: b"keys".to_vec(),
        },
    )
    .await;
    assert!(matches!(recv(&mut alice).await, ServerMsg::GrantSet { .. }));

    send(
        &mut bob,
        ClientMsg::Follow {
            owner: alice_address,
            cursor: None,
        },
    )
    .await;
    assert!(matches!(
        recv(&mut bob).await,
        ServerMsg::Following { head: 0, grant: Some(g), .. } if g == b"keys"
    ));

    send(
        &mut alice,
        ClientMsg::Append {
            blob: b"hello bob".to_vec(),
        },
    )
    .await;
    assert_eq!(
        recv(&mut bob).await,
        ServerMsg::Entries {
            owner: alice_address,
            entries: vec![Entry {
                seq: 1,
                blob: b"hello bob".to_vec()
            }],
        }
    );
}

#[tokio::test]
async fn garbage_gets_an_error_and_a_closed_socket() {
    let url = start_relay().await;
    let (mut socket, _) = connect_async(&url).await.unwrap();
    recv(&mut socket).await;
    socket
        .send(Message::Binary(b"not cbor".to_vec().into()))
        .await
        .unwrap();
    assert_eq!(
        recv(&mut socket).await,
        ServerMsg::Error {
            reason: ErrorReason::Malformed
        }
    );
    assert!(matches!(
        socket.next().await,
        None | Some(Ok(Message::Close(_))) | Some(Err(_))
    ));
}

#[tokio::test]
async fn a_protocol_error_closes_the_socket_after_saying_why() {
    let url = start_relay().await;
    let (mut socket, _) = connect_async(&url).await.unwrap();
    recv(&mut socket).await;
    send(&mut socket, ClientMsg::Delete { seq: 1 }).await;
    assert_eq!(
        recv(&mut socket).await,
        ServerMsg::Error {
            reason: ErrorReason::NotAuthenticated
        }
    );
    assert!(matches!(
        socket.next().await,
        None | Some(Ok(Message::Close(_))) | Some(Err(_))
    ));
}
