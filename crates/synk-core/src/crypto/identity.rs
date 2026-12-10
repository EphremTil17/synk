use std::fmt;
use std::fs;
use std::path::Path;

use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair, PKCS_ED25519};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

use super::sha256;
use crate::error::{SynkError, SynkResult};
use crate::fsutil::write_atomic;

const CERT_FILE: &str = "device.crt.der";
const KEY_FILE: &str = "device.key.der";
const LEGACY_CERT_FILE: &str = "device.crt";
const LEGACY_KEY_FILE: &str = "device.key";

/// Ed25519 identity keypair + self-signed X.509 certificate for a Synk device.
///
/// Holds the DER certificate and a private key already checked to be usable for signing, so a corrupt
/// key fails at load rather than on the first connection.
pub struct DeviceIdentity {
    pub cert_der: CertificateDer<'static>,
    pub(crate) key_der: PrivateKeyDer<'static>,
    pub fingerprint_sha256: [u8; 32],
}

impl Clone for DeviceIdentity {
    fn clone(&self) -> Self {
        Self {
            cert_der: self.cert_der.clone(),
            key_der: self.key_der.clone_key(),
            fingerprint_sha256: self.fingerprint_sha256,
        }
    }
}

impl fmt::Debug for DeviceIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceIdentity")
            .field("fingerprint", &self.fingerprint_hex())
            .field("key", &"<redacted>")
            .finish()
    }
}

impl DeviceIdentity {
    /// Generate a brand-new Ed25519 device identity certificate.
    pub fn generate(device_id: &str) -> SynkResult<Self> {
        let key_pair = KeyPair::generate_for(&PKCS_ED25519).map_err(|err| {
            SynkError::Crypto(format!("failed to generate Ed25519 keypair: {err}"))
        })?;

        let mut params = CertificateParams::new(vec![format!("{device_id}.synk.local")])
            .map_err(|err| SynkError::Crypto(format!("failed to build cert params: {err}")))?;

        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, device_id);
        params.distinguished_name = dn;

        let cert = params
            .self_signed(&key_pair)
            .map_err(|err| SynkError::Crypto(format!("failed to self-sign certificate: {err}")))?;

        Self::from_der(cert.der().to_vec(), key_pair.serialize_der())
    }

    /// Reconstruct an identity from a DER certificate and a PKCS#8 DER private key.
    ///
    /// Rejects a key rustls cannot sign with, so a corrupt file fails here rather than on every accept.
    pub fn from_der(cert_der: Vec<u8>, key_der: Vec<u8>) -> SynkResult<Self> {
        let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_der));
        rustls::crypto::ring::sign::any_supported_type(&key_der)
            .map_err(|err| SynkError::Crypto(format!("unusable device private key: {err}")))?;
        let fingerprint_sha256 = sha256(&cert_der);
        Ok(Self {
            cert_der: CertificateDer::from(cert_der),
            key_der,
            fingerprint_sha256,
        })
    }

    /// Load the identity stored in `dir` as DER, converting legacy PEM files once, or create and save a
    /// new one when the directory holds none.
    ///
    /// `save` writes the certificate last, so it marks a complete identity: a key without it is an
    /// interrupted first save that nothing was ever paired with, and is replaced. A certificate
    /// without its key (or half a legacy pair) is an error: regenerating would silently break every
    /// existing pairing.
    pub fn load_or_create(dir: &Path, device_id: &str) -> SynkResult<Self> {
        let cert_path = dir.join(CERT_FILE);
        let key_path = dir.join(KEY_FILE);

        match (cert_path.exists(), key_path.exists()) {
            (true, true) => return Self::from_der(fs::read(&cert_path)?, fs::read(&key_path)?),
            (false, _) => {}
            (true, false) => return Err(partial_identity(dir)),
        }

        let legacy_cert = dir.join(LEGACY_CERT_FILE);
        let legacy_key = dir.join(LEGACY_KEY_FILE);
        match (legacy_cert.exists(), legacy_key.exists()) {
            (true, true) => {
                let identity =
                    Self::from_legacy_pem(&fs::read(&legacy_cert)?, &fs::read(&legacy_key)?)?;
                identity.save(dir)?;
                let _ = fs::remove_file(&legacy_cert);
                let _ = fs::remove_file(&legacy_key);
                Ok(identity)
            }
            (false, false) => {
                let created = Self::generate(device_id)?;
                created.save(dir)?;
                Ok(created)
            }
            _ => Err(partial_identity(dir)),
        }
    }

    fn from_legacy_pem(cert_pem: &[u8], key_pem: &[u8]) -> SynkResult<Self> {
        let cert = CertificateDer::from_pem_slice(cert_pem).map_err(|err| {
            SynkError::Crypto(format!("legacy certificate PEM is invalid: {err}"))
        })?;
        let key = PrivateKeyDer::from_pem_slice(key_pem).map_err(|err| {
            SynkError::Crypto(format!("legacy private key PEM is invalid: {err}"))
        })?;
        Self::from_der(cert.to_vec(), key.secret_der().to_vec())
    }

    /// Write both DER files atomically, key first and certificate last (the commit marker that
    /// `load_or_create` relies on), restricting the key to its owner on Unix.
    fn save(&self, dir: &Path) -> SynkResult<()> {
        let key_path = dir.join(KEY_FILE);
        write_atomic(&key_path, self.key_der.secret_der())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600))?;
        }
        write_atomic(&dir.join(CERT_FILE), self.cert_der.as_ref())?;
        Ok(())
    }

    /// Hex-encoded SHA-256 fingerprint for display or persistence.
    pub fn fingerprint_hex(&self) -> String {
        hex::encode(self.fingerprint_sha256)
    }
}

