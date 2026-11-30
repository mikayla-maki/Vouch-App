//! Environment:
//! - `VOUCH_RELAY_HOST` (required): the hostname clients dial, e.g.
//!   `vouch-app.online`. Logins signed for any other name are rejected.
//! - `VOUCH_RELAY_DATA_DIR` (required): where `relay.sqlite` lives.
//! - `VOUCH_RELAY_BIND`: default `127.0.0.1:9443`.
//! - `VOUCH_RELAY_IDLE_DAYS`: default 180.
//! - `VOUCH_RELAY_MAX_CONNS`: default 1024.

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use tokio::net::TcpListener;
use vouch_relay::relay::Relay;
use vouch_relay::server::{Config, serve};
use vouch_relay::store::{Limits, Store};

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("vouch-relay: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let host = env::var("VOUCH_RELAY_HOST").map_err(|_| "VOUCH_RELAY_HOST is not set")?;
    let data_dir: PathBuf = env::var("VOUCH_RELAY_DATA_DIR")
        .map_err(|_| "VOUCH_RELAY_DATA_DIR is not set")?
        .into();
    let bind = env::var("VOUCH_RELAY_BIND").unwrap_or_else(|_| "127.0.0.1:9443".into());

    let mut config = Config::default();
    if let Ok(days) = env::var("VOUCH_RELAY_IDLE_DAYS") {
        config.idle_limit = Duration::from_secs(days.parse::<u64>()? * 24 * 60 * 60);
    }
    if let Ok(max) = env::var("VOUCH_RELAY_MAX_CONNS") {
        config.max_connections = max.parse()?;
    }

    std::fs::create_dir_all(&data_dir)?;
    let store = Store::open(&data_dir.join("relay.sqlite"), Limits::default())?;
    let listener = TcpListener::bind(&bind).await?;
    eprintln!("vouch-relay: serving {host} on {bind}");
    serve(listener, Relay::new(host, store), config).await?;
    Ok(())
}
