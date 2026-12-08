use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use synk_core::error::{SynkError, SynkResult};

/// A paired peer device pinned by its Ed25519 certificate SHA-256 fingerprint.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrustedPeer {
    pub device_id: String,
    pub device_name: String,
    pub fingerprint_hex: String,
    pub paired_at_unix: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct TrustFile {
    #[serde(default)]
    peers: Vec<TrustedPeer>,
}

/// Persistent TOFU certificate pin store saved as human-readable TOML.
#[derive(Debug, Clone)]
pub struct TrustStore {
    path: PathBuf,
    peers: Vec<TrustedPeer>,
}

impl TrustStore {
    pub fn load_or_create(path: PathBuf) -> SynkResult<Self> {
        if !path.exists() {
            return Ok(Self {
                path,
                peers: Vec::new(),
            });
        }

        let raw = fs::read_to_string(&path)?;
        let parsed: TrustFile = toml::from_str(&raw)
            .map_err(|err| SynkError::Config(format!("invalid trust store: {err}")))?;

        Ok(Self {
            path,
            peers: parsed.peers,
        })
    }

    pub fn list(&self) -> Vec<TrustedPeer> {
        self.peers.clone()
    }

    pub fn fingerprint_set(&self) -> HashSet<[u8; 32]> {
        let mut set = HashSet::new();
        for peer in &self.peers {
            if let Ok(bytes) = hex::decode(&peer.fingerprint_hex) {
                if bytes.len() == 32 {
                    let mut arr = [0u8; 32];
                    arr.copy_from_slice(&bytes);
                    set.insert(arr);
                }
            }
        }
        set
    }

    pub fn pin_peer(&mut self, device_id: String, device_name: String, fp: [u8; 32]) -> SynkResult<()> {
        let fp_hex = hex::encode(fp);
        self.peers.retain(|p| p.fingerprint_hex != fp_hex && p.device_id != device_id);
        self.peers.push(TrustedPeer {
            device_id,
            device_name,
            fingerprint_hex: fp_hex,
            paired_at_unix: now_unix_secs(),
        });
        self.save()
    }

    pub fn remove_by_id(&mut self, device_id: &str) -> SynkResult<bool> {
        let before = self.peers.len();
        self.peers.retain(|p| p.device_id != device_id);
        let removed = self.peers.len() != before;
        if removed {
            self.save()?;
        }
        Ok(removed)
    }

    fn save(&self) -> SynkResult<()> {
        if let Some(parent) = Path::new(&self.path).parent() {
            fs::create_dir_all(parent)?;
        }
        let body = toml::to_string_pretty(&TrustFile {
            peers: self.peers.clone(),
        })
        .map_err(|err| SynkError::Config(format!("failed to serialize trust store: {err}")))?;
        fs::write(&self.path, body)?;
        Ok(())
    }
}

fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
