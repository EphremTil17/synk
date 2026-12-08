use std::collections::HashSet;
use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature, CryptoProvider};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{ClientConfig, DigitallySignedStruct, DistinguishedName, Error as TlsError, ServerConfig, SignatureScheme};

use crate::error::{SynkError, SynkResult};

use super::identity::{pem_to_der, sha256_bytes, DeviceIdentity};

/// Controls whether TLS accepts only pinned peers or allows an initial TOFU pairing handshake.
#[derive(Debug, Clone)]
pub enum PeerTrustMode {
    /// Strict production mode: peer certificate SHA-256 fingerprint must be in this pinned set.
    Pinned(HashSet<[u8; 32]>),
    /// Pairing mode only: accepts any valid self-signed cert so the 6-digit SAS code can be verified.
    PairingOnly,
}

/// Returns the `ring` TLS crypto provider (chosen for lean, zero-CMake cross-compilation
/// across both Windows MSVC and Android NDK).
#[allow(deprecated)]
fn ring_provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Build a mutual TLS 1.3 `ServerConfig` backed by `ring` and Synk's TOFU cert verifier.
pub fn build_server_config(
    identity: &DeviceIdentity,
    trust_mode: PeerTrustMode,
) -> SynkResult<Arc<ServerConfig>> {
    let provider = ring_provider();
    let cert_chain = vec![CertificateDer::from(identity.cert_der.clone())];
    let private_key = parse_private_key(&identity.key_pem)?;

    let verifier = Arc::new(SynkCertVerifier {
        trust_mode,
        provider: Arc::clone(&provider),
    });

    let config = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|err| SynkError::Crypto(format!("TLS 1.3 server init failed: {err}")))?
        .with_client_cert_verifier(verifier)
        .with_single_cert(cert_chain, private_key)
        .map_err(|err| SynkError::Crypto(format!("invalid server cert/key: {err}")))?;

    Ok(Arc::new(config))
}

/// Build a mutual TLS 1.3 `ClientConfig` backed by `ring` and Synk's TOFU cert verifier.
pub fn build_client_config(
    identity: &DeviceIdentity,
    trust_mode: PeerTrustMode,
) -> SynkResult<Arc<ClientConfig>> {
    let provider = ring_provider();
    let cert_chain = vec![CertificateDer::from(identity.cert_der.clone())];
    let private_key = parse_private_key(&identity.key_pem)?;

    let verifier = Arc::new(SynkCertVerifier {
        trust_mode,
        provider: Arc::clone(&provider),
    });

    let config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|err| SynkError::Crypto(format!("TLS 1.3 client init failed: {err}")))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(cert_chain, private_key)
        .map_err(|err| SynkError::Crypto(format!("invalid client cert/key: {err}")))?;

    Ok(Arc::new(config))
}

fn parse_private_key(key_pem: &str) -> SynkResult<PrivateKeyDer<'static>> {
    let der = pem_to_der(key_pem)?;
    Ok(PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(der)))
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
                let fp = sha256_bytes(cert.as_ref());
                if allowed.contains(&fp) {
                    Ok(())
                } else {
                    Err(TlsError::General(format!(
                        "peer certificate fingerprint {} is not trusted",
                        hex::encode(fp)
                    )))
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
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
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
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}
