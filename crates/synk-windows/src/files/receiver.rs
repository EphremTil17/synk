//! Incoming files on disk. A file of any size is taken unless it would leave less than
//! `FREE_MARGIN` free on the save volume, counting what the files already being received on that
//! volume still need. Each one is written to a partial file in the save root's hidden partial area, next to its
//! resume record (files of more than one piece, the only ones that can resume, so only theirs are
//! kept), so an interrupted transfer can continue later. A folder transfer's folder name is held
//! there too: reserved until the folder has arrived, then kept 7 days without reserving the name,
//! for directories that come late; and each committed file's key and size for 7 days, so a file
//! whose verdict was lost is not received twice. Once verified it is committed on a small worker
//! pool (flush, modified time, Mark of the Web, then a rename into its category folder under a
//! name that never replaces an existing file).

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::{FileExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use synk_core::crypto::random_bytes;
use synk_core::error::{SynkError, SynkResult};
use synk_core::sanitize::{detect_image_magic, sanitize_name, DetectedImageFormat};
use synk_core::transfer::{
    free_folder_name, Commit, FileSink, FileSource, Held, IncomingFile, Placement, PlacementPolicy,
    ResumeRecord, Source, FOLDERS_DIR, FREE_MARGIN, PIECE_BYTES,
};
use tracing::{debug, info};
use windows_sys::Win32::Storage::FileSystem::{
    GetDiskFreeSpaceExW, GetDriveTypeW, GetFileAttributesW, GetVolumePathNameW, MoveFileExW,
    SetFileAttributesW, FILE_ATTRIBUTE_HIDDEN, FILE_FLAG_BACKUP_SEMANTICS, FILE_WRITE_ATTRIBUTES,
    INVALID_FILE_ATTRIBUTES,
};
use windows_sys::Win32::System::WindowsProgramming::{
    DRIVE_NO_ROOT_DIR, DRIVE_REMOTE, DRIVE_UNKNOWN,
};

/// The hidden folder in the save root that holds partial files, their resume records and the
/// folder each folder transfer was given.
pub(crate) const PARTIAL_DIR: &str = ".synk-partial";

/// Partials, records, folder names and received-file marks untouched for this long are deleted.
pub(crate) const PARTIAL_MAX_AGE: Duration = Duration::from_hours(7 * 24);

/// The extension of the mark a committed file leaves in the partial area (its size inside).
const RECEIVED_EXT: &str = "got";

/// The folder name of a folder transfer on its way (it reserves the name) and of one that has
/// arrived (it does not), in the partial area.
const GROUP_EXT: &str = "grp";
const ARRIVED_EXT: &str = "gone";

/// How many `name (n).ext` candidates are tried before giving up.
const MAX_NAME_ATTEMPTS: u32 = 10_000;

/// Temp files of versions before 0.3.0 were `PREFIX<random>SUFFIX` in the save root.
const LEGACY_PREFIX: &str = ".synk-";
const LEGACY_SUFFIX: &str = ".part";

/// Marks the file as downloaded from the Internet zone, so Explorer and `SmartScreen` warn before
/// running it (Mark of the Web).
const ZONE_IDENTIFIER: &[u8] = b"[ZoneTransfer]\r\nZoneId=3\r\n";

/// `ERROR_FILE_EXISTS` and `ERROR_ALREADY_EXISTS`: the target name is taken.
const NAME_TAKEN: [i32; 2] = [80, 183];

/// Why a file that does not fit is refused; the phone shows it on its row.
pub(crate) const NO_SPACE: &str = "Not enough free space on the PC";

/// The save root in use; it can change while Synk runs.
pub(crate) type SaveRoot = Arc<RwLock<PathBuf>>;

/// The volume holding a directory and the room on it.
pub(crate) struct Volume {
    /// Where the volume is mounted (`C:\`): promises of space are counted per volume.
    pub root: PathBuf,
    /// Bytes available to this user.
    pub free: u64,
}

/// Finds the volume holding a directory; `None` when it cannot be determined.
pub(crate) type FreeSpace = Arc<dyn Fn(&Path) -> Option<Volume> + Send + Sync>;

/// UTF-16 units of the longest volume mount point read back.
const VOLUME_PATH_UNITS: u32 = 1024;

/// Told where each committed file ended up (by transfer id), before the peer hears the verdict.
pub(crate) type OnSaved = Arc<dyn Fn(u64, &Path) + Send + Sync>;

pub(crate) fn current_root(root: &SaveRoot) -> PathBuf {
    root.read().unwrap_or_else(PoisonError::into_inner).clone()
}

/// A file being received: its partial in the save root it started in.
pub(crate) struct DiskPartial {
    transfer_id: u64,
    file: File,
    root: PathBuf,
    /// The partial area path without extension: `.part` holds the data, `.rec` the record.
    stem: PathBuf,
    /// Where the finished file goes, relative to `root`.
    rel: PathBuf,
    /// More than one piece, so a kept partial can resume.
    resumable: bool,
    /// The offered size, remembered with the file key once committed (`already_received`);
    /// `None` for what was not offered (a clipboard image saved whole).
    offered_size: Option<u64>,
    /// The partial's length as far as this side wrote or truncated it.
    len: u64,
    /// Free bytes this file still needs: its size less `len`. Written bytes leave the free space
    /// and the promise at once, so nothing is counted twice.
    reserved: u64,
    /// The volume the promise is counted on (`Volume::root`).
    volume: PathBuf,
}

impl DiskPartial {
    pub(crate) const fn transfer_id(&self) -> u64 {
        self.transfer_id
    }
}

type Job = Box<dyn FnOnce() + Send>;

/// Runs commits on a few threads, so a slow flush never holds up the next file. The threads end
/// once the pool is dropped and its queue is empty.
pub(crate) struct CommitPool {
    jobs: Option<mpsc::Sender<Job>>,
}

impl CommitPool {
    /// A pool of `threads` workers; when none can be started, jobs run on the caller's thread.
    pub(crate) fn new(threads: usize) -> Self {
        let (jobs, queue) = mpsc::channel::<Job>();
        let queue = Arc::new(Mutex::new(queue));
        let started = (0..threads.max(1))
            .filter(|n| {
                let queue = Arc::clone(&queue);
                thread::Builder::new()
                    .name(format!("synk-commit-{n}"))
                    .spawn(move || loop {
                        let job = lock(&queue).recv();
                        match job {
                            Ok(job) => job(),
                            Err(_) => return,
                        }
                    })
                    .is_ok()
            })
            .count();
        Self {
            jobs: (started > 0).then_some(jobs),
        }
    }

    fn run(&self, job: impl FnOnce() + Send + 'static) {
        match &self.jobs {
            Some(jobs) => {
                if let Err(mpsc::SendError(job)) = jobs.send(Box::new(job)) {
                    job();
                }
            }
            None => job(),
        }
    }
}

/// Receives files and folders into the save root.
pub(crate) struct DiskSink {
    root: SaveRoot,
    receive_enabled: Arc<AtomicBool>,
    pool: CommitPool,
    /// Modified times of the directories received, put back after anything is created in them.
    dir_times: Arc<Mutex<HashMap<PathBuf, u64>>>,
    on_saved: OnSaved,
    write_delay: Duration,
    /// Bytes promised to the files being received, per volume, so two offers cannot count the
    /// same space and a file on one volume holds none on another.
    promised: HashMap<PathBuf, u64>,
    free_space: FreeSpace,
}

impl DiskSink {
    pub(crate) fn new(
        root: SaveRoot,
        receive_enabled: Arc<AtomicBool>,
        commit_threads: usize,
        on_saved: OnSaved,
    ) -> Self {
        Self {
            root,
            receive_enabled,
            pool: CommitPool::new(commit_threads),
            dir_times: Arc::default(),
            on_saved,
            write_delay: Duration::ZERO,
            promised: HashMap::new(),
            free_space: Arc::new(volume_of),
        }
    }

    /// Ask `free_space` which volume holds the save root and how much room it has: a stand-in
    /// for full or separate disks in tests.
    pub(crate) fn with_free_space(mut self, free_space: FreeSpace) -> Self {
        self.free_space = free_space;
        self
    }

    /// The volume `needed` more bytes would go to in `dir`, when they fit there next to what the
    /// files being received on it still need, with `FREE_MARGIN` to spare. A volume of unknown
    /// size takes anything, counted under `dir` itself.
    fn room(&self, dir: &Path, needed: u64) -> SynkResult<PathBuf> {
        let Some(volume) = (self.free_space)(dir) else {
            return Ok(dir.to_owned());
        };
        let promised = self.promised.get(&volume.root).copied().unwrap_or(0);
        if volume.free.saturating_sub(promised) >= needed.saturating_add(FREE_MARGIN) {
            Ok(volume.root)
        } else {
            Err(SynkError::Refused(NO_SPACE.into()))
        }
    }

    fn promise(&mut self, volume: &Path, bytes: u64) {
        if bytes > 0 {
            *self.promised.entry(volume.to_owned()).or_default() += bytes;
        }
    }

    fn release(&mut self, volume: &Path, bytes: u64) {
        if let Some(promised) = self.promised.get_mut(volume) {
            *promised = promised.saturating_sub(bytes);
            if *promised == 0 {
                self.promised.remove(volume);
            }
        }
    }

    /// Make every write take at least `delay`: a stand-in for a slow disk in tests.
    pub(crate) const fn with_write_delay(mut self, delay: Duration) -> Self {
        self.write_delay = delay;
        self
    }

    fn check_enabled(&self) -> SynkResult<()> {
        if self.receive_enabled.load(Ordering::Relaxed) {
            Ok(())
        } else {
            Err(SynkError::Config("receiving files is turned off".into()))
        }
    }
}

impl FileSink for DiskSink {
    type Partial = DiskPartial;

    fn begin(&mut self, file: &IncomingFile<'_>) -> SynkResult<(DiskPartial, Option<Held>)> {
        self.check_enabled()?;
        let root = current_root(&self.root);
        let area = partial_area(&root)?;
        let stem = area.join(hex(&file.file_key));
        let (part, rec) = (stem.with_extension("part"), stem.with_extension("rec"));

        // A file of one piece never resumes, so it needs no record.
        let resumable = file.size > PIECE_BYTES;
        let kept = resumable
            .then(|| fs::read(&rec).ok())
            .flatten()
            .and_then(|bytes| ResumeRecord::parse(&bytes))
            .filter(|record| record.is_for(file))
            .and_then(|_| {
                let data = OpenOptions::new().write(true).open(&part).ok()?;
                let held = FileSource::new(File::open(&part).ok()?).ok()?;
                Some((data, held))
            });
        let held_len = kept.as_ref().map_or(0, |(_, held)| held.size());
        let needed = file.size.saturating_sub(held_len);
        let volume = self.room(&area, needed)?;
        let (data, held) = if let Some((data, held)) = kept {
            (data, Some(Box::new(held) as Held))
        } else {
            let data = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&part)?;
            if resumable {
                let record = ResumeRecord::new(file, part.to_string_lossy());
                fs::write(&rec, record.encode())?;
            }
            (data, None)
        };
        self.promise(&volume, needed);
        Ok((
            DiskPartial {
                transfer_id: file.transfer_id,
                file: data,
                root,
                stem,
                rel: file.placement.relative_path(),
                resumable,
                offered_size: Some(file.size),
                len: held_len,
                reserved: needed,
                volume,
            },
            held,
        ))
    }

    fn make_dir(&mut self, dir: &IncomingFile<'_>) -> SynkResult<()> {
        self.check_enabled()?;
        let path = current_root(&self.root).join(dir.placement.relative_path());
        fs::create_dir_all(&path)?;
        if dir.mtime_ms != 0 {
            set_dir_time(&path, dir.mtime_ms);
            lock(&self.dir_times).insert(path.clone(), dir.mtime_ms);
        }
        if let Some(parent) = path.parent() {
            restore_dir_time(&self.dir_times, parent);
        }
        Ok(())
    }

    /// The folder held for `group_key` in the current root's partial area (on its way, or
    /// arrived in the last 7 days: its late directories go there too), or a name neither taken
    /// there nor held for another folder still on its way.
    fn group_folder(&mut self, group_key: &[u8; 16], folder: &str) -> SynkResult<String> {
        self.check_enabled()?;
        let root = current_root(&self.root);
        let area = partial_area(&root)?;
        if let Some(arrived) = read_group(&group_file(&area, group_key, ARRIVED_EXT)) {
            return Ok(arrived);
        }
        let groups = load_groups(&area);
        let chosen = groups.get(group_key).cloned().unwrap_or_else(|| {
            let folders = root.join(FOLDERS_DIR);
            free_folder_name(folder, |name| {
                folders.join(name).exists() || groups.values().any(|taken| taken == name)
            })
        });
        // Written on every use, so the sweep keeps the name while the transfer is alive.
        fs::write(group_file(&area, group_key, GROUP_EXT), &chosen)?;
        Ok(chosen)
    }

    fn truncate(&mut self, partial: &mut DiskPartial, len: u64) -> SynkResult<()> {
        partial.file.set_len(len)?;
        // The cut bytes are free again, and needed again.
        let freed = partial.len.saturating_sub(len);
        partial.len = partial.len.min(len);
        partial.reserved += freed;
        self.promise(&partial.volume, freed);
        Ok(())
    }

    fn write_at(&mut self, partial: &mut DiskPartial, offset: u64, data: &[u8]) -> SynkResult<()> {
        if !self.write_delay.is_zero() {
            thread::sleep(self.write_delay);
        }
        let mut written = 0;
        while written < data.len() {
            let n = partial
                .file
                .seek_write(&data[written..], offset + written as u64)?;
            if n == 0 {
                return Err(io::Error::from(ErrorKind::WriteZero).into());
            }
            written += n;
        }
        let end = offset.saturating_add(data.len() as u64);
        let grown = end.saturating_sub(partial.len).min(partial.reserved);
        partial.len = partial.len.max(end);
        partial.reserved -= grown;
        self.release(&partial.volume, grown);
        Ok(())
    }

    fn commit(&mut self, partial: DiskPartial, mtime_ms: u64, done: Commit) {
        self.release(&partial.volume, partial.reserved);
        let dir_times = Arc::clone(&self.dir_times);
        let on_saved = Arc::clone(&self.on_saved);
        self.pool.run(move || {
            let id = partial.transfer_id;
            let result = publish(partial, mtime_ms, &dir_times);
            if let Ok(path) = &result {
                on_saved(id, path);
            }
            done.finish(result.map(|_| ()).map_err(SynkError::from));
        });
    }

    fn abort(&mut self, partial: DiskPartial, keep: bool) {
        let DiskPartial {
            file,
            stem,
            resumable,
            reserved,
            volume,
            ..
        } = partial;
        self.release(&volume, reserved);
        drop(file);
        if !keep || !resumable {
            remove_partial(&stem);
        }
    }

    fn discard(&mut self, key: &[u8; 16], whole_group: bool) {
        discard_partials(&current_root(&self.root), key, whole_group);
    }

    /// The current root committed this file (same key and size) less than 7 days ago.
    fn already_received(&mut self, file: &IncomingFile<'_>) -> bool {
        let mark = current_root(&self.root)
            .join(PARTIAL_DIR)
            .join(hex(&file.file_key))
            .with_extension(RECEIVED_EXT);
        let fresh = fs::metadata(&mark).is_ok_and(|meta| {
            meta.modified()
                .is_ok_and(|at| at.elapsed().unwrap_or_default() < PARTIAL_MAX_AGE)
        });
        fresh
            && fs::read_to_string(&mark)
                .is_ok_and(|text| text.trim().parse::<u64>().ok() == Some(file.size))
    }
}

