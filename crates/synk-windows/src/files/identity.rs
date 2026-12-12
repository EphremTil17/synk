//! Which item a path holds now, so a delete only ever takes the file or folder a row saved: a
//! path is reused as soon as its name is free (a newer file of the same name, the user's own).

use std::ffi::c_void;
use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Storage::FileSystem::{
    FileBasicInfo, FileIdInfo, GetFileInformationByHandleEx, GetVolumeInformationByHandleW,
    GetVolumeInformationW, GetVolumePathNameW, FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_128, FILE_ID_INFO, FILE_INFO_BY_HANDLE_CLASS,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
};

/// What a row saved, recorded when it finished.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Identity {
    /// The serial number of the volume it is on.
    pub volume: u32,
    /// Its file ID (volume serial and 128-bit ID, hex), only on NTFS and `ReFS`, which never give an
    /// ID to another item; FAT and exFAT derive it from the directory entry, which the next file
    /// of the same name takes again.
    #[serde(default)]
    pub id: Option<String>,
    /// Creation and last-write times, in 100 ns units as Windows keeps them.
    pub created: i64,
    pub written: i64,
}

/// Whether a file system's IDs name one item for good.
const fn trusts_ids(file_system: &str) -> bool {
    file_system.eq_ignore_ascii_case("NTFS") || file_system.eq_ignore_ascii_case("ReFS")
}

/// One `GetFileInformationByHandleEx` query into `out`.
fn query<T>(item: HANDLE, class: FILE_INFO_BY_HANDLE_CLASS, out: &mut T) -> io::Result<()> {
    let size = u32::try_from(size_of::<T>()).unwrap_or(u32::MAX);
    // SAFETY: the handle is open for the call and `out` is a writable `T` of `size` bytes, the
    // structure `class` fills.
    let ok = unsafe {
        GetFileInformationByHandleEx(item, class, std::ptr::from_mut(out).cast::<c_void>(), size)
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The text before the first NUL of a filled buffer.
fn text(buffer: &[u16]) -> String {
    let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    std::ffi::OsString::from_wide(&buffer[..len])
        .to_string_lossy()
        .into_owned()
}

/// The identity of the file or folder at `path` itself (a link is not followed).
pub(crate) fn identify(path: &Path) -> io::Result<Identity> {
    let item = File::options()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let handle = item.as_raw_handle();
    let mut basic = FILE_BASIC_INFO {
        CreationTime: 0,
        LastAccessTime: 0,
        LastWriteTime: 0,
        ChangeTime: 0,
        FileAttributes: 0,
    };
    query(handle, FileBasicInfo, &mut basic)?;
    let mut volume = 0u32;
    let mut file_system = [0u16; 64];
    // SAFETY: the handle is open; the serial and name buffers are writable for the sizes given,
    // and the unwanted outputs may be null.
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            handle,
            std::ptr::null_mut(),
            0,
            &raw mut volume,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            file_system.as_mut_ptr(),
            64,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let id = if trusts_ids(&text(&file_system)) {
        let mut info = FILE_ID_INFO {
            VolumeSerialNumber: 0,
            FileId: FILE_ID_128 {
                Identifier: [0; 16],
            },
        };
        query(handle, FileIdInfo, &mut info)?;
        Some(format!(
            "{:016x}{:032x}",
            info.VolumeSerialNumber,
            u128::from_le_bytes(info.FileId.Identifier)
        ))
    } else {
        None
    };
    Ok(Identity {
        volume,
        id,
        created: basic.CreationTime,
        written: basic.LastWriteTime,
    })
}

/// The serial number of the volume `dir` is on, wherever it is mounted (`E:\`, or a folder such
/// as `C:\Mounts\Data\`).
fn volume_serial_of(dir: &Path) -> Option<u32> {
    const ROOM: u32 = 1024;
    let dir: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut root = [0u16; ROOM as usize];
    let mut serial = 0u32;
    // SAFETY: `dir` is NUL-terminated and `root` holds `ROOM` units; `root` comes back
    // NUL-terminated, the serial is writable, and the unwanted outputs are null.
    let ok = unsafe {
        GetVolumePathNameW(dir.as_ptr(), root.as_mut_ptr(), ROOM) != 0
            && GetVolumeInformationW(
                root.as_ptr(),
                std::ptr::null_mut(),
                0,
                &raw mut serial,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                0,
            ) != 0
    };
    ok.then_some(serial)
}

/// What a row saved, to recognise it by.
#[derive(Debug, Clone)]
pub(crate) struct Saved {
    /// Recorded when the row finished (rows from 0.4.0 on).
    pub identity: Option<Identity>,
    /// A file's size; `None` for a folder.
    pub size: Option<u64>,
    /// When the row started and finished: a row from before 0.4.0 has only these.
    pub started_at: u64,
    pub finished_at: Option<u64>,
}

/// Seconds of leeway around a row's start and finish for an item's creation time.
const CLOCK_SLACK: u64 = 2;

/// What a received row's path holds now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Found {
    /// The item the row saved.
    Same,
    /// Nothing.
    Gone,
    /// Another item.
    Other,
    /// Nothing can be said: the path's drive or share cannot be reached, or the drive letter now
    /// names another volume.
    Unreachable,
}

pub(crate) fn find(path: &Path, saved: &Saved) -> io::Result<Found> {
    find_with(path, saved, volume_serial_of)
}

/// `find`, with `volume_at` naming the serial of the volume a folder is on.
fn find_with(
    path: &Path,
    saved: &Saved,
    volume_at: impl Fn(&Path) -> Option<u32>,
) -> io::Result<Found> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            // It is gone only if the volume it was on is there: the nearest folder that is must
            // be on that volume, so a drive letter or a mount folder that holds another volume
            // now (or none) says nothing.
            let here = match &saved.identity {
                Some(was) => path
                    .ancestors()
                    .skip(1)
                    .find(|dir| dir.is_dir())
                    .is_some_and(|dir| volume_at(dir) == Some(was.volume)),
                None => path.ancestors().last().is_some_and(Path::is_dir),
            };
            return Ok(if here {
                Found::Gone
            } else {
                Found::Unreachable
            });
        }
        Err(err) => return Err(err),
    };
    let same = if let Some(was) = &saved.identity {
        let now = identify(path)?;
        let item = match (&was.id, &now.id) {
            (Some(a), Some(b)) => a == b,
            (Some(_), None) => false,
            // No ID to go by: a file must still have its size and last write too.
            (None, _) => saved
                .size
                .is_none_or(|size| meta.len() == size && now.written == was.written),
        };
        now.volume == was.volume && now.created == was.created && item
    } else {
        // A row from before 0.4.0: an item of its size, made while the row ran.
        let size_matches = saved
            .size
            .is_none_or(|size| meta.is_file() && meta.len() == size);
        let created = meta
            .created()
            .ok()
            .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
            .map(|at| at.as_secs());
        let while_running = matches!((created, saved.finished_at), (Some(created), Some(finished))
            if created + CLOCK_SLACK >= saved.started_at && created <= finished + CLOCK_SLACK);
        size_matches && while_running
    };
    Ok(if same { Found::Same } else { Found::Other })
}