fn partial_identity(dir: &Path) -> SynkError {
    SynkError::Crypto(format!(
        "partial device identity in {}: exactly one of the certificate and key files exists; \
         restore the missing file or remove both to create a new identity (existing pairings will break)",
        dir.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("synk-identity-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn leftovers(dir: &Path) -> usize {
        fs::read_dir(dir)
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .contains(".tmp-")
            })
            .count()
    }

    fn write_legacy_pem(dir: &Path) -> [u8; 32] {
        let key_pair = KeyPair::generate_for(&PKCS_ED25519).unwrap();
        let cert = CertificateParams::new(vec!["legacy.synk.local".to_string()])
            .unwrap()
            .self_signed(&key_pair)
            .unwrap();
        fs::write(dir.join(LEGACY_CERT_FILE), cert.pem()).unwrap();
        fs::write(dir.join(LEGACY_KEY_FILE), key_pair.serialize_pem()).unwrap();
        sha256(cert.der())
    }

    #[test]
    fn create_then_reload_keeps_the_fingerprint() {
        let dir = temp_dir("create");
        let first = DeviceIdentity::load_or_create(&dir, "dev-1").unwrap();
        assert!(dir.join(CERT_FILE).exists() && dir.join(KEY_FILE).exists());
        let second = DeviceIdentity::load_or_create(&dir, "ignored").unwrap();
        assert_eq!(first.fingerprint_sha256, second.fingerprint_sha256);
        assert_eq!(leftovers(&dir), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_pem_converts_once_and_keeps_the_pin() {
        let dir = temp_dir("legacy");
        let pem_fingerprint = write_legacy_pem(&dir);

        let converted = DeviceIdentity::load_or_create(&dir, "ignored").unwrap();
        assert_eq!(converted.fingerprint_sha256, pem_fingerprint);
        assert!(dir.join(CERT_FILE).exists() && dir.join(KEY_FILE).exists());
        assert!(!dir.join(LEGACY_CERT_FILE).exists() && !dir.join(LEGACY_KEY_FILE).exists());

        let reloaded = DeviceIdentity::load_or_create(&dir, "ignored").unwrap();
        assert_eq!(reloaded.fingerprint_sha256, pem_fingerprint);
        assert_eq!(leftovers(&dir), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_key_left_by_an_interrupted_first_save_is_replaced() {
        let dir = temp_dir("interrupted");
        fs::write(dir.join(KEY_FILE), b"half-written key").unwrap();
        let created = DeviceIdentity::load_or_create(&dir, "dev").unwrap();
        let reloaded = DeviceIdentity::load_or_create(&dir, "dev").unwrap();
        assert_eq!(reloaded.fingerprint_sha256, created.fingerprint_sha256);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_interrupted_legacy_conversion_converts_again() {
        let dir = temp_dir("interrupted-legacy");
        let pem_fingerprint = write_legacy_pem(&dir);
        fs::write(dir.join(KEY_FILE), b"half-written key").unwrap();
        let identity = DeviceIdentity::load_or_create(&dir, "dev").unwrap();
        assert_eq!(identity.fingerprint_sha256, pem_fingerprint);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn partial_identity_is_an_error_and_leaves_files_untouched() {
        for keep in [CERT_FILE, LEGACY_CERT_FILE, LEGACY_KEY_FILE] {
            let dir = temp_dir(&format!("partial-{keep}"));
            fs::write(dir.join(keep), b"original bytes").unwrap();

            let err = DeviceIdentity::load_or_create(&dir, "dev").unwrap_err();
            assert!(matches!(err, SynkError::Crypto(_)), "{keep}: {err}");
            assert_eq!(fs::read(dir.join(keep)).unwrap(), b"original bytes");
            assert_eq!(
                fs::read_dir(&dir).unwrap().count(),
                1,
                "{keep}: nothing may be created"
            );
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn corrupt_key_is_rejected_at_load() {
        let dir = temp_dir("corrupt");
        let good = DeviceIdentity::generate("dev").unwrap();
        fs::write(dir.join(CERT_FILE), good.cert_der.as_ref()).unwrap();
        fs::write(dir.join(KEY_FILE), b"not a key").unwrap();
        assert!(DeviceIdentity::load_or_create(&dir, "dev").is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn debug_never_prints_the_key() {
        let identity = DeviceIdentity::generate("dbg").unwrap();
        let shown = format!("{identity:?}");
        assert!(shown.contains("redacted"));
        assert!(!shown.contains(&hex::encode(identity.key_der.secret_der())));
    }

    #[test]
    #[cfg(unix)]
    fn key_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("mode");
        DeviceIdentity::load_or_create(&dir, "dev").unwrap();
        let mode = fs::metadata(dir.join(KEY_FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        let _ = fs::remove_dir_all(&dir);
    }
}
