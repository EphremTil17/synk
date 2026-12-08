use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use synk_core::error::{SynkError, SynkResult};
use synk_core::protocol::{FileChunkFrame, FileCompleteFrame, FileOfferFrame};
use synk_core::sanitize::sanitize_filename;
use tracing::{info, warn};

/// Summary emitted when an incoming file passes SHA-256 verification.
#[derive(Debug, Clone)]
pub struct CompletedTransfer {
    pub file_name: String,
    pub total_bytes: u64,
}

struct ActiveTransfer {
    file_name: String,
    final_path: PathBuf,
    temp_path: PathBuf,
    file: File,
    expected_bytes: u64,
    expected_sha256: [u8; 32],
    written_bytes: u64,
    hasher: Sha256,
}

/// Manages concurrent incoming chunked file streams into `<Downloads>/Synk/`.
pub struct FileTransferManager {
    download_dir: PathBuf,
    active: HashMap<u64, ActiveTransfer>,
}

impl FileTransferManager {
    pub fn new(download_dir: PathBuf) -> Self {
        Self {
            download_dir,
            active: HashMap::new(),
        }
    }

    pub fn handle_offer(&mut self, offer: &FileOfferFrame) -> SynkResult<()> {
        let safe_name = sanitize_filename(&offer.file_name)?;
        fs::create_dir_all(&self.download_dir)?;

        let final_path = unique_destination_path(&self.download_dir, &safe_name);
        let temp_path = final_path.with_extension("synkpart");
        let file = File::create(&temp_path)?;

        info!(
            transfer_id = offer.transfer_id,
            file_name = %safe_name,
            total_bytes = offer.total_bytes,
            "started incoming file transfer"
        );

        self.active.insert(
            offer.transfer_id,
            ActiveTransfer {
                file_name: safe_name,
                final_path,
                temp_path,
                file,
                expected_bytes: offer.total_bytes,
                expected_sha256: offer.sha256,
                written_bytes: 0,
                hasher: Sha256::new(),
            },
        );
        Ok(())
    }

    pub fn handle_chunk(&mut self, chunk: &FileChunkFrame) -> SynkResult<()> {
        let state = self.active.get_mut(&chunk.transfer_id).ok_or_else(|| {
            SynkError::Protocol(format!("chunk for unknown transfer_id {}", chunk.transfer_id))
        })?;

        if chunk.offset != state.written_bytes {
            return Err(SynkError::Protocol(format!(
                "out-of-order chunk offset {} (expected {})",
                chunk.offset, state.written_bytes
            )));
        }

        state.file.write_all(&chunk.data)?;
        state.hasher.update(&chunk.data);
        state.written_bytes += chunk.data.len() as u64;
        Ok(())
    }

    pub fn handle_complete(&mut self, done: &FileCompleteFrame) -> SynkResult<CompletedTransfer> {
        let mut state = self.active.remove(&done.transfer_id).ok_or_else(|| {
            SynkError::Protocol(format!(
                "complete for unknown transfer_id {}",
                done.transfer_id
            ))
        })?;

        state.file.flush()?;
        drop(state.file);

        let actual_digest: [u8; 32] = state.hasher.finalize().into();
        if state.written_bytes != state.expected_bytes || actual_digest != state.expected_sha256 {
            let _ = fs::remove_file(&state.temp_path);
            warn!(
                transfer_id = done.transfer_id,
                file_name = %state.file_name,
                "rejected incoming file due to size or SHA-256 mismatch"
            );
            return Err(SynkError::Sanitize(
                "incoming file failed SHA-256 integrity verification".to_string(),
            ));
        }

        fs::rename(&state.temp_path, &state.final_path)?;
        info!(
            transfer_id = done.transfer_id,
            saved_path = %state.final_path.display(),
            "file transfer verified and saved"
        );

        Ok(CompletedTransfer {
            file_name: state.file_name,
            total_bytes: state.written_bytes,
        })
    }
}

/// Prevent overwriting existing user files by appending `(1)`, `(2)`, etc.
fn unique_destination_path(dir: &Path, safe_name: &str) -> PathBuf {
    let candidate = dir.join(safe_name);
    if !candidate.exists() {
        return candidate;
    }

    let path = Path::new(safe_name);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = path.extension().and_then(|s| s.to_str());

    for n in 1..10_000u32 {
        let next_name = match ext {
            Some(e) => format!("{stem} ({n}).{e}"),
            None => format!("{stem} ({n})"),
        };
        let next = dir.join(next_name);
        if !next.exists() {
            return next;
        }
    }

    dir.join(format!("{stem}_synk"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn e2e_file_transfer_verifies_sha256_prevents_overwrite_and_purges_corrupt_files() {
        let dir = std::env::temp_dir().join("synk_e2e_file_receiver_test");
        let _ = fs::remove_dir_all(&dir);
        let mut mgr = FileTransferManager::new(dir.clone());

        let payload = b"Synk high-speed LAN media payload chunked integrity check!";
        let expected_sha: [u8; 32] = Sha256::digest(payload).into();

        // 1) Valid 2-chunk transfer succeeds and writes exact bytes.
        mgr.handle_offer(&FileOfferFrame {
            transfer_id: 1,
            file_name: "clip.mp4".into(),
            total_bytes: payload.len() as u64,
            sha256: expected_sha,
        })
        .unwrap();
        mgr.handle_chunk(&FileChunkFrame {
            transfer_id: 1,
            offset: 0,
            data: payload[..20].to_vec(),
        })
        .unwrap();
        mgr.handle_chunk(&FileChunkFrame {
            transfer_id: 1,
            offset: 20,
            data: payload[20..].to_vec(),
        })
        .unwrap();
        let done1 = mgr
            .handle_complete(&FileCompleteFrame {
                transfer_id: 1,
                verified: true,
            })
            .unwrap();
        assert_eq!(done1.file_name, "clip.mp4");
        assert_eq!(fs::read(dir.join("clip.mp4")).unwrap(), payload);

        // 2) Second transfer with same filename must NOT overwrite; saves as `clip (1).mp4`.
        mgr.handle_offer(&FileOfferFrame {
            transfer_id: 2,
            file_name: "clip.mp4".into(),
            total_bytes: payload.len() as u64,
            sha256: expected_sha,
        })
        .unwrap();
        mgr.handle_chunk(&FileChunkFrame {
            transfer_id: 2,
            offset: 0,
            data: payload.to_vec(),
        })
        .unwrap();
        mgr.handle_complete(&FileCompleteFrame {
            transfer_id: 2,
            verified: true,
        })
        .unwrap();
        assert!(dir.join("clip (1).mp4").exists());

        // 3) Single-bit mutation in payload must fail SHA-256 and delete the temp file.
        let mut mutated = payload.to_vec();
        mutated[5] ^= 0x01;
        mgr.handle_offer(&FileOfferFrame {
            transfer_id: 3,
            file_name: "corrupt.bin".into(),
            total_bytes: mutated.len() as u64,
            sha256: expected_sha,
        })
        .unwrap();
        mgr.handle_chunk(&FileChunkFrame {
            transfer_id: 3,
            offset: 0,
            data: mutated,
        })
        .unwrap();
        assert!(mgr
            .handle_complete(&FileCompleteFrame {
                transfer_id: 3,
                verified: true,
            })
            .is_err());
        assert!(!dir.join("corrupt.bin").exists());
        assert!(!dir.join("corrupt.synkpart").exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
