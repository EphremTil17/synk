use std::collections::HashSet;
use std::sync::{Arc, OnceLock};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature, CryptoProvider};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, DistinguishedName, Error as TlsError,
    ServerConfig, SignatureScheme,
};

use crate::error::{SynkError, SynkResult};

use super::identity::DeviceIdentity;
use super::sha256;

/// Controls whether TLS accepts only pinned peers or allows an initial TOFU pairing handshake.
#[derive(Debug, Clone)]
pub enum PeerTrustMode {
    /// Strict production mode: peer certificate SHA-256 fingerprint must be in this pinned set.
    Pinned(HashSet<[u8; 32]>),
    /// Pairing mode only: accepts any peer certificate that parses and whose handshake signature
    /// verifies; neither its self-signature nor its names or dates are checked. The 6-digit SAS
    /// code is what authenticates the peer.
    PairingOnly,
}

/// The only signature scheme Synk identities use (Ed25519), so the only one a peer may offer.
const SYNK_SCHEMES: [SignatureScheme; 1] = [SignatureScheme::ED25519];

/// Returns the `ring` TLS crypto provider (chosen for lean, zero-CMake cross-compilation
/// across both Windows MSVC and Android NDK).
#[expect(
    deprecated,
    reason = "rustls deprecates the ring provider for lacking post-quantum key exchange; Synk keeps ring on purpose (no CMake needed on MSVC or the Android NDK)"
)]
fn ring_provider() -> Arc<CryptoProvider> {
    static PROVIDER: OnceLock<Arc<CryptoProvider>> = OnceLock::new();
    Arc::clone(PROVIDER.get_or_init(|| Arc::new(rustls::crypto::ring::default_provider())))
}

/// Build a mutual TLS 1.3 `ServerConfig` backed by `ring` and Synk's TOFU cert verifier.
///
/// Issues no session tickets and keeps no session cache: a resumed handshake would skip the verifier.
pub fn build_server_config(
    identity: &DeviceIdentity,
    trust_mode: PeerTrustMode,
) -> SynkResult<Arc<ServerConfig>> {
    let provider = ring_provider();
    let verifier = Arc::new(SynkCertVerifier {
        trust_mode,
        provider: Arc::clone(&provider),
    });

    let mut config = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|err| SynkError::Crypto(format!("TLS 1.3 server init failed: {err}")))?
        .with_client_cert_verifier(verifier)
        .with_single_cert(
            vec![identity.cert_der.clone()],
            identity.key_der.clone_key(),
        )
        .map_err(|err| SynkError::Crypto(format!("invalid server cert/key: {err}")))?;
    config.send_tls13_tickets = 0;
    config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});

    Ok(Arc::new(config))
}

/// Build a mutual TLS 1.3 `ClientConfig` backed by `ring` and Synk's TOFU cert verifier.
///
/// Session resumption is disabled so every connection runs the pinning verifier.
pub fn build_client_config(
    identity: &DeviceIdentity,
    trust_mode: PeerTrustMode,
) -> SynkResult<Arc<ClientConfig>> {
    let provider = ring_provider();
    let verifier = Arc::new(SynkCertVerifier {
        trust_mode,
        provider: Arc::clone(&provider),
    });

    let mut config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|err| SynkError::Crypto(format!("TLS 1.3 client init failed: {err}")))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(
            vec![identity.cert_der.clone()],
            identity.key_der.clone_key(),
        )
        .map_err(|err| SynkError::Crypto(format!("invalid client cert/key: {err}")))?;
    config.resumption = rustls::client::Resumption::disabled();

    Ok(Arc::new(config))
}

#[derive(Debug)]
struct SynkCertVerifier {
    trust_mode: PeerTrustMode,
    provider: Arc<CryptoProvider>,
}

impl SynkCertVerifier {
    fn check_peer_cert(&self, cert: &CertificateDer<'_>) -> Result<(), TlsError> {
        match &self.trust_mode {
            PeerTrustMode::PairingOnly => Ok(()),
            PeerTrustMode::Pinned(allowed) => {
                let fp = sha256(cert.as_ref());
                if allowed.contains(&fp) {
                    Ok(())
                } else {
                    // Debug only: an unauthenticated peer can trigger this as often as it likes.
                    tracing::debug!(
                        "peer certificate fingerprint {} is not trusted",
                        hex::encode(fp)
                    );
                    // `transport::tcp_channel` classifies this variant as `PeerMismatch`.
                    Err(TlsError::InvalidCertificate(
                        CertificateError::ApplicationVerificationFailure,
                    ))
                }
            }
        }
    }
}

impl ServerCertVerifier for SynkCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        self.check_peer_cert(end_entity)?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        SYNK_SCHEMES.to_vec()
    }
}

impl ClientCertVerifier for SynkCertVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, TlsError> {
        self.check_peer_cert(end_entity)?;
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        SYNK_SCHEMES.to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_verifiers_offer_only_ed25519() {
        let verifier = SynkCertVerifier {
            trust_mode: PeerTrustMode::PairingOnly,
            provider: ring_provider(),
        };
        assert_eq!(
            ServerCertVerifier::supported_verify_schemes(&verifier),
            [SignatureScheme::ED25519]
        );
        assert_eq!(
            ClientCertVerifier::supported_verify_schemes(&verifier),
            [SignatureScheme::ED25519]
        );
    }

    #[test]
    fn server_config_issues_no_tickets() {
        let identity = DeviceIdentity::generate("srv").unwrap();
        let cfg = build_server_config(&identity, PeerTrustMode::PairingOnly).unwrap();
        assert_eq!(cfg.send_tls13_tickets, 0);
    }
}
