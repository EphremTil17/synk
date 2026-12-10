//! Shared helpers for the integration tests: loopback mTLS pairs and a scriptable pairing prompt.

#![expect(
    dead_code,
    reason = "each integration test crate uses a different subset of these helpers"
)]
#![expect(
    clippy::unwrap_used,
    reason = "integration-test helpers: a failed unwrap is a failed test"
)]

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use synk_core::crypto::{build_client_config, build_server_config, DeviceIdentity, PeerTrustMode};
use synk_core::session::PairingPrompt;
use synk_core::transport::{accept_mtls, connect_mtls, MtlsPeerStream};
use tokio::net::TcpListener;

pub(crate) struct Pair {
    pub phone: MtlsPeerStream,
    pub host: MtlsPeerStream,
}

fn mode(trusted: Option<[u8; 32]>) -> PeerTrustMode {
    match trusted {
        Some(fp) => PeerTrustMode::Pinned(HashSet::from([fp])),
        None => PeerTrustMode::PairingOnly,
    }
}

/// Connect `phone` to `host` over loopback mTLS. `phone_trusts_host` / `host_trusts_phone` choose
/// between a pinned verifier and the pairing-mode verifier on each side.
pub(crate) async fn connect_pair(
    phone_id: &DeviceIdentity,
    host_id: &DeviceIdentity,
    phone_trusts_host: bool,
    host_trusts_phone: bool,
) -> Pair {
    let server_cfg = build_server_config(
        host_id,
        mode(host_trusts_phone.then_some(phone_id.fingerprint_sha256)),
    )
    .unwrap();
    let client_cfg = build_client_config(
        phone_id,
        mode(phone_trusts_host.then_some(host_id.fingerprint_sha256)),
    )
    .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accept = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        accept_mtls(tcp, server_cfg).await.unwrap()
    });
    let phone = connect_mtls(addr, client_cfg).await.unwrap();
    Pair {
        phone,
        host: accept.await.unwrap(),
    }
}

/// A `PairingPrompt` that records what the user would see and answers with a fixed decision.
pub(crate) struct ScriptedPrompt {
    pub approve: bool,
    pub seen: Mutex<Vec<(String, String, String)>>,
}

impl ScriptedPrompt {
    pub(crate) fn new(approve: bool) -> Arc<Self> {
        Arc::new(Self {
            approve,
            seen: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn codes(&self) -> Vec<String> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.1.clone())
            .collect()
    }
}

impl PairingPrompt for ScriptedPrompt {
    fn confirm(
        &self,
        peer_name: &str,
        code: &str,
        fingerprint_short: &str,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + '_>> {
        self.seen.lock().unwrap().push((
            peer_name.to_owned(),
            code.to_owned(),
            fingerprint_short.to_owned(),
        ));
        let approve = self.approve;
        Box::pin(async move {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            approve
        })
    }
}
