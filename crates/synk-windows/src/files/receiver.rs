//! Incoming files: a `TransferSink` that writes to a private temp file and only commits it, under a
//! name that never replaces an existing file, once the transfer has been verified.

use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use synk_core::crypto::random_bytes;
use synk_core::error::{SynkError, SynkResult};
use synk_core::protocol::TransferKind;
use synk_core::sanitize::{detect_image_magic, sanitize_filename, DetectedImageFormat};
use synk_core::session::transfer::{Offer, TransferSink};
use tracing::{debug, info};
use windows_sys::Win32::Storage::FileSystem::{
    GetDiskFreeSpaceExW, GetFileAttributesW, MoveFileExW, SetFileAttributesW,
    FILE_ATTRIBUTE_HIDDEN, INVALID_FILE_ATTRIBUTES,
};

/// How many `name (n).ext` candidates are tried before giving up.
const MAX_NAME_ATTEMPTS: u32 = 10_000;

/// Temp files are named `PREFIX<random>SUFFIX`.
const PARTIAL_PREFIX: &str = ".synk-";
const PARTIAL_SUFFIX: &str = ".part";

/// Marks the file as downloaded from the Internet zone, so Explorer and `SmartScreen` warn before
/// running it (Mark of the Web).
const ZONE_IDENTIFIER: &[u8] = b"[ZoneTransfer]\r\nZoneId=3\r\n";

/// `ERROR_FILE_EXISTS` and `ERROR_ALREADY_EXISTS`: the target name is taken.
const NAME_TAKEN: [i32; 2] = [80, 183];

/// A file that was saved, as reported by `FileSink::take_saved`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SavedFile {
    pub name: String,
    pub bytes: u64,
}

struct Partial {
    /// `None` once the temp file has been closed for commit.
    file: Option<File>,
    temp: PathBuf,
    name: String,
    bytes: u64,
}

/// Receives one file at a time into `dir`.
pub(crate) struct FileSink {
    dir: PathBuf,
    receive_enabled: Arc<AtomicBool>,
    partial: Option<Partial>,
    saved: Option<SavedFile>,
}

impl FileSink {
    pub(crate) const fn new(dir: PathBuf, receive_enabled: Arc<AtomicBool>) -> Self {
        Self {
            dir,
            receive_enabled,
            partial: None,
            saved: None,
        }
    }

    /// Receive `bytes` whole as one file named `name`, like a transfer that arrived complete.
    pub(crate) fn save_whole(&mut self, name: &str, bytes: &[u8]) -> SynkResult<SavedFile> {
        let offer = Offer {
            transfer_id: 0,
            kind: TransferKind::File,
            name,
            total_bytes: bytes.len() as u64,
        };
        self.begin(&offer)?;
        let saved = self
            .write(bytes)
            .and_then(|()| self.finish(true))
            .map(|()| self.take_saved());
        match saved {
            Ok(Some(saved)) => Ok(saved),
            Ok(None) => Err(io::Error::other("the file was not saved").into()),
            Err(err) => {
                let _ = self.finish(false);
                Err(err)
            }
        }
    }

    /// The file committed by the last successful `finish(true)`, once.
    pub(crate) const fn take_saved(&mut self) -> Option<SavedFile> {
        self.saved.take()
    }

    fn commit(&self, partial: &mut Partial) -> io::Result<SavedFile> {
        let file = partial
            .file
            .take()
            .ok_or_else(|| io::Error::other("the transfer file is already closed"))?;
        file.sync_all()?;
        drop(file);
        unhide(&partial.temp);
        mark_of_the_web(&partial.temp);
        let path = move_without_replacing(&partial.temp, &self.dir, &partial.name)?;
        info!(saved = %path.display(), bytes = partial.bytes, "file received");
        let name = path.file_name().map_or_else(
            || partial.name.clone(),
            |n| n.to_string_lossy().into_owned(),
        );
        Ok(SavedFile {
            name,
            bytes: partial.bytes,
        })
    }
}

impl TransferSink for FileSink {
    fn begin(&mut self, offer: &Offer<'_>) -> SynkResult<()> {
        if !self.receive_enabled.load(Ordering::Relaxed) {
            return Err(SynkError::Config("receiving files is turned off".into()));
        }
        let name = sanitize_filename(offer.name)?;
        fs::create_dir_all(&self.dir)?;
        if free_space(&self.dir).is_some_and(|free| free < offer.total_bytes) {
            return Err(io::Error::from(ErrorKind::StorageFull).into());
        }
        let (file, temp) = create_temp(&self.dir)?;
        self.partial = Some(Partial {
            file: Some(file),
            temp,
            name,
            bytes: 0,
        });
        Ok(())
    }