/// Make the partial durable and move it into place. On failure the partial and its record go.
fn publish(
    partial: DiskPartial,
    mtime_ms: u64,
    dir_times: &Mutex<HashMap<PathBuf, u64>>,
) -> io::Result<PathBuf> {
    let DiskPartial {
        file,
        root,
        stem,
        rel,
        offered_size,
        ..
    } = partial;
    let result = (|| {
        let part = stem.with_extension("part");
        // The mark goes first: writing its stream would change the file's modified time.
        mark_of_the_web(&part);
        file.sync_all()?;
        if let Some(at) = system_time(mtime_ms) {
            file.set_modified(at)?;
        }
        drop(file);
        let target = root.join(&rel);
        let dir = target.parent().unwrap_or(&root);
        let name = target
            .file_name()
            .map_or_else(|| "file".into(), |n| n.to_string_lossy().into_owned());
        fs::create_dir_all(dir)?;
        let path = move_without_replacing(&part, dir, &name)?;
        restore_dir_time(dir_times, dir);
        Ok(path)
    })();
    match &result {
        Ok(path) => {
            let _ = fs::remove_file(stem.with_extension("rec"));
            if let Some(size) = offered_size {
                // Before the verdict goes out: a re-offer after a lost verdict finds it.
                let mark = stem.with_extension(RECEIVED_EXT);
                if let Err(err) = fs::write(mark, size.to_string()) {
                    debug!(error = %err, "could not remember a received file");
                }
            }
            info!(saved = %path.display(), "file received");
        }
        Err(_) => {
            remove_partial(&stem);
        }
    }
    result
}

