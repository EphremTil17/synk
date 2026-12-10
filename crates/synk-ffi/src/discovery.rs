//! LAN discovery: listens for host beacons and forgets hosts that stop sending them. The engine
//! runs it only while no session is connected.

use std::future::{pending, Future};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use synk_core::discovery::{DiscoverySocket, DEFAULT_DISCOVERY_PORT};
use tokio::time::sleep;
use tracing::{debug, info, warn};

use crate::engine::Shared;

const BIND_RETRY: Duration = Duration::from_secs(5);

/// Starts the listener for `Shared`; the engine keeps one so that tests can swap it out.
pub(crate) type Runner = fn(Arc<Shared>) -> Pin<Box<dyn Future<Output = ()> + Send>>;

pub(crate) fn runner(shared: Arc<Shared>) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    Box::pin(run(shared))
}

async fn run(shared: Arc<Shared>) {
    let socket = loop {
        match DiscoverySocket::bind(DEFAULT_DISCOVERY_PORT) {
            Ok(socket) => break socket,
            Err(err) => {
                warn!(error = %err, "LAN discovery cannot bind its UDP port, retrying");
                sleep(BIND_RETRY).await;
            }
        }
    };
    info!(port = DEFAULT_DISCOVERY_PORT, "listening for host beacons");

    loop {
        tokio::select! {
            received = socket.recv_next() => match received {
                Ok(announcement) => shared.host_seen(announcement),
                Err(err) => debug!(error = %err, "ignored a malformed discovery packet"),
            },
            () = wait_until(shared.next_host_wake()) => shared.tick_hosts(),
        }
    }
}

/// Sleep until `deadline`; forever when there is none.
async fn wait_until(deadline: Option<Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at.into()).await,
        None => pending().await,
    }
}