    fn write(&mut self, data: &[u8]) -> SynkResult<()> {
        let partial = self
            .partial
            .as_mut()
            .ok_or_else(|| SynkError::Protocol("no file transfer is open".into()))?;
        let file = partial
            .file
            .as_mut()
            .ok_or_else(|| SynkError::Protocol("no file transfer is open".into()))?;
        file.write_all(data)?;
        partial.bytes += data.len() as u64;
        Ok(())
    }

    /// `ok = true` makes the file durable and gives it its final name. If that fails the partial
    /// file is kept so the `finish(false)` that follows can remove it. `ok = false` deletes it.
    fn finish(&mut self, ok: bool) -> SynkResult<()> {
        let Some(mut partial) = self.partial.take() else {
            return Ok(());
        };
        if !ok {
            discard(partial);
            return Ok(());
        }
        match self.commit(&mut partial) {
            Ok(saved) => {
                self.saved = Some(saved);
                Ok(())
            }
            Err(err) => {
                self.partial = Some(partial);
                Err(err.into())
            }
        }
    }
}

impl Drop for FileSink {
    fn drop(&mut self) {
        if let Some(partial) = self.partial.take() {
            discard(partial);
        }
    }
}

fn discard(partial: Partial) {
    drop(partial.file);
    if let Err(err) = fs::remove_file(&partial.temp) {
        if err.kind() != ErrorKind::NotFound {
            debug!(error = %err, "could not remove a partial download");
        }
    }
}

/// Delete the temp files that an earlier run left behind in `dir`: no transfer can be running
/// when this is called at start. Returns how many were removed.
pub(crate) fn remove_stale_partials(dir: &Path) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let is_partial = name.starts_with(PARTIAL_PREFIX) && name.ends_with(PARTIAL_SUFFIX);
        if is_partial && entry.file_type().is_ok_and(|kind| kind.is_file()) {
            match fs::remove_file(entry.path()) {
                Ok(()) => removed += 1,
                Err(err) => debug!(error = %err, "could not remove a stale partial download"),
            }
        }
    }
    if removed > 0 {
        info!(removed, "removed partial downloads left by an earlier run");
    }
    removed
}

/// The file extension for image bytes, from their magic bytes (never from a name), including the
/// formats the clipboard cannot take (HEIC, AVIF). `bin` when the content is not recognised.
pub(crate) fn image_extension(bytes: &[u8]) -> &'static str {
    match detect_image_magic(bytes) {
        Some(DetectedImageFormat::Png) => "png",
        Some(DetectedImageFormat::Jpeg) => "jpg",
        Some(DetectedImageFormat::Webp) => "webp",
        Some(DetectedImageFormat::Bmp) => "bmp",
        Some(DetectedImageFormat::Gif) => "gif",
        None => match bytes.get(4..12) {
            Some([b'f', b't', b'y', b'p', brand @ ..]) => match brand {
                b"avif" | b"avis" => "avif",
                b"heic" | b"heix" | b"hevc" | b"hevx" | b"heim" | b"heis" | b"mif1" | b"msf1" => {
                    "heic"
                }
                _ => "bin",
            },
            _ => "bin",
        },
    }
}