/// Save `bytes` whole as a received file called `name` (placed by its category) in `root`.
/// Returns where it was saved.
pub(crate) fn save_whole(
    root: &Path,
    receive_enabled: &AtomicBool,
    name: &str,
    bytes: &[u8],
) -> SynkResult<PathBuf> {
    if !receive_enabled.load(Ordering::Relaxed) {
        return Err(SynkError::Config("receiving files is turned off".into()));
    }
    let area = partial_area(root)?;
    let stem = area.join(hex(&random_bytes::<16>()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(stem.with_extension("part"))?;
    io::Write::write_all(&mut file, bytes)?;
    let partial = DiskPartial {
        transfer_id: 0,
        file,
        root: root.to_owned(),
        stem,
        rel: Placement::single(name, PlacementPolicy::ByCategory).relative_path(),
        resumable: false,
        offered_size: None,
        len: 0,
        reserved: 0,
        volume: PathBuf::new(),
    };
    Ok(publish(partial, 0, &Mutex::default())?)
}

/// Delete what an earlier run left behind: partials, records, folder names and received-file
/// marks in the partial area untouched for `max_age`, and the temp files of versions before 0.3.0 in `root` (no
/// transfer writes those any more). Returns how many files were removed.
pub(crate) fn sweep_partials(root: &Path, max_age: Duration) -> usize {
    let now = SystemTime::now();
    let mut removed = 0;
    let mut remove = |path: &Path| match fs::remove_file(path) {
        Ok(()) => removed += 1,
        Err(err) => debug!(error = %err, "could not remove a stale partial download"),
    };
    if let Ok(entries) = fs::read_dir(root.join(PARTIAL_DIR)) {
        for entry in entries.flatten() {
            let stale = entry.metadata().is_ok_and(|meta| {
                meta.is_file()
                    && meta
                        .modified()
                        .is_ok_and(|at| now.duration_since(at).unwrap_or_default() >= max_age)
            });
            if stale {
                remove(&entry.path());
            }
        }
    }
    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let legacy = name.starts_with(LEGACY_PREFIX)
                && name.ends_with(LEGACY_SUFFIX)
                && entry.file_type().is_ok_and(|kind| kind.is_file());
            if legacy {
                remove(&entry.path());
            }
        }
    }
    if removed > 0 {
        info!(removed, "removed stale partial downloads");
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

/// Lowercase hex of `bytes`.
pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

/// The 16 bytes `hex` wrote; `None` for anything else.
pub(crate) fn unhex(text: &str) -> Option<[u8; 16]> {
    let mut out = [0u8; 16];
    if text.len() != 32 {
        return None;
    }
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(text.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(out)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The partial area of `root`, created (hidden) when missing.
fn partial_area(root: &Path) -> io::Result<PathBuf> {
    let area = root.join(PARTIAL_DIR);
    if !area.is_dir() {
        fs::create_dir_all(&area)?;
        hide(&area);
    }
    Ok(area)
}

/// Delete what `root` keeps of the file `key` (with `whole_group`: of every member of the
/// folder transfer `key`, and the folder name it was given). True when a partial download was
/// there.
pub(crate) fn discard_partials(root: &Path, key: &[u8; 16], whole_group: bool) -> bool {
    let area = root.join(PARTIAL_DIR);
    if !whole_group {
        return remove_partial(&area.join(hex(key)));
    }
    let mut removed = false;
    for (stem, record) in records(&area) {
        if record.group.is_some_and(|group| group.key == *key) {
            removed |= remove_partial(&stem);
        }
    }
    for ext in [GROUP_EXT, ARRIVED_EXT] {
        let _ = fs::remove_file(group_file(&area, key, ext));
    }
    removed
}

/// Whether `root` is on a local drive that is there now, so its partials can be dropped without
/// waiting on a network share (never asked: it could hang for the network's timeout) or a missing
/// drive.
pub(crate) fn on_local_drive(root: &Path) -> bool {
    let Some(Component::Prefix(prefix)) = root.components().next() else {
        return false;
    };
    if !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) {
        return false;
    }
    let mut drive = prefix.as_os_str().to_owned();
    drive.push("\\");
    let drive = PathBuf::from(drive);
    // SAFETY: the drive's root is NUL-terminated.
    let kind = unsafe { GetDriveTypeW(wide(&drive).as_ptr()) };
    !matches!(kind, DRIVE_UNKNOWN | DRIVE_NO_ROOT_DIR | DRIVE_REMOTE) && drive.is_dir()
}

/// Forget that the files `keys` (hex) were received here, so they are taken again if offered.
pub(crate) fn forget_received(root: &Path, keys: &[String]) {
    let area = root.join(PARTIAL_DIR);
    for key in keys {
        let _ = fs::remove_file(area.join(key).with_extension(RECEIVED_EXT));
    }
}

/// The folder transfer `key` has arrived in `root`: its name no longer holds a later folder
/// off (once the user deletes the folder, the name is free), but directories of it that come
/// late, after a reconnect, still find it for 7 days.
pub(crate) fn group_arrived(root: &Path, key: &[u8; 16]) {
    let area = root.join(PARTIAL_DIR);
    let held = group_file(&area, key, GROUP_EXT);
    if let Some(folder) = read_group(&held) {
        // Written afresh, so the 7 days count from now.
        if fs::write(group_file(&area, key, ARRIVED_EXT), folder).is_ok() {
            let _ = fs::remove_file(held);
        }
    }
}

fn group_file(area: &Path, key: &[u8; 16], ext: &str) -> PathBuf {
    area.join(hex(key)).with_extension(ext)
}

/// The folder name stored at `path`, sanitized like any name from outside.
fn read_group(path: &Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|folder| sanitize_name(&folder))
}

/// Every resume record in the partial area, with the path of its partial (without extension).
fn records(area: &Path) -> Vec<(PathBuf, ResumeRecord)> {
    let Ok(entries) = fs::read_dir(area) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension()? != "rec" {
                return None;
            }
            let record = ResumeRecord::parse(&fs::read(&path).ok()?)?;
            Some((path.with_extension(""), record))
        })
        .collect()
}

