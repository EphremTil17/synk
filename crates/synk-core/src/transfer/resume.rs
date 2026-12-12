//! The resume record a receiving platform keeps for each partial file, in one format for both
//! platforms. It says only which file the partial belongs to, which folder transfer and folder it
//! is part of, and where it lives: nothing about what the partial holds, which the receiver
//! re-hashes from the data itself at every resume.

use super::IncomingFile;

const MAGIC: [u8; 8] = *b"SYNKRS05";

/// The folder transfer a partial belongs to, and the folder the receiver chose for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordGroup {
    pub key: [u8; 16],
    /// The folder under `Folders/` (`FileSink::group_folder`'s answer).
    pub folder: String,
}

/// Which file a partial belongs to, and where it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeRecord {
    pub file_key: [u8; 16],
    pub size: u64,
    /// Milliseconds since the Unix epoch; 0 when unknown.
    pub mtime_ms: u64,
    /// For a folder member: answer `group_folder` for this key with this folder after a restart,
    /// so the resumed folder lands where it started. Only members with a kept partial have a
    /// record, so the sink also keeps its own group map (`FileSink::group_folder`).
    pub group: Option<RecordGroup>,
    /// Where the finished file goes, relative to the save root (`Placement::relative_path`).
    pub placement: String,
    /// Where the partial data lives: a path, a content URI, whatever the platform reopens it by.
    pub partial: String,
}

impl ResumeRecord {
    /// The record for a new partial of `file`, stored at `partial`.
    pub fn new(file: &IncomingFile<'_>, partial: impl Into<String>) -> Self {
        let group = file.group.map(|group| RecordGroup {
            key: group.key,
            // A folder member's placement starts with `Folders/<chosen folder>`.
            folder: file.placement.dirs.get(1).cloned().unwrap_or_default(),
        });
        Self {
            file_key: file.file_key,
            size: file.size,
            mtime_ms: file.mtime_ms,
            group,
            placement: file
                .placement
                .relative_path()
                .to_string_lossy()
                .into_owned(),
            partial: partial.into(),
        }
    }

    /// True when this record is for the offered file (same key and size), so its partial may be
    /// offered for resume.
    pub fn is_for(&self, file: &IncomingFile<'_>) -> bool {
        self.file_key == file.file_key && self.size == file.size
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(56 + self.placement.len() + self.partial.len());
        out.extend_from_slice(&MAGIC);
        out.extend_from_slice(&self.file_key);
        out.extend_from_slice(&self.size.to_be_bytes());
        out.extend_from_slice(&self.mtime_ms.to_be_bytes());
        match &self.group {
            None => out.push(0),
            Some(group) => {
                out.push(1);
                out.extend_from_slice(&group.key);
                out.extend_from_slice(&(group.folder.len() as u64).to_be_bytes());
                out.extend_from_slice(group.folder.as_bytes());
            }
        }
        for text in [&self.placement, &self.partial] {
            out.extend_from_slice(&(text.len() as u64).to_be_bytes());
            out.extend_from_slice(text.as_bytes());
        }
        out
    }

    /// Parse a stored record; anything malformed or from another format gives `None`.
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let (magic, rest) = bytes.split_first_chunk::<8>()?;
        if *magic != MAGIC {
            return None;
        }
        let (file_key, rest) = rest.split_first_chunk::<16>()?;
        let (size, rest) = rest.split_first_chunk::<8>()?;
        let (mtime_ms, rest) = rest.split_first_chunk::<8>()?;
        let (has_group, mut rest) = rest.split_first()?;
        let text = |rest: &mut &[u8]| {
            let (len, tail) = rest.split_first_chunk::<8>()?;
            let len = usize::try_from(u64::from_be_bytes(*len)).ok()?;
            let (bytes, tail) = tail.split_at_checked(len)?;
            *rest = tail;
            String::from_utf8(bytes.to_vec()).ok()
        };
        let group = match has_group {
            0 => None,
            1 => {
                let (key, tail) = rest.split_first_chunk::<16>()?;
                rest = tail;
                Some(RecordGroup {
                    key: *key,
                    folder: text(&mut rest)?,
                })
            }
            _ => return None,
        };
        let (placement, partial) = (text(&mut rest)?, text(&mut rest)?);
        rest.is_empty().then_some(Self {
            file_key: *file_key,
            size: u64::from_be_bytes(*size),
            mtime_ms: u64::from_be_bytes(*mtime_ms),
            group,
            placement,
            partial,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::TransferKind;
    use crate::transfer::Placement;

    #[test]
    fn a_record_round_trips_and_anything_else_is_refused() {
        let placement =
            Placement::single("movie.mp4", crate::transfer::PlacementPolicy::ByCategory);
        let file = IncomingFile {
            transfer_id: 1,
            kind: TransferKind::File,
            to_clipboard: false,
            file_key: [7; 16],
            placement: &placement,
            size: 9 << 20,
            mtime_ms: 1_765_400_000_000,
            group: None,
        };
        let record = ResumeRecord::new(&file, "C:\\save\\.parts\\0707.part");
        assert!(record.is_for(&file));
        let bytes = record.encode();
        assert_eq!(ResumeRecord::parse(&bytes), Some(record.clone()));
        for cut in 0..bytes.len() {
            assert_eq!(ResumeRecord::parse(&bytes[..cut]), None, "{cut}");
        }
        let mut longer = bytes.clone();
        longer.push(0);
        assert_eq!(ResumeRecord::parse(&longer), None);
        let mut other = bytes;
        other[0] ^= 1;
        assert_eq!(ResumeRecord::parse(&other), None);

        let bigger = IncomingFile {
            size: file.size + 1,
            ..file
        };
        assert!(!record.is_for(&bigger));
    }

    #[test]
    fn a_folder_members_record_keeps_its_group_and_chosen_folder() {
        let placement = Placement::in_folder("Holiday (2)", "day 1/beach.jpg");
        let group = crate::protocol::TransferGroup {
            key: [3; 16],
            folder: "Holiday".into(),
            files: 2,
            bytes: 10,
        };
        let file = IncomingFile {
            transfer_id: 1,
            kind: TransferKind::File,
            to_clipboard: false,
            file_key: [8; 16],
            placement: &placement,
            size: 5,
            mtime_ms: 0,
            group: Some(&group),
        };
        let record = ResumeRecord::new(&file, "p");
        assert_eq!(
            record.group,
            Some(RecordGroup {
                key: [3; 16],
                folder: "Holiday (2)".into()
            })
        );
        let bytes = record.encode();
        assert_eq!(ResumeRecord::parse(&bytes), Some(record));
        for cut in 0..bytes.len() {
            assert_eq!(ResumeRecord::parse(&bytes[..cut]), None, "{cut}");
        }
    }
}