/// Create a new, empty, hidden temp file in `dir` under a name nothing else can have.
fn create_temp(dir: &Path) -> io::Result<(File, PathBuf)> {
    for _ in 0..100 {
        let unique = format!("{:016x}", u64::from_be_bytes(random_bytes::<8>()));
        let path = dir.join(format!("{PARTIAL_PREFIX}{unique}{PARTIAL_SUFFIX}"));
        let opened = OpenOptions::new()
            .write(true)
            .create_new(true)
            .attributes(FILE_ATTRIBUTE_HIDDEN)
            .open(&path);
        match opened {
            Ok(file) => return Ok((file, path)),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::from(ErrorKind::AlreadyExists))
}

/// Make a finished file visible: the temp file is hidden while it is being received. Only the
/// hidden attribute is cleared, and a failure leaves the (verified) file hidden but saved.
fn unhide(path: &Path) {
    let name = wide(path);
    // SAFETY: the path is NUL-terminated UTF-16.
    let attributes = unsafe { GetFileAttributesW(name.as_ptr()) };
    if attributes == INVALID_FILE_ATTRIBUTES {
        debug!("could not read the attributes of a received file");
        return;
    }
    // SAFETY: as above.
    if unsafe { SetFileAttributesW(name.as_ptr(), attributes & !FILE_ATTRIBUTE_HIDDEN) } == 0 {
        debug!("could not make a received file visible");
    }
}

/// Best effort: file systems without alternate data streams (FAT, exFAT) simply go without.
fn mark_of_the_web(path: &Path) {
    let mut stream = path.as_os_str().to_owned();
    stream.push(":Zone.Identifier");
    if let Err(err) = fs::write(&stream, ZONE_IDENTIFIER) {
        debug!(error = %err, "could not add the Mark of the Web");
    }
}

/// Rename `temp` to `dir\name`, or to `name (1)`, `name (2)`, ... when that name is taken. The
/// rename itself refuses to replace an existing file, so two writers can never clobber each other.
fn move_without_replacing(temp: &Path, dir: &Path, name: &str) -> io::Result<PathBuf> {
    let from = wide(temp);
    for attempt in 0..MAX_NAME_ATTEMPTS {
        let target = dir.join(numbered(name, attempt));
        // SAFETY: both paths are NUL-terminated UTF-16; flags 0 means "do not replace".
        let moved = unsafe { MoveFileExW(from.as_ptr(), wide(&target).as_ptr(), 0) };
        if moved != 0 {
            return Ok(target);
        }
        let err = io::Error::last_os_error();
        if !err
            .raw_os_error()
            .is_some_and(|code| NAME_TAKEN.contains(&code))
        {
            return Err(err);
        }
    }
    Err(io::Error::from(ErrorKind::AlreadyExists))
}

/// `name` for attempt 0, then `stem (n).ext`.
fn numbered(name: &str, attempt: u32) -> String {
    if attempt == 0 {
        return name.to_owned();
    }
    let path = Path::new(name);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or(name);
    match path.extension().and_then(|e| e.to_str()) {
        Some(ext) => format!("{stem} ({attempt}).{ext}"),
        None => format!("{stem} ({attempt})"),
    }
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

/// Bytes available to this user on the volume holding `dir`; `None` when it cannot be determined.
fn free_space(dir: &Path) -> Option<u64> {
    let mut available = 0u64;
    // SAFETY: `dir` is NUL-terminated and the out-pointer is valid; the other two are optional.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide(dir).as_ptr(),
            &raw mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(available)
}

#[cfg(test)]
mod tests {
    use synk_core::crypto::sha256;
    use synk_core::protocol::{ControlFrame, TransferKind};
    use synk_core::session::transfer::TransferReceiver;

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("synk-files-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn names(&self) -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(&self.0)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn receiver(dir: &TempDir, enabled: bool, max: u64) -> TransferReceiver<FileSink> {
        let sink = FileSink::new(dir.0.clone(), Arc::new(AtomicBool::new(enabled)));
        TransferReceiver::new(sink, max, max)
    }

    fn offer(id: u64, name: &str, total: u64) -> ControlFrame {
        ControlFrame::TransferOffer {
            transfer_id: id,
            kind: TransferKind::File,
            name: name.into(),
            total_bytes: total,
        }
    }

    fn chunk(id: u64, offset: u64, data: &[u8]) -> ControlFrame {
        ControlFrame::TransferChunk {
            transfer_id: id,
            offset,
            data: data.to_vec(),
        }
    }

    fn complete(id: u64, data: &[u8]) -> ControlFrame {
        ControlFrame::TransferComplete {
            transfer_id: id,
            sha256: sha256(data),
        }
    }

    fn result_ok(frame: Option<ControlFrame>) -> bool {
        match frame {
            Some(ControlFrame::TransferResult { ok, .. }) => ok,
            other => panic!("expected a TransferResult, got {other:?}"),
        }
    }

    fn receive(rx: &mut TransferReceiver<FileSink>, id: u64, name: &str, data: &[u8]) -> bool {
        assert!(rx.handle(&offer(id, name, data.len() as u64)).is_none());
        let (head, tail) = data.split_at(data.len() / 2);
        assert!(rx.handle(&chunk(id, 0, head)).is_none());
        assert!(rx.handle(&chunk(id, head.len() as u64, tail)).is_none());
        result_ok(rx.handle(&complete(id, data)))
    }

    #[test]
    fn a_verified_file_lands_under_its_name_with_the_mark_of_the_web() {
        let dir = TempDir::new("motw");
        let mut rx = receiver(&dir, true, 1 << 20);
        assert!(receive(&mut rx, 1, "clip.mp4", b"media payload"));
        assert_eq!(dir.names(), ["clip.mp4"]);
        let path = dir.0.join("clip.mp4");
        assert_eq!(fs::read(&path).unwrap(), b"media payload");
        let zone = fs::read_to_string(format!("{}:Zone.Identifier", path.display())).unwrap();
        assert!(zone.contains("ZoneId=3"));
    }

    #[test]
    fn a_name_collision_gets_a_suffix_and_never_replaces_the_existing_file() {
        let dir = TempDir::new("collision");
        fs::write(dir.0.join("clip.mp4"), b"precious").unwrap();
        let mut rx = receiver(&dir, true, 1 << 20);
        assert!(receive(&mut rx, 1, "clip.mp4", b"first"));
        assert!(receive(&mut rx, 2, "clip.mp4", b"second"));
        assert_eq!(dir.names(), ["clip (1).mp4", "clip (2).mp4", "clip.mp4"]);
        assert_eq!(fs::read(dir.0.join("clip.mp4")).unwrap(), b"precious");
        assert_eq!(fs::read(dir.0.join("clip (1).mp4")).unwrap(), b"first");
        assert_eq!(fs::read(dir.0.join("clip (2).mp4")).unwrap(), b"second");
    }

    #[test]
    fn a_hash_mismatch_fails_the_transfer_and_leaves_nothing_behind() {
        let dir = TempDir::new("mismatch");
        let mut rx = receiver(&dir, true, 1 << 20);
        assert!(rx.handle(&offer(1, "bad.bin", 4)).is_none());
        assert!(rx.handle(&chunk(1, 0, b"abcd")).is_none());
        assert!(!result_ok(rx.handle(&complete(1, b"abce"))));
        assert_eq!(dir.names().len(), 0);
    }

    #[test]
    fn a_cancelled_transfer_leaves_no_temp_file() {
        let dir = TempDir::new("cancel");
        let mut rx = receiver(&dir, true, 1 << 20);
        assert!(rx.handle(&offer(1, "big.bin", 100)).is_none());
        assert!(rx.handle(&chunk(1, 0, b"partial")).is_none());
        assert_eq!(dir.names().len(), 1);
        assert!(!result_ok(
            rx.handle(&ControlFrame::TransferCancel { transfer_id: 1 })
        ));
        assert_eq!(dir.names().len(), 0);
    }

    #[test]
    fn a_receiver_dropped_mid_transfer_deletes_the_partial_file() {
        let dir = TempDir::new("dropped");
        let mut rx = receiver(&dir, true, 1 << 20);
        assert!(rx.handle(&offer(1, "big.bin", 100)).is_none());
        assert!(rx.handle(&chunk(1, 0, b"partial")).is_none());
        drop(rx);
        assert_eq!(dir.names().len(), 0);
    }

    #[test]
    fn an_offer_over_the_limit_is_refused_before_anything_is_written() {
        let dir = TempDir::new("limit");
        let mut rx = receiver(&dir, true, 10);
        assert!(!result_ok(rx.handle(&offer(1, "big.bin", 11))));
        assert_eq!(dir.names().len(), 0);
        assert!(receive(&mut rx, 2, "ok.bin", b"0123456789"));
    }

    #[test]
    fn an_offer_while_receiving_is_disabled_is_refused() {
        let dir = TempDir::new("disabled");
        let mut rx = receiver(&dir, false, 1 << 20);
        match rx.handle(&offer(1, "a.txt", 1)) {
            Some(ControlFrame::TransferResult {
                ok: false, reason, ..
            }) => assert!(reason.contains("turned off"), "{reason}"),
            other => panic!("expected a refusal, got {other:?}"),
        }
        assert_eq!(dir.names().len(), 0);
    }

    #[test]
    fn an_offer_larger_than_the_free_space_is_refused() {
        let dir = TempDir::new("space");
        let mut rx = receiver(&dir, true, u64::MAX);
        match rx.handle(&offer(1, "huge.bin", u64::MAX / 2)) {
            Some(ControlFrame::TransferResult {
                ok: false, reason, ..
            }) => assert_eq!(reason, "disk full"),
            other => panic!("expected a refusal, got {other:?}"),
        }
        assert_eq!(dir.names().len(), 0);
    }

    #[test]
    fn hostile_names_are_refused() {
        let dir = TempDir::new("names");
        let mut rx = receiver(&dir, true, 1 << 20);
        for name in ["..\\evil.exe", "a:stream", "CON", "", "dir/file"] {
            assert!(!result_ok(rx.handle(&offer(9, name, 1))), "{name:?}");
        }
        assert_eq!(dir.names().len(), 0);
    }

    #[test]
    fn stale_partial_files_are_removed_and_nothing_else() {
        let dir = TempDir::new("stale");
        for name in [
            ".synk-0011223344556677.part",
            ".synk-aabb.part",
            "keep.part",
            "notes.txt",
        ] {
            fs::write(dir.0.join(name), b"x").unwrap();
        }
        fs::create_dir(dir.0.join(".synk-folder.part")).unwrap();

        assert_eq!(remove_stale_partials(&dir.0), 2);
        assert_eq!(dir.names(), [".synk-folder.part", "keep.part", "notes.txt"]);
        assert_eq!(remove_stale_partials(&dir.0.join("missing")), 0);
    }

    #[test]
    fn the_temp_file_is_hidden_while_receiving_and_visible_once_committed() {
        use std::os::windows::fs::MetadataExt;

        let dir = TempDir::new("hidden");
        let mut rx = receiver(&dir, true, 1 << 20);
        assert!(rx.handle(&offer(1, "a.bin", 4)).is_none());
        let temp = dir.0.join(&dir.names()[0]);
        let hidden = |path: &Path| fs::metadata(path).unwrap().file_attributes() & 2 != 0;
        assert!(hidden(&temp), "{temp:?} should be hidden");

        assert!(rx.handle(&chunk(1, 0, b"data")).is_none());
        assert!(result_ok(rx.handle(&complete(1, b"data"))));
        assert!(!hidden(&dir.0.join("a.bin")));
    }

    #[test]
    fn a_whole_buffer_is_saved_like_a_received_file() {
        let dir = TempDir::new("whole");
        let mut sink = FileSink::new(dir.0.clone(), Arc::new(AtomicBool::new(true)));
        let saved = sink.save_whole("clipboard-image.heic", b"payload").unwrap();
        assert_eq!(saved.name, "clipboard-image.heic");
        let again = sink.save_whole("clipboard-image.heic", b"more").unwrap();
        assert_eq!(again.name, "clipboard-image (1).heic");
        assert_eq!(
            dir.names(),
            ["clipboard-image (1).heic", "clipboard-image.heic"]
        );

        let mut off = FileSink::new(dir.0.clone(), Arc::new(AtomicBool::new(false)));
        assert!(off.save_whole("x.bin", b"1").is_err());
        assert_eq!(dir.names().len(), 2);
    }

    #[test]
    fn image_extensions_come_from_the_content() {
        let ftyp =
            |brand: &[u8; 4]| [&[0, 0, 0, 24, b'f', b't', b'y', b'p'][..], brand, &[0; 8]].concat();
        assert_eq!(
            image_extension(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]),
            "png"
        );
        assert_eq!(
            image_extension(&[0xFF, 0xD8, 0xFF, 0xE0, 0, 0, 0, 0]),
            "jpg"
        );
        assert_eq!(image_extension(&ftyp(b"heic")), "heic");
        assert_eq!(image_extension(&ftyp(b"mif1")), "heic");
        assert_eq!(image_extension(&ftyp(b"avif")), "avif");
        assert_eq!(image_extension(&ftyp(b"mp42")), "bin");
        assert_eq!(image_extension(b"plain text"), "bin");
        assert_eq!(image_extension(b""), "bin");
    }

    #[test]
    fn numbered_names_keep_the_extension() {
        assert_eq!(numbered("a.txt", 0), "a.txt");
        assert_eq!(numbered("a.txt", 3), "a (3).txt");
        assert_eq!(numbered("a.tar.gz", 1), "a.tar (1).gz");
        assert_eq!(numbered("noext", 2), "noext (2)");
    }
}
