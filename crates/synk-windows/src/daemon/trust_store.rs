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
    /// When this phone's last session started; 0 when it has not connected since 0.5.0.
    #[serde(default)]
    pub last_connected_unix: u64,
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

#[cfg(test)]
pub(crate) type TrustWriter =
    std::sync::Arc<dyn Fn(&Path, &[u8]) -> std::io::Result<()> + Send + Sync>;

/// Serialized trust file ready to be written to disk without holding the `TrustStore` lock.
pub(crate) struct TrustWrite {
    path: PathBuf,
    body: String,
    #[cfg(test)]
    writer: Option<TrustWriter>,
}

impl TrustWrite {
    pub(crate) fn persist(self) -> SynkResult<()> {
        #[cfg(test)]
        if let Some(writer) = self.writer {
            return Ok(writer(&self.path, self.body.as_bytes())?);
        }
        Ok(write_atomic(&self.path, self.body.as_bytes())?)
    }
}

/// Persistent TOFU certificate pin store saved as human-readable TOML.
///
/// The set of pinned fingerprints is parsed once per change and cached, and `revision` changes
/// whenever it does, so callers can tell whether anything derived from it (a TLS config) is stale.
pub(crate) struct TrustStore {
    path: PathBuf,
    peers: Vec<TrustedPeer>,
    fingerprints: HashSet<[u8; 32]>,
    revision: u64,
    #[cfg(test)]
    writer: Option<TrustWriter>,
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
            #[cfg(test)]
            writer: None,
        };
        store.refresh();
        Ok(store)
    }

    #[cfg(test)]
    pub(crate) fn set_writer(&mut self, writer: TrustWriter) {
        self.writer = Some(writer);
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

    /// Update in-memory pins for a newly paired peer and return the serialized file to persist
    /// after releasing the store lock, along with the previous list for rollback on write failure.
    pub(crate) fn prepare_pin(
        &mut self,
        device_id: String,
        device_name: String,
        fp: [u8; 32],
    ) -> SynkResult<(TrustWrite, Vec<TrustedPeer>)> {
        let fp_hex = to_hex(&fp);
        let previous = self.peers.clone();
        self.peers
            .retain(|p| p.fingerprint_hex != fp_hex && p.device_id != device_id);
        self.peers.push(TrustedPeer {
            device_id,
            device_name,
            fingerprint_hex: fp_hex,
            paired_at_unix: now_unix_secs(),
            last_connected_unix: 0,
        });
        let write = match self.snapshot_write() {
            Ok(write) => write,
            Err(err) => {
                self.peers = previous;
                return Err(err);
            }
        };
        self.refresh();
        Ok((write, previous))
    }

    /// Update `last_connected_unix` in memory and return the serialized file to persist after
    /// releasing the store lock, along with `(fp_hex, previous_timestamp)` for rollback on error.
    pub(crate) fn prepare_note_connected(
        &mut self,
        fp: &[u8; 32],
    ) -> SynkResult<Option<(TrustWrite, String, u64)>> {
        let fp_hex = to_hex(fp);
        let Some(peer) = self.peers.iter_mut().find(|p| p.fingerprint_hex == fp_hex) else {
            return Ok(None);
        };
        let before = peer.last_connected_unix;
        peer.last_connected_unix = now_unix_secs();
        match self.snapshot_write() {
            Ok(write) => Ok(Some((write, fp_hex, before))),
            Err(err) => {
                self.restore_last_connected(&fp_hex, before);
                Err(err)
            }
        }
    }

    /// Remove `device_id` in memory and return the removed peer, serialized file to persist after
    /// releasing the store lock, and previous list for rollback on error.
    pub(crate) fn prepare_remove_by_id(
        &mut self,
        device_id: &str,
    ) -> SynkResult<Option<(TrustedPeer, TrustWrite, Vec<TrustedPeer>)>> {
        let Some(index) = self.peers.iter().position(|p| p.device_id == device_id) else {
            return Ok(None);
        };
        let previous = self.peers.clone();
        let removed = self.peers.remove(index);
        let write = match self.snapshot_write() {
            Ok(write) => write,
            Err(err) => {
                self.peers = previous;
                return Err(err);
            }
        };
        self.refresh();
        Ok(Some((removed, write, previous)))
    }

    /// Roll back a `prepare_pin` or `prepare_remove_by_id` whose disk write failed.
    pub(crate) fn restore_peers(&mut self, previous: Vec<TrustedPeer>) {
        self.peers = previous;
        self.refresh();
    }

    /// Roll back a `prepare_note_connected` whose disk write failed.
    pub(crate) fn restore_last_connected(&mut self, fp_hex: &str, before: u64) {
        if let Some(peer) = self.peers.iter_mut().find(|p| p.fingerprint_hex == fp_hex) {
            peer.last_connected_unix = before;
        }
    }

    #[cfg(test)]
    pub(crate) fn pin_peer(
        &mut self,
        device_id: String,
        device_name: String,
        fp: [u8; 32],
    ) -> SynkResult<()> {
        let (write, previous) = self.prepare_pin(device_id, device_name, fp)?;
        let saved = write.persist();
        if saved.is_err() {
            self.restore_peers(previous);
        }
        saved
    }

    #[cfg(test)]
    pub(crate) fn note_connected(&mut self, fp: &[u8; 32]) -> SynkResult<()> {
        let Some((write, fp_hex, before)) = self.prepare_note_connected(fp)? else {
            return Ok(());
        };
        let saved = write.persist();
        if saved.is_err() {
            self.restore_last_connected(&fp_hex, before);
        }
        saved
    }

    #[cfg(test)]
    pub(crate) fn remove_by_id(&mut self, device_id: &str) -> SynkResult<Option<TrustedPeer>> {
        let Some((removed, write, previous)) = self.prepare_remove_by_id(device_id)? else {
            return Ok(None);
        };
        if let Err(err) = write.persist() {
            self.restore_peers(previous);
            return Err(err);
        }
        Ok(Some(removed))
    }

    fn snapshot_write(&self) -> SynkResult<TrustWrite> {
        let body = toml::to_string_pretty(&TrustFile {
            peers: self.peers.clone(),
        })
        .map_err(|err| SynkError::Config(format!("failed to serialize trust store: {err}")))?;
        Ok(TrustWrite {
            path: self.path.clone(),
            body,
            #[cfg(test)]
            writer: self.writer.clone(),
        })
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
    fn the_last_connection_is_kept_and_an_old_file_loads() {
        let path = temp_path("last-connected");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let fp = "07".repeat(32);
        fs::write(
            &path,
            format!(
                "[[peers]]\ndevice_id = \"phone-1\"\ndevice_name = \"Pixel\"\n\
                 fingerprint_hex = \"{fp}\"\npaired_at_unix = 5\n"
            ),
        )
        .unwrap();
        let mut store = TrustStore::load_or_create(path.clone()).unwrap();
        assert_eq!(store.list()[0].last_connected_unix, 0, "a 0.4.0 file");
        let revision = store.revision();
        store.note_connected(&[7; 32]).unwrap();
        store.note_connected(&[9; 32]).unwrap();
        assert_eq!(store.revision(), revision, "the pins did not change");
        let reloaded = TrustStore::load_or_create(path.clone()).unwrap();
        assert!(reloaded.list()[0].last_connected_unix >= 1_700_000_000);
        assert_eq!(reloaded.list()[0].paired_at_unix, 5);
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