/// A drive letter no volume uses on this PC.
#[cfg(test)]
pub(crate) fn missing_drive() -> std::path::PathBuf {
    ('D'..='Z')
        .rev()
        .map(|letter| std::path::PathBuf::from(format!("{letter}:\\")))
        .find(|root| !root.exists())
        .expect("a free drive letter")
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::SystemTime;

    use super::*;

    struct TempDir(PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn temp(tag: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!("synk-identity-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    fn now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    fn saved(identity: Option<Identity>, size: Option<u64>) -> Saved {
        Saved {
            identity,
            size,
            started_at: now() - 60,
            finished_at: Some(now() + 60),
        }
    }

    /// Only NTFS and `ReFS` IDs are trusted; FAT and exFAT reuse theirs.
    #[test]
    fn only_ntfs_and_refs_ids_are_trusted() {
        assert!(trusts_ids("NTFS") && trusts_ids("ReFS") && trusts_ids("ntfs"));
        assert!(!trusts_ids("FAT32") && !trusts_ids("exFAT") && !trusts_ids("FAT"));
    }

    /// On NTFS an item is recognised by its ID and creation time: the same item edited in place is
    /// the same; another one at its path (a newer file or folder of the same name) is not; an
    /// empty path is gone, unless its drive cannot be reached or the letter is another volume's.
    #[test]
    fn an_item_is_recognised_by_its_identity_not_its_path() {
        let dir = temp("id");
        let path = dir.0.join("report.pdf");
        fs::write(&path, b"old").unwrap();
        let was = identify(&path).unwrap();
        assert!(was.id.is_some(), "the temp folder is on NTFS");
        let file = saved(Some(was.clone()), Some(3));
        assert_eq!(find(&path, &file).unwrap(), Found::Same);
        fs::write(&path, b"edited, longer").unwrap();
        assert_eq!(find(&path, &file).unwrap(), Found::Same, "edited in place");

        let mut created_elsewhere = was.clone();
        created_elsewhere.created += 1;
        let other_time = saved(Some(created_elsewhere), Some(3));
        assert_eq!(
            find(&path, &other_time).unwrap(),
            Found::Other,
            "creation time is compared"
        );

        fs::remove_file(&path).unwrap();
        assert_eq!(find(&path, &file).unwrap(), Found::Gone);
        let mut moved_volume = was;
        moved_volume.volume ^= 1;
        let on_another_volume = saved(Some(moved_volume), Some(3));
        assert_eq!(
            find(&path, &on_another_volume).unwrap(),
            Found::Unreachable,
            "the drive letter names another volume now"
        );
        fs::write(&path, b"new").unwrap();
        assert_eq!(find(&path, &file).unwrap(), Found::Other, "a newer file");

        let folder = dir.0.join("Album");
        fs::create_dir(&folder).unwrap();
        let album = saved(Some(identify(&folder).unwrap()), None);
        assert_eq!(find(&folder, &album).unwrap(), Found::Same);
        fs::remove_dir(&folder).unwrap();
        fs::create_dir(&folder).unwrap();
        assert_eq!(
            find(&folder, &album).unwrap(),
            Found::Other,
            "a newer folder"
        );

        let away = missing_drive().join("Synk").join("report.pdf");
        assert_eq!(find(&away, &file).unwrap(), Found::Unreachable);
    }

    /// A volume mounted in a folder: an item gone from it is gone when the folder still holds
    /// that volume, and not available when the folder holds another one (it was unmounted),
    /// whatever volume the drive letter is.
    #[test]
    fn a_volume_mounted_in_a_folder_is_judged_by_its_own_volume() {
        let dir = temp("mount");
        let mount = dir.0.join("Mounts").join("Data");
        fs::create_dir_all(mount.join("Synk")).unwrap();
        let path = mount.join("Synk").join("report.pdf");
        let mut was = Identity {
            volume: 7,
            id: Some("0".into()),
            created: 0,
            written: 0,
        };
        let data = saved(Some(was.clone()), Some(3));
        let mounted = |dir: &Path| Some(if dir.starts_with(&mount) { 7 } else { 1 });
        assert_eq!(find_with(&path, &data, mounted).unwrap(), Found::Gone);
        was.volume = 8;
        let elsewhere = saved(Some(was), Some(3));
        assert_eq!(
            find_with(&path, &elsewhere, mounted).unwrap(),
            Found::Unreachable
        );
    }

    /// Without an ID to go by (FAT, exFAT), a file must keep its creation time, size and last
    /// write: a newer file of the same name that took the old creation time (a name reused within
    /// seconds gets its old creation time back) is still another file.
    #[test]
    fn without_an_id_size_and_last_write_must_match_too() {
        let dir = temp("noid");
        let path = dir.0.join("report.pdf");
        fs::write(&path, b"old").unwrap();
        let mut was = identify(&path).unwrap();
        was.id = None;
        let file = saved(Some(was.clone()), Some(3));
        assert_eq!(find(&path, &file).unwrap(), Found::Same);
        fs::remove_file(&path).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&path, b"new").unwrap();
        let now = identify(&path).unwrap();
        assert_eq!(
            now.created, was.created,
            "the name's creation time came back"
        );
        assert_eq!(find(&path, &file).unwrap(), Found::Other);
    }

    /// A row from before 0.4.0 has no identity: its file must have the row's size and have been
    /// made while the row ran.
    #[test]
    fn a_row_without_an_identity_is_checked_by_size_and_when_it_was_made() {
        let dir = temp("old");
        let path = dir.0.join("report.pdf");
        fs::write(&path, b"old").unwrap();
        let row = |size, started_at, finished_at| Saved {
            identity: None,
            size,
            started_at,
            finished_at: Some(finished_at),
        };
        assert_eq!(
            find(&path, &row(Some(3), now() - 60, now())).unwrap(),
            Found::Same
        );
        assert_eq!(
            find(&path, &row(Some(4), now() - 60, now())).unwrap(),
            Found::Other
        );
        assert_eq!(
            find(&path, &row(Some(3), now() - 7200, now() - 3600)).unwrap(),
            Found::Other,
            "made after its row finished"
        );
        assert_eq!(
            find(&dir.0, &row(None, now() + 3600, now() + 7200)).unwrap(),
            Found::Other,
            "a folder made before its row started (moved in)"
        );
        assert_eq!(
            find(&dir.0, &row(None, now() - 60, now())).unwrap(),
            Found::Same
        );
    }
}