/// The folder each folder transfer still on its way was given: from the resume records of its
/// kept partials, and from the `.grp` names, which also cover a folder paused between two
/// members (when no partial, and so no record, is left) and folders of small files (which keep
/// no records). Names are sanitized as they are read back, like any name from outside.
fn load_groups(area: &Path) -> HashMap<[u8; 16], String> {
    let mut groups: HashMap<[u8; 16], String> = records(area)
        .into_iter()
        .filter_map(|(_, record)| {
            record
                .group
                .map(|group| (group.key, sanitize_name(&group.folder)))
        })
        .collect();
    let Ok(entries) = fs::read_dir(area) else {
        return groups;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == GROUP_EXT) {
            let key = path.file_stem().and_then(|s| s.to_str()).and_then(unhex);
            if let (Some(key), Some(folder)) = (key, read_group(&path)) {
                groups.insert(key, folder);
            }
        }
    }
    groups
}

/// Remove a partial download and its resume record; true when the download was there.
fn remove_partial(stem: &Path) -> bool {
    let mut removed = false;
    for ext in ["part", "rec"] {
        match fs::remove_file(stem.with_extension(ext)) {
            Ok(()) => removed |= ext == "part",
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => debug!(error = %err, "could not remove a partial download"),
        }
    }
    removed
}

