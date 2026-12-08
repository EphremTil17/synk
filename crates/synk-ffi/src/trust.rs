//! Persistent TOFU host trust store for the Android client.

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use synk_core::error::{SynkError, SynkResult};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrustedHost {
    pub device_id: String,
    pub device_name: String,
    pub fingerprint_hex: String,
    pub last_ip: String,
    pub control_port: u16,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct HostTrustFile {
    #[serde(default)]
    hosts: Vec<TrustedHost>,
}

#[derive(Debug, Clone)]
pub struct HostTrustStore {
    path: PathBuf,
    hosts: Vec<TrustedHost>,
}

impl HostTrustStore {
    pub fn load_or_create(path: PathBuf) -> SynkResult<Self> {
        if !path.exists() {
            return Ok(Self {
                path,
                hosts: Vec::new(),
            });
        }
        let raw = fs::read_to_string(&path)?;
        let parsed: HostTrustFile = toml::from_str(&raw)
            .map_err(|err| SynkError::Config(format!("invalid host trust store: {err}")))?;
        Ok(Self {
            path,
            hosts: parsed.hosts,
        })
    }

    pub fn list(&self) -> Vec<TrustedHost> {
        self.hosts.clone()
    }

    pub fn fingerprint_set(&self) -> HashSet<[u8; 32]> {
        let mut out = HashSet::new();
        for host in &self.hosts {
            if let Ok(bytes) = hex::decode(&host.fingerprint_hex) {
                if bytes.len() == 32 {
                    let mut arr = [0u8; 32];
                    arr.copy_from_slice(&bytes);
                    out.insert(arr);
                }
            }
        }
        out
    }

    pub fn pin_host(
        &mut self,
        device_id: String,
        device_name: String,
        fp: [u8; 32],
        last_ip: String,
        control_port: u16,
    ) -> SynkResult<()> {
        let fp_hex = hex::encode(fp);
        self.hosts
            .retain(|h| h.fingerprint_hex != fp_hex && h.device_id != device_id);
        self.hosts.push(TrustedHost {
            device_id,
            device_name,
            fingerprint_hex: fp_hex,
            last_ip,
            control_port,
        });
        self.save()
    }

    pub fn remove_host(&mut self, device_id: &str) -> SynkResult<()> {
        self.hosts.retain(|h| h.device_id != device_id);
        self.save()
    }

    fn save(&self) -> SynkResult<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let body = toml::to_string_pretty(&HostTrustFile {
            hosts: self.hosts.clone(),
        })
        .map_err(|err| SynkError::Config(format!("failed to serialize host store: {err}")))?;
        fs::write(&self.path, body)?;
        Ok(())
    }
}
