use std::collections::HashSet;
use std::ffi::OsString;
use std::fmt::Write;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use synk_core::error::{SynkError, SynkResult};
use synk_core::fsutil::write_atomic;
use tracing::warn;

/// A paired peer device pinned by its Ed25519 certificate SHA-256 fingerprint.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct TrustedPeer {
    pub device_id: String,
    pub device_name: String,
    pub fingerprint_hex: String,
    pub paired_at_unix: u64,
}

impl TrustedPeer {
    /// The pinned certificate fingerprint; `None` when the stored hex is malformed.
    pub(crate) fn fingerprint(&self) -> Option<[u8; 32]> {
        parse_fingerprint(&self.fingerprint_hex)
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct TrustFile {
    #[serde(default)]
    peers: Vec<TrustedPeer>,
}

/// Persistent TOFU certificate pin store saved as human-readable TOML.
///
/// The set of pinned fingerprints is parsed once per change and cached, and `revision` changes
/// whenever it does, so callers can tell whether anything derived from it (a TLS config) is stale.
#[derive(Debug)]
pub(crate) struct TrustStore {
    path: PathBuf,
    peers: Vec<TrustedPeer>,
    fingerprints: HashSet<[u8; 32]>,
    revision: u64,
}

impl TrustStore {
    /// Load the store. A file that cannot be parsed is set aside as `<name>.corrupt` and the store
    /// starts empty (the devices have to be paired again), so a damaged file never blocks startup.
    pub(crate) fn load_or_create(path: PathBuf) -> SynkResult<Self> {
        let peers = match fs::read_to_string(&path) {
            Ok(raw) => match toml::from_str::<TrustFile>(&raw) {
                Ok(parsed) => parsed.peers,
                Err(err) => {
                    set_aside(&path, &err.to_string());
                    Vec::new()
                }
            },
            Err(err) if err.kind() == ErrorKind::NotFound => Vec::new(),
            Err(err) => return Err(err.into()),
        };
        let mut store = Self {
            path,
            peers,
            fingerprints: HashSet::new(),
            revision: 0,
        };
        store.refresh();
        Ok(store)
    }

    pub(crate) fn list(&self) -> Vec<TrustedPeer> {
        self.peers.clone()
    }

    pub(crate) const fn fingerprints(&self) -> &HashSet<[u8; 32]> {
        &self.fingerprints
    }

    pub(crate) fn contains(&self, fingerprint: &[u8; 32]) -> bool {
        self.fingerprints.contains(fingerprint)
    }

    /// Changes every time the set of pinned fingerprints changes.
    pub(crate) const fn revision(&self) -> u64 {
        self.revision
    }

    pub(crate) fn pin_peer(
        &mut self,
        device_id: String,
        device_name: String,
        fp: [u8; 32],
    ) -> SynkResult<()> {
        let fp_hex = to_hex(&fp);
        let previous = self.peers.clone();
        self.peers
            .retain(|p| p.fingerprint_hex != fp_hex && p.device_id != device_id);
        self.peers.push(TrustedPeer {
            device_id,
            device_name,
            fingerprint_hex: fp_hex,
            paired_at_unix: now_unix_secs(),
        });
        self.commit(previous)
    }

    /// Remove the peer with `device_id`, returning it when it was pinned.
    pub(crate) fn remove_by_id(&mut self, device_id: &str) -> SynkResult<Option<TrustedPeer>> {
        let Some(index) = self.peers.iter().position(|p| p.device_id == device_id) else {
            return Ok(None);
        };
        let previous = self.peers.clone();
        let removed = self.peers.remove(index);
        self.commit(previous)?;
        Ok(Some(removed))
    }

    /// Persist the new peer list; on failure the previous list stays in effect.
    fn commit(&mut self, previous: Vec<TrustedPeer>) -> SynkResult<()> {
        let saved = toml::to_string_pretty(&TrustFile {
            peers: self.peers.clone(),
        })
        .map_err(|err| SynkError::Config(format!("failed to serialize trust store: {err}")))
        .and_then(|body| Ok(write_atomic(&self.path, body.as_bytes())?));
        if saved.is_err() {
            self.peers = previous;
        }
        self.refresh();
        saved
    }

    fn refresh(&mut self) {
        self.fingerprints = self
            .peers
            .iter()
            .filter_map(TrustedPeer::fingerprint)
            .collect();
        self.revision += 1;
    }
}

fn set_aside(path: &Path, reason: &str) {
    let mut name: OsString = path.file_name().unwrap_or_default().to_owned();
    name.push(".corrupt");
    let corrupt = path.with_file_name(name);
    match fs::rename(path, &corrupt) {
        Ok(()) => warn!(
            "trust store {} is unusable ({reason}); kept as {} and starting with no paired devices",
            path.display(),
            corrupt.display()
        ),
        Err(err) => warn!(
            "trust store {} is unusable ({reason}) and could not be set aside ({err}); starting with no paired devices",
            path.display()
        ),
    }
}

fn to_hex(bytes: &[u8; 32]) -> String {
    bytes.iter().fold(String::new(), |mut hex, b| {
        let _ = write!(hex, "{b:02x}");
        hex
    })
}

fn parse_fingerprint(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 || !hex.is_ascii() {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("synk-trust-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir.join("trusted_peers.toml")
    }

    #[test]
    fn pins_persist_and_the_fingerprint_set_follows_every_change() {
        let path = temp_path("persist");
        let mut store = TrustStore::load_or_create(path.clone()).unwrap();
        assert!(store.fingerprints().is_empty());
        let revision = store.revision();

        store
            .pin_peer("phone-1".into(), "Pixel".into(), [7; 32])
            .unwrap();
        assert!(store.contains(&[7; 32]));
        assert!(store.revision() > revision);

        let reloaded = TrustStore::load_or_create(path.clone()).unwrap();
        assert!(reloaded.contains(&[7; 32]));
        assert_eq!(reloaded.list()[0].device_name, "Pixel");

        // Re-pairing the same device with a new certificate replaces the old pin.
        store
            .pin_peer("phone-1".into(), "Pixel".into(), [8; 32])
            .unwrap();
        assert!(!store.contains(&[7; 32]) && store.contains(&[8; 32]));

        let removed = store.remove_by_id("phone-1").unwrap().unwrap();
        assert_eq!(removed.device_name, "Pixel");
        assert!(store.fingerprints().is_empty());
        assert!(store.remove_by_id("phone-1").unwrap().is_none());
        assert!(TrustStore::load_or_create(path.clone())
            .unwrap()
            .fingerprints()
            .is_empty());
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_corrupt_file_is_set_aside_and_the_store_starts_empty() {
        let path = temp_path("corrupt");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "peers = [[[ not toml").unwrap();
        let store = TrustStore::load_or_create(path.clone()).unwrap();
        assert!(store.fingerprints().is_empty());
        assert!(path.with_file_name("trusted_peers.toml.corrupt").exists());
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn malformed_fingerprints_are_not_trusted() {
        assert_eq!(parse_fingerprint(&"ab".repeat(32)), Some([0xab; 32]));
        assert_eq!(parse_fingerprint("abcd"), None);
        assert_eq!(parse_fingerprint(&"zz".repeat(32)), None);
        assert_eq!(parse_fingerprint(&"é".repeat(32)), None);
    }
}