fn system_time(mtime_ms: u64) -> Option<SystemTime> {
    (mtime_ms != 0).then(|| UNIX_EPOCH + Duration::from_millis(mtime_ms))
}

/// Best effort: a directory whose time cannot be set keeps the time it got.
fn set_dir_time(path: &Path, mtime_ms: u64) {
    let Some(at) = system_time(mtime_ms) else {
        return;
    };
    let set = OpenOptions::new()
        .access_mode(FILE_WRITE_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .and_then(|dir| dir.set_modified(at));
    if let Err(err) = set {
        debug!(error = %err, "could not set a received folder's modified time");
    }
}

/// Creating something in `dir` changed its modified time: put back the one it was received with.
fn restore_dir_time(dir_times: &Mutex<HashMap<PathBuf, u64>>, dir: &Path) {
    let time = lock(dir_times).get(dir).copied();
    if let Some(mtime_ms) = time {
        set_dir_time(dir, mtime_ms);
    }
}

fn hide(path: &Path) {
    let name = wide(path);
    // SAFETY: the path is NUL-terminated UTF-16.
    let attributes = unsafe { GetFileAttributesW(name.as_ptr()) };
    if attributes != INVALID_FILE_ATTRIBUTES {
        // SAFETY: as above.
        unsafe { SetFileAttributesW(name.as_ptr(), attributes | FILE_ATTRIBUTE_HIDDEN) };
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

/// Rename `from` to `dir\name`, or to `name (2)`, `name (3)`, ... when that name is taken, as a
/// folder's second copy is named. The rename itself refuses to replace an existing file, so two
/// writers can never clobber each other.
fn move_without_replacing(from: &Path, dir: &Path, name: &str) -> io::Result<PathBuf> {
    let from = wide(from);
    for copy in 1..=MAX_NAME_ATTEMPTS {
        let target = dir.join(numbered(name, copy));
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

/// The name of copy `copy` of `name`: `name` itself for the first, then `stem (copy).ext`.
fn numbered(name: &str, copy: u32) -> String {
    if copy <= 1 {
        return name.to_owned();
    }
    let path = Path::new(name);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or(name);
    match path.extension().and_then(|e| e.to_str()) {
        Some(ext) => format!("{stem} ({copy}).{ext}"),
        None => format!("{stem} ({copy})"),
    }
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

/// The volume holding `dir`, with the bytes available on it to this user; `None` when it cannot be
/// determined.
pub(crate) fn volume_of(dir: &Path) -> Option<Volume> {
    let path = wide(dir);
    let mut root = vec![0u16; VOLUME_PATH_UNITS as usize];
    // SAFETY: `path` is NUL-terminated and `root` holds `VOLUME_PATH_UNITS` units.
    let ok = unsafe { GetVolumePathNameW(path.as_ptr(), root.as_mut_ptr(), VOLUME_PATH_UNITS) };
    if ok == 0 {
        return None;
    }
    root.truncate(
        root.iter()
            .position(|&unit| unit == 0)
            .unwrap_or(root.len()),
    );
    Some(Volume {
        root: PathBuf::from(OsString::from_wide(&root)),
        free: free_space(dir)?,
    })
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
mod tests;
