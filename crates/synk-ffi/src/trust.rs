//! Persistent host trust store for the Android client: pinned certificate fingerprints in JSON.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use synk_core::error::SynkResult;
use synk_core::fsutil::write_atomic;
use tracing::warn;

const FILE_NAME: &str = "trusted_hosts.json";
const LEGACY_FILE_NAME: &str = "trusted_hosts.toml";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedHost {
    pub device_id: String,
    pub device_name: String,
    pub fingerprint_hex: String,
    pub last_ip: String,
    pub control_port: u16,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct TrustFile {
    #[serde(default)]
    hosts: Vec<TrustedHost>,
}

/// What `getSnapshotJson` reports for a trusted host.
#[derive(Debug, Clone, Serialize)]
pub struct TrustedHostView {
    pub device_id: String,
    pub device_name: String,
    pub ip: String,
    pub control_port: u16,
    pub fingerprint_short: String,
}

pub struct HostTrustStore {
    path: PathBuf,
    hosts: Vec<TrustedHost>,
    /// Decoded once per change, so a connection never hex-decodes fingerprints.
    fingerprints: HashSet<[u8; 32]>,
    /// Bumped whenever `fingerprints` changes, so a cached TLS config knows when it is stale.
    generation: u64,
}

impl HostTrustStore {
    /// Load `dir/trusted_hosts.json`. A file that cannot be parsed is set aside as `.corrupt` and the
    /// store starts empty (the user re-pairs); an old `trusted_hosts.toml` is converted once.
    pub fn load(dir: &Path) -> SynkResult<Self> {
        let path = dir.join(FILE_NAME);
        let mut migrated = false;
        let hosts = if let Ok(raw) = fs::read_to_string(&path) {
            match serde_json::from_str::<TrustFile>(&raw) {
                Ok(file) => file.hosts,
                Err(err) => {
                    warn!(error = %err, "host trust store is unreadable, setting it aside");
                    let _ = fs::rename(&path, dir.join(format!("{FILE_NAME}.corrupt")));
                    Vec::new()
                }
            }
        } else {
            let legacy = dir.join(LEGACY_FILE_NAME);
            match fs::read_to_string(&legacy) {
                Ok(raw) => {
                    migrated = true;
                    parse_legacy_toml(&raw)
                }
                Err(_) => Vec::new(),
            }
        };
        let mut store = Self {
            path,
            hosts,
            fingerprints: HashSet::new(),
            generation: 0,
        };
        store.rebuild();
        if migrated {
            store.save()?;
            let _ = fs::remove_file(dir.join(LEGACY_FILE_NAME));
        }
        Ok(store)
    }

    pub fn views(&self) -> Vec<TrustedHostView> {
        self.hosts
            .iter()
            .map(|h| TrustedHostView {
                device_id: h.device_id.clone(),
                device_name: h.device_name.clone(),
                ip: h.last_ip.clone(),
                control_port: h.control_port,
                fingerprint_short: h.fingerprint_hex.chars().take(12).collect(),
            })
            .collect()
    }

    pub const fn fingerprints(&self) -> &HashSet<[u8; 32]> {
        &self.fingerprints
    }

    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    pub fn contains(&self, fingerprint: &[u8; 32]) -> bool {
        self.fingerprints.contains(fingerprint)
    }

    /// The id the host with the certificate `fingerprint` is pinned under.
    pub fn id_of(&self, fingerprint: &[u8; 32]) -> Option<&str> {
        let fingerprint_hex = hex_lower(fingerprint);
        self.hosts
            .iter()
            .find(|h| h.fingerprint_hex == fingerprint_hex)
            .map(|h| h.device_id.as_str())
    }

    pub fn is_trusted_id(&self, device_id: &str) -> bool {
        self.hosts.iter().any(|h| h.device_id == device_id)
    }

    /// Pin `fingerprint` for `device_id`, replacing any older entry for the same id or fingerprint.
    pub fn pin(
        &mut self,
        device_id: &str,
        device_name: &str,
        fingerprint: &[u8; 32],
        last_ip: &str,
        control_port: u16,
    ) -> SynkResult<()> {
        let fingerprint_hex = hex_lower(fingerprint);
        self.hosts
            .retain(|h| h.fingerprint_hex != fingerprint_hex && h.device_id != device_id);
        self.hosts.push(TrustedHost {
            device_id: device_id.to_owned(),
            device_name: device_name.to_owned(),
            fingerprint_hex,
            last_ip: last_ip.to_owned(),
            control_port,
        });
        self.rebuild();
        self.save()
    }

    /// Remember where a trusted host was last reached. Writes only when something changed.
    pub fn update_endpoint(
        &mut self,
        fingerprint: &[u8; 32],
        last_ip: &str,
        control_port: u16,
    ) -> SynkResult<()> {
        let fingerprint_hex = hex_lower(fingerprint);
        let Some(host) = self
            .hosts
            .iter_mut()
            .find(|h| h.fingerprint_hex == fingerprint_hex)
        else {
            return Ok(());
        };
        if host.last_ip == last_ip && host.control_port == control_port {
            return Ok(());
        }
        last_ip.clone_into(&mut host.last_ip);
        host.control_port = control_port;
        self.save()
    }

    /// Where the pins for `device_id` last reached their hosts, as `(ip, control port)`.
    #[must_use]
    pub fn endpoints_of(&self, device_id: &str) -> Vec<(String, u16)> {
        self.hosts
            .iter()
            .filter(|h| h.device_id == device_id)
            .map(|h| (h.last_ip.clone(), h.control_port))
            .collect()
    }

    /// Remove every pin for `device_id`; true when something was removed.
    pub fn remove(&mut self, device_id: &str) -> SynkResult<bool> {
        let before = self.hosts.len();
        self.hosts.retain(|h| h.device_id != device_id);
        if self.hosts.len() == before {
            return Ok(false);
        }
        self.rebuild();
        self.save()?;
        Ok(true)
    }

    fn rebuild(&mut self) {
        self.generation += 1;
        self.fingerprints = self
            .hosts
            .iter()
            .filter_map(|h| parse_hex32(&h.fingerprint_hex))
            .collect();
    }

    fn save(&self) -> SynkResult<()> {
        let body = serde_json::to_vec_pretty(&TrustFile {
            hosts: self.hosts.clone(),
        })
        .map_err(|err| {
            synk_core::SynkError::Config(format!("cannot serialize host store: {err}"))
        })?;
        write_atomic(&self.path, &body)?;
        Ok(())
    }
}

pub fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

fn parse_hex32(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 || !hex.is_ascii() {
        return None;
    }
    let mut out = [0u8; 32];
    for (byte, pair) in out.iter_mut().zip(hex.as_bytes().chunks(2)) {
        *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(out)
}

/// Read the `[[hosts]]` tables the previous TOML store wrote (`key = "value"` and `control_port = N`).
fn parse_legacy_toml(raw: &str) -> Vec<TrustedHost> {
    let mut hosts: Vec<TrustedHost> = Vec::new();
    for line in raw.lines().map(str::trim) {
        if line == "[[hosts]]" {
            hosts.push(TrustedHost {
                device_id: String::new(),
                device_name: String::new(),
                fingerprint_hex: String::new(),
                last_ip: String::new(),
                control_port: 0,
            });
            continue;
        }
        let (Some(host), Some((key, value))) = (hosts.last_mut(), line.split_once('=')) else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "device_id" => host.device_id = toml_string(value),
            "device_name" => host.device_name = toml_string(value),
            "fingerprint_hex" => host.fingerprint_hex = toml_string(value),
            "last_ip" => host.last_ip = toml_string(value),
            "control_port" => host.control_port = value.parse().unwrap_or(0),
            _ => {}
        }
    }
    hosts.retain(|h| parse_hex32(&h.fingerprint_hex).is_some() && !h.device_id.is_empty());
    hosts
}

fn toml_string(value: &str) -> String {
    if let Some(literal) = value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')) {
        return literal.to_owned();
    }
    let inner = value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or(value);
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        match (c, chars.clone().next()) {
            ('\\', Some(next @ ('"' | '\\'))) => {
                out.push(next);
                chars.next();
            }
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("synk-ffi-trust-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn hex_round_trips() {
        let fp = [0xAB; 32];
        assert_eq!(parse_hex32(&hex_lower(&fp)), Some(fp));
        assert_eq!(parse_hex32("zz"), None);
        assert_eq!(parse_hex32(&"é".repeat(32)), None);
    }

    #[test]
    fn pin_persists_and_replaces_the_same_device() {
        let dir = temp_dir("pin");
        let mut store = HostTrustStore::load(&dir).unwrap();
        store
            .pin("pc-1", "Desk", &[1; 32], "10.0.0.2", 41721)
            .unwrap();
        store
            .pin("pc-1", "Desk renamed", &[2; 32], "10.0.0.3", 41721)
            .unwrap();

        let reloaded = HostTrustStore::load(&dir).unwrap();
        assert!(!reloaded.contains(&[1; 32]));
        assert!(reloaded.contains(&[2; 32]));
        let views = reloaded.views();
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].device_name, "Desk renamed");
        assert_eq!(views[0].fingerprint_short, "020202020202");
        assert!(reloaded.is_trusted_id("pc-1"));
    }

    #[test]
    fn remove_drops_the_pin_for_good() {
        let dir = temp_dir("remove");
        let mut store = HostTrustStore::load(&dir).unwrap();
        store
            .pin("pc-1", "Desk", &[1; 32], "10.0.0.2", 41721)
            .unwrap();
        assert!(store.remove("pc-1").unwrap());
        assert!(!store.remove("pc-1").unwrap());
        assert!(!HostTrustStore::load(&dir).unwrap().contains(&[1; 32]));
    }

    #[test]
    fn the_generation_moves_with_the_pinned_fingerprints_only() {
        let dir = temp_dir("generation");
        let mut store = HostTrustStore::load(&dir).unwrap();
        let loaded = store.generation();
        store
            .pin("pc-1", "Desk", &[1; 32], "10.0.0.2", 41721)
            .unwrap();
        let pinned = store.generation();
        assert_ne!(pinned, loaded);
        store.update_endpoint(&[1; 32], "10.0.0.9", 41721).unwrap();
        assert_eq!(store.generation(), pinned);
        store.remove("pc-1").unwrap();
        assert_ne!(store.generation(), pinned);
    }

    #[test]
    fn update_endpoint_rewrites_only_on_change() {
        let dir = temp_dir("endpoint");
        let mut store = HostTrustStore::load(&dir).unwrap();
        store
            .pin("pc-1", "Desk", &[1; 32], "10.0.0.2", 41721)
            .unwrap();
        store.update_endpoint(&[1; 32], "10.0.0.9", 41721).unwrap();
        store.update_endpoint(&[9; 32], "10.0.0.1", 1).unwrap();
        let views = HostTrustStore::load(&dir).unwrap().views();
        assert_eq!(views[0].ip, "10.0.0.9");
    }

    #[test]
    fn corrupt_file_is_set_aside_and_the_store_starts_empty() {
        let dir = temp_dir("corrupt");
        fs::write(dir.join(FILE_NAME), "{ not json").unwrap();
        let store = HostTrustStore::load(&dir).unwrap();
        assert!(store.fingerprints().is_empty());
        assert!(dir.join("trusted_hosts.json.corrupt").exists());
    }

    #[test]
    fn legacy_toml_is_converted_once() {
        let dir = temp_dir("legacy");
        let fp = hex_lower(&[7; 32]);
        fs::write(
            dir.join(LEGACY_FILE_NAME),
            format!(
                "[[hosts]]\ndevice_id = \"pc-7\"\ndevice_name = \"Bob's \\\"PC\\\"\"\nfingerprint_hex = \"{fp}\"\nlast_ip = \"192.168.1.5\"\ncontrol_port = 41721\n\n[[hosts]]\ndevice_id = \"bad\"\nfingerprint_hex = \"nothex\"\n"
            ),
        )
        .unwrap();
        let store = HostTrustStore::load(&dir).unwrap();
        assert!(store.contains(&[7; 32]));
        let views = store.views();
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].device_name, "Bob's \"PC\"");
        assert_eq!(views[0].ip, "192.168.1.5");
        assert!(!dir.join(LEGACY_FILE_NAME).exists());
        assert!(dir.join(FILE_NAME).exists());
        assert!(HostTrustStore::load(&dir).unwrap().contains(&[7; 32]));
    }
}
