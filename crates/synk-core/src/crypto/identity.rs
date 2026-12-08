use std::fs;
use std::path::Path;

use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair, PKCS_ED25519};
use sha2::{Digest, Sha256};

use crate::error::{SynkError, SynkResult};

/// Ed25519 identity keypair + self-signed X.509 certificate for a Synk device.
#[derive(Debug, Clone)]
pub struct DeviceIdentity {
    pub cert_der: Vec<u8>,
    pub cert_pem: String,
    pub key_pem: String,
    pub fingerprint_sha256: [u8; 32],
}

impl DeviceIdentity {
    /// Generate a brand-new Ed25519 device identity certificate.
    pub fn generate(device_id: &str) -> SynkResult<Self> {
        let key_pair = KeyPair::generate_for(&PKCS_ED25519)
            .map_err(|err| SynkError::Crypto(format!("failed to generate Ed25519 keypair: {err}")))?;

        let mut params = CertificateParams::new(vec![format!("{device_id}.synk.local")])
            .map_err(|err| SynkError::Crypto(format!("failed to build cert params: {err}")))?;

        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, device_id);
        params.distinguished_name = dn;

        let cert = params
            .self_signed(&key_pair)
            .map_err(|err| SynkError::Crypto(format!("failed to self-sign certificate: {err}")))?;

        let cert_der = cert.der().to_vec();
        let cert_pem = cert.pem();
        let key_pem = key_pair.serialize_pem();
        let fingerprint_sha256 = sha256_bytes(&cert_der);

        Ok(Self {
            cert_der,
            cert_pem,
            key_pem,
            fingerprint_sha256,
        })
    }

    /// Load an existing identity from PEM files, or generate and save a new one.
    pub fn load_or_create(dir: &Path, device_id: &str) -> SynkResult<Self> {
        let cert_path = dir.join("device.crt");
        let key_path = dir.join("device.key");

        if cert_path.exists() && key_path.exists() {
            let cert_pem = fs::read_to_string(&cert_path)?;
            let key_pem = fs::read_to_string(&key_path)?;
            return Self::from_pem(cert_pem, key_pem);
        }

        let created = Self::generate(device_id)?;
        fs::create_dir_all(dir)?;
        fs::write(&cert_path, &created.cert_pem)?;
        fs::write(&key_path, &created.key_pem)?;
        Ok(created)
    }

    /// Reconstruct a `DeviceIdentity` from stored PEM strings.
    pub fn from_pem(cert_pem: String, key_pem: String) -> SynkResult<Self> {
        let cert_der = pem_to_der(&cert_pem)?;
        let fingerprint_sha256 = sha256_bytes(&cert_der);
        Ok(Self {
            cert_der,
            cert_pem,
            key_pem,
            fingerprint_sha256,
        })
    }

    /// Hex-encoded SHA-256 fingerprint for display or persistence.
    pub fn fingerprint_hex(&self) -> String {
        hex::encode(self.fingerprint_sha256)
    }
}

/// Compute SHA-256 hash of raw certificate DER bytes.
pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize().into()
}

/// Derive a deterministic 6-digit pairing verification code (SAS) from two peer fingerprints.
///
/// Order-independent: both Windows and Android compute the exact same 6-digit string.
pub fn derive_pairing_code(fp_a: &[u8; 32], fp_b: &[u8; 32]) -> String {
    let (first, second) = if fp_a <= fp_b {
        (fp_a, fp_b)
    } else {
        (fp_b, fp_a)
    };

    let mut hasher = Sha256::new();
    hasher.update(b"synk-sas-v1:");
    hasher.update(first);
    hasher.update(second);
    let digest = hasher.finalize();

    let raw = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]);
    let six_digits = raw % 1_000_000;
    format!("{six_digits:06}")
}

/// Minimal PEM-to-DER decoder for our own stored certificates (no extra crate needed).
pub(crate) fn pem_to_der(pem: &str) -> SynkResult<Vec<u8>> {
    let mut b64 = String::new();
    let mut inside = false;

    for line in pem.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("-----BEGIN ") {
            inside = true;
            continue;
        }
        if trimmed.starts_with("-----END ") {
            break;
        }
        if inside {
            b64.push_str(trimmed);
        }
    }

    decode_base64(&b64)
}

fn decode_base64(input: &str) -> SynkResult<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;

    for byte in input.bytes() {
        if byte == b'=' || byte.is_ascii_whitespace() {
            continue;
        }
        let val = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => {
                return Err(SynkError::Crypto(format!(
                    "invalid base64 byte in PEM: {byte}"
                )))
            }
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_identity_and_symmetric_pairing_code() {
        let a = DeviceIdentity::generate("win-host").expect("generate A");
        let b = DeviceIdentity::generate("pixel-10").expect("generate B");

        let code_ab = derive_pairing_code(&a.fingerprint_sha256, &b.fingerprint_sha256);
        let code_ba = derive_pairing_code(&b.fingerprint_sha256, &a.fingerprint_sha256);

        assert_eq!(code_ab.len(), 6);
        assert_eq!(code_ab, code_ba);
    }

    #[test]
    fn pem_roundtrip_preserves_fingerprint() {
        let original = DeviceIdentity::generate("roundtrip-id").expect("generate");
        let restored = DeviceIdentity::from_pem(original.cert_pem.clone(), original.key_pem.clone())
            .expect("from_pem");
        assert_eq!(original.cert_der, restored.cert_der);
        assert_eq!(original.fingerprint_sha256, restored.fingerprint_sha256);
    }
}
