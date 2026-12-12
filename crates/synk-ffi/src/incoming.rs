//! Incoming transfers from the PC: files and folders through the platform's `Storage`.
//!
//! Clipboard images are collected in memory (capped by the receiver), checked, and written under
//! `<cacheDir>/clipboard/`.
//!
//! The receiver does file I/O, so it runs on its own thread, fed with the `Transfer*` frames the
//! session task reads and with the user's stops; its replies (accepts, results, stops, asks and
//! credit) go out on the session's interactive lane and are never dropped. The PC sends at most a
//! credit window of file data ahead of what was written, so a frame queue of
//! `RECEIVE_QUEUE_FRAMES` never fills and the session task never waits on the disk. Commits
//! (flush, modified time, publish) run on a small pool so the next file can start. Each committed
//! file is remembered for 7 days (`Received`), so an offer repeated after a lost result is
//! answered as received instead of saving a second copy.
//! Each partial has a `ResumeRecord` under `<dataDir>/transfers/incoming/`, named by its file key,
//! so a transfer that stopped resumes from what the partial holds, also after a restart. The
//! folder each folder transfer landed in is found in those records, else in `Groups`
//! (`<dataDir>/transfers/groups.txt`), which also covers a folder paused between two files. Files
//! land in the save root itself (`PlacementPolicy::Flat`), folders in `Folders/<name>/`.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc as std_mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use synk_core::error::{SynkError, SynkResult};
use synk_core::fsutil::write_atomic;
use synk_core::protocol::{AskAction, ControlFrame, TransferKind};
use synk_core::sanitize::{
    detect_image_magic, png_dimensions, DetectedImageFormat, MAX_CLIPBOARD_IMAGE_BYTES,
    MAX_IMAGE_DIMENSION,
};
use synk_core::transfer::{
    free_folder_name, Commit, FileSink, FileSource, Held, IncomingFile, Limits, OnEvent, Placement,
    PlacementPolicy, ResumeRecord, TransferEvent, TransferReceiver, FOLDERS_DIR, FREE_MARGIN,
    RECEIVE_QUEUE_FRAMES,
};
use tokio::sync::mpsc;
use tracing::{debug, warn};

use crate::engine::Shared;
use crate::events::{status_of, Event};
use crate::lock;
use crate::storage::Storage;

/// Threads that finish files (flush, modified time, publish) while the next ones arrive.
const COMMIT_THREADS: usize = 4;
/// A partial not resumed for this long is deleted with its record when a session starts
/// (`MediaStore` drops pending entries after a week anyway).
const RECORD_MAX_AGE: Duration = Duration::from_hours(7 * 24);
/// Folder transfers whose folder name is remembered; the oldest go first beyond this.
const GROUPS_KEPT: usize = 256;
/// How long a committed file is remembered, so an offer of it again is answered as received.
const RECEIVED_MAX_AGE: Duration = Duration::from_hours(7 * 24);

/// Refusal reasons the PC shows.
pub const FILES_OFF: &str = "Receiving files is turned off on the phone";
pub const STORAGE_FULL: &str = "Phone storage is full";
const NOT_READY: &str = "The phone is not ready to save files";

/// The user's stops and requests for the receiver thread.
pub(crate) enum Input {
    Stop {
        transfer_id: u64,
        keep: bool,
    },
    StopGroup {
        group_key: [u8; 16],
        keep: bool,
    },
    Ask {
        key: [u8; 16],
        whole_group: bool,
        action: AskAction,
    },
}

/// What the event callback needs to know about an incoming transfer the sink has seen.
struct Seen {
    file_key: [u8; 16],
    name: String,
    /// A clipboard image: it shows no transfer row.
    image: bool,
    /// Where the file went, once published.
    uri: String,
}

type Registry = Arc<Mutex<HashMap<u64, Seen>>>;

/// Where the receiver thread's work comes from.
#[derive(Clone)]
pub(crate) struct ReceiverInputs {
    /// The PC's frames, in the order they came; room for `RECEIVE_QUEUE_FRAMES`.
    pub frames: mpsc::Sender<ControlFrame>,
    /// The user's stops and asks, in the order they were made; they go ahead of waiting frames,
    /// so a pause takes effect at once even while the disk is slow.
    pub controls: mpsc::UnboundedSender<Input>,
}

impl ReceiverInputs {
    /// Hand the user's `input` to the receiver thread, ahead of the frames waiting for it and in
    /// the order the user made them, without blocking the caller.
    pub(crate) fn control(&self, input: Input) {
        let _ = self.controls.send(input);
    }
}

/// Start the receiver thread for one session. It ends, keeping every partial for a resume, when
/// the frame sender is dropped.
pub(crate) fn spawn_receiver(
    shared: Arc<Shared>,
    replies: mpsc::Sender<ControlFrame>,
) -> io::Result<ReceiverInputs> {
    let (frames, mut inbox) = mpsc::channel::<ControlFrame>(RECEIVE_QUEUE_FRAMES);
    let (controls, mut requests) = mpsc::unbounded_channel::<Input>();
    let runtime = shared.handle.clone();
    let registry = Registry::default();
    let events = on_event(Arc::clone(&shared), Arc::clone(&registry));
    let pool = CommitPool::start(COMMIT_THREADS)?;
    thread::Builder::new()
        .name("synk-receive".to_owned())
        .spawn(move || {
            let limits = Limits {
                max_image_bytes: MAX_CLIPBOARD_IMAGE_BYTES as u64,
            };
            // Waits for room rather than dropping: the PC's transfers depend on every reply.
            let replies = Arc::new(move |reply| {
                let _ = replies.blocking_send(reply);
            });
            let sink = PhoneSink::new(shared, registry, pool);
            let mut receiver = TransferReceiver::new(sink, limits, replies, events)
                .with_placement(PlacementPolicy::Flat);
            loop {
                let next = runtime.block_on(async {
                    tokio::select! {
                        biased;
                        Some(input) = requests.recv() => Some(Err(input)),
                        frame = inbox.recv() => frame.map(Ok),
                    }
                });
                match next {
                    None => break,
                    Some(Ok(frame)) => receiver.handle(&frame),
                    Some(Err(Input::Stop { transfer_id, keep })) => {
                        receiver.stop(transfer_id, keep);
                    }
                    Some(Err(Input::StopGroup { group_key, keep })) => {
                        receiver.stop_group(&group_key, keep);
                    }
                    Some(Err(Input::Ask {
                        key,
                        whole_group,
                        action,
                    })) => receiver.ask(key, whole_group, action),
                }
            }
        })?;
    Ok(ReceiverInputs { frames, controls })
}

/// Turn the receiver's reports into events for Kotlin. Clipboard images show no row.
fn on_event(shared: Arc<Shared>, registry: Registry) -> OnEvent {
    Arc::new(move |event| match event {
        TransferEvent::Unavailable {
            key,
            whole_group,
            reason,
        } => shared.events.push(Event::TransferUnavailable {
            key: hex(&key),
            whole_group,
            reason,
        }),
        TransferEvent::Asked { .. } => {}
        TransferEvent::Incoming {
            transfer_id,
            kind,
            placement,
            size,
            resumable_bytes,
            group,
        } => {
            let file_key = match lock(&registry).get(&transfer_id) {
                Some(seen) if !seen.image => seen.file_key,
                _ => return,
            };
            let (group_key, group_files, group_bytes) =
                group.map_or((String::new(), 0, 0), |g| (hex(&g.key), g.files, g.bytes));
            shared.events.push(Event::IncomingTransfer {
                transfer_id,
                file_key: hex(&file_key),
                directory: kind == TransferKind::Directory,
                name: placement.name.clone(),
                path: rel_path(&placement),
                category: placement.category.key(),
                size,
                resumable_bytes,
                group_folder: if group_key.is_empty() {
                    String::new()
                } else {
                    placement.dirs.get(1).cloned().unwrap_or_default()
                },
                group_key,
                group_files,
                group_bytes,
            });
        }
        TransferEvent::Progress {
            transfer_id,
            done,
            total,
            bytes_per_sec,
        } => {
            let name = match lock(&registry).get(&transfer_id) {
                Some(seen) if !seen.image => seen.name.clone(),
                _ => return,
            };
            shared.events.push(Event::TransferProgress {
                transfer_id,
                incoming: true,
                file_name: name,
                done,
                total,
                bytes_per_sec,
            });
        }
        TransferEvent::State {
            transfer_id,
            state,
            by_peer,
        } => {
            let seen = {
                let mut registry = lock(&registry);
                if state.is_final() {
                    registry.remove(&transfer_id)
                } else {
                    registry.get(&transfer_id).map(|seen| Seen {
                        file_key: seen.file_key,
                        name: seen.name.clone(),
                        image: seen.image,
                        uri: String::new(),
                    })
                }
            };
            let Some(seen) = seen.filter(|seen| !seen.image) else {
                return;
            };
            let (state, reason) = status_of(&state);
            shared.events.push(Event::TransferStatus {
                transfer_id,
                incoming: true,
                file_name: seen.name,
                state,
                reason,
                by_peer,
                uri: seen.uri,
            });
        }
    })
}

/// A partial file being received.
pub(crate) struct FilePartial {
    transfer_id: u64,
    file_key: [u8; 16],
    size: u64,
    file: File,
    location: String,
    rel_path: String,
    record: PathBuf,
    /// The partial's length as far as this side wrote or truncated it.
    len: u64,
    /// Free bytes this file still needs: its size less `len`. Written bytes leave the free space
    /// and the promise at once, so nothing is counted twice.
    reserved: u64,
    storage: Arc<dyn Storage>,
}

pub(crate) enum Partial {
    Image(Vec<u8>),
    File(FilePartial),
}

struct PhoneSink {
    shared: Arc<Shared>,
    registry: Registry,
    pool: CommitPool,
    records: PathBuf,
    /// Bytes promised to the files being received, so two offers cannot both count the same space.
    reserved: Arc<AtomicU64>,
    /// Folder transfers given a new folder that has received nothing yet: their first member
    /// checks that the whole folder fits.
    unstarted: HashSet<[u8; 16]>,
}

impl PhoneSink {
    fn new(shared: Arc<Shared>, registry: Registry, pool: CommitPool) -> Self {
        let records = records_dir(&shared.data_dir);
        if let Some(storage) = shared.storage() {
            sweep_records(&records, &*storage, RECORD_MAX_AGE);
        }
        Self {
            shared,
            registry,
            pool,
            records,
            reserved: Arc::new(AtomicU64::new(0)),
            unstarted: HashSet::new(),
        }
    }

    /// Whether `needed` more bytes fit in `storage` next to what open files were promised, with
    /// `FREE_MARGIN` to spare.
    fn fits(&self, storage: &dyn Storage, needed: u64) -> bool {
        storage.free_bytes().is_none_or(|free| {
            let promised = self.reserved.load(Ordering::Relaxed);
            free.saturating_sub(promised) >= needed.saturating_add(FREE_MARGIN)
        })
    }

    /// A member of a folder that received nothing yet is refused unless the whole folder fits;
    /// once one is accepted, each member checks only itself. A refused folder is not remembered
    /// (after a restart it is new again, and checked again) until a member is accepted.
    fn check_folder(&mut self, offer: &IncomingFile<'_>, storage: &dyn Storage) -> SynkResult<()> {
        let Some(group) = offer.group.filter(|g| self.unstarted.contains(&g.key)) else {
            return Ok(());
        };
        let mut groups = lock(&self.shared.groups);
        if !self.fits(storage, group.bytes) {
            groups.remove(&group.key);
            return Err(SynkError::Refused(STORAGE_FULL.into()));
        }
        // `Folders/<name>/...`: the folder this transfer was given.
        if let Some(folder) = offer.placement.dirs.get(1) {
            groups.insert(group.key, folder);
        }
        drop(groups);
        self.unstarted.remove(&group.key);
        Ok(())
    }

    fn see(&self, file: &IncomingFile<'_>) {
        lock(&self.registry).insert(
            file.transfer_id,
            Seen {
                file_key: file.file_key,
                name: file.placement.name.clone(),
                image: file.kind == TransferKind::ClipboardImage,
                uri: String::new(),
            },
        );
    }

    /// Where files go, unless receiving them is off or Kotlin has not provided it.
    fn storage(&self) -> SynkResult<Arc<dyn Storage>> {
        if !self.shared.files_enabled.load(Ordering::Relaxed) {
            return Err(SynkError::Refused(FILES_OFF.into()));
        }
        self.shared
            .storage()
            .ok_or_else(|| SynkError::Refused(NOT_READY.into()))
    }

    fn begin_image(&self, offer: &IncomingFile<'_>) -> SynkResult<(Partial, Option<Held>)> {
        if !self.shared.receive_enabled.load(Ordering::Relaxed) {
            return Err(SynkError::Sanitize("receive disabled".into()));
        }
        let mut bytes = Vec::new();
        // The receiver already checked the size against the image cap.
        let total =
            usize::try_from(offer.size).map_err(|_| SynkError::Sanitize("out of memory".into()))?;
        bytes
            .try_reserve_exact(total)
            .map_err(|_| SynkError::Sanitize("out of memory".into()))?;
        Ok((Partial::Image(bytes), None))
    }

    fn begin_file(&mut self, offer: &IncomingFile<'_>) -> SynkResult<(Partial, Option<Held>)> {
        // Live before its kept partial is reopened, so discarding its row waits for this or leaves it.
        lock(&self.shared.live).insert(offer.file_key, offer.group.map(|group| group.key));
        let begun = self.open_file(offer);
        if begun.is_err() {
            lock(&self.shared.live).remove(&offer.file_key);
        }
        begun
    }

    fn open_file(&mut self, offer: &IncomingFile<'_>) -> SynkResult<(Partial, Option<Held>)> {
        let storage = self.storage()?;
        self.check_folder(offer, &*storage)?;
        let rel_path = rel_path(offer.placement);
        let record = self.records.join(hex(&offer.file_key));
        let kept = reopen(&record, offer, &*storage);
        let held_len = kept
            .as_ref()
            .map_or(0, |(file, _)| file.metadata().map_or(0, |meta| meta.len()));
        let needed = offer.size.saturating_sub(held_len);
        if !self.fits(&*storage, needed) {
            return Err(SynkError::Refused(STORAGE_FULL.into()));
        }
        let (file, location, held) = if let Some((file, location)) = kept {
            let reader: Held = Box::new(FileSource::new(file.try_clone()?)?);
            (file, location, Some(reader))
        } else {
            let location = storage.create_partial(&rel_path)?;
            let file = match storage.open_partial(&location) {
                Ok(file) => file,
                Err(err) => {
                    storage.delete_partial(&location);
                    return Err(err.into());
                }
            };
            // Written without a flush to disk: `begin` runs between the chunks of the file that
            // is streaming, and an fsync per file would stall it. A power cut may lose the record;
            // the file then starts over.
            let stored = std::fs::create_dir_all(&self.records).and_then(|()| {
                std::fs::write(&record, ResumeRecord::new(offer, &*location).encode())
            });
            if let Err(err) = stored {
                warn!(error = %err, "could not store a resume record; this file cannot resume");
            }
            (file, location, None)
        };
        self.reserved.fetch_add(needed, Ordering::Relaxed);
        let partial = Partial::File(FilePartial {
            transfer_id: offer.transfer_id,
            file_key: offer.file_key,
            size: offer.size,
            file,
            location,
            rel_path,
            record,
            len: held_len,
            reserved: needed,
            storage,
        });
        Ok((partial, held))
    }

    fn stored(&self) -> Vec<(PathBuf, ResumeRecord)> {
        stored(&self.records)
    }

    fn store_image(&self, png: &[u8]) -> SynkResult<PathBuf> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let name = format!("{millis}-{}.png", COUNTER.fetch_add(1, Ordering::Relaxed));
        let path = self.shared.cache_dir.join("clipboard").join(name);
        write_atomic(&path, png)?;
        Ok(path)
    }
}

/// Delete what is kept for a resume of the file `key`, or of every member of the folder `key`
/// (whose name is then forgotten too): the records and their partials. Needs no link. A file
/// open now (`Shared::live`, the PC sending it again) keeps its own, and a folder with one keeps
/// its name.
pub(crate) fn discard_kept(shared: &Shared, key: &[u8; 16], whole_group: bool) {
    // Held throughout: a file is marked live before its kept partial is reopened, so it is either
    // discarded before that or left alone.
    let live = lock(&shared.live);
    if whole_group && !live.values().any(|group| group.as_ref() == Some(key)) {
        lock(&shared.groups).remove(key);
    }
    let Some(storage) = shared.storage() else {
        return;
    };
    for (path, record) in stored(&records_dir(&shared.data_dir)) {
        let hit = if whole_group {
            record.group.as_ref().is_some_and(|group| group.key == *key)
        } else {
            record.file_key == *key
        };
        if hit && !live.contains_key(&record.file_key) {
            storage.delete_partial(&record.partial);
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Where resume records are kept under the engine's data directory.
pub(crate) fn records_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("transfers").join("incoming")
}

/// Every stored record in `dir`, with the path it is stored at.
pub(crate) fn stored(dir: &Path) -> Vec<(PathBuf, ResumeRecord)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let record = ResumeRecord::parse(&std::fs::read(entry.path()).ok()?)?;
            Some((entry.path(), record))
        })
        .collect()
}

/// The kept partial for `offer`, reopened, when its record says it is this very file. A record
/// for another version of the file is dropped with its partial; one whose partial is gone, too.
fn reopen(
    record: &Path,
    offer: &IncomingFile<'_>,
    storage: &dyn Storage,
) -> Option<(File, String)> {
    let stored = ResumeRecord::parse(&std::fs::read(record).ok()?);
    if let Some(stored) = stored {
        if stored.is_for(offer) {
            match storage.open_partial(&stored.partial) {
                Ok(file) => return Some((file, stored.partial)),
                Err(err) => debug!(error = %err, "the kept partial is gone; starting over"),
            }
        } else {
            storage.delete_partial(&stored.partial);
        }
    }
    let _ = std::fs::remove_file(record);
    None
}

/// Delete the records (and partials) nobody resumed within `max_age`.
fn sweep_records(dir: &Path, storage: &dyn Storage, max_age: Duration) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|at| at.elapsed().ok())
            .is_some_and(|age| age > max_age);
        if !old {
            continue;
        }
        if let Some(record) = std::fs::read(entry.path())
            .ok()
            .and_then(|bytes| ResumeRecord::parse(&bytes))
        {
            storage.delete_partial(&record.partial);
        }
        let _ = std::fs::remove_file(entry.path());
    }
}

impl FileSink for PhoneSink {
    type Partial = Partial;

    fn begin(&mut self, offer: &IncomingFile<'_>) -> SynkResult<(Partial, Option<Held>)> {
        self.see(offer);
        match offer.kind {
            TransferKind::ClipboardImage => self.begin_image(offer),
            TransferKind::File | TransferKind::Directory => self.begin_file(offer),
        }
    }

    fn make_dir(&mut self, dir: &IncomingFile<'_>) -> SynkResult<()> {
        self.see(dir);
        let storage = self.storage()?;
        self.check_folder(dir, &*storage)?;
        storage.make_dir(&rel_path(dir.placement), dir.mtime_ms)?;
        Ok(())
    }

    /// The folder this folder transfer already landed in (its members' records first, then the
    /// remembered groups, a finished one included), else a free one, which is remembered. A name
    /// is taken by a folder that exists or by an unfinished folder transfer.
    fn group_folder(&mut self, group_key: &[u8; 16], folder: &str) -> SynkResult<String> {
        let storage = self.storage()?;
        let kept: Vec<([u8; 16], String)> = self
            .stored()
            .into_iter()
            .filter_map(|(_, record)| record.group)
            .map(|group| (group.key, group.folder))
            .collect();
        let mut groups = lock(&self.shared.groups);
        let known = kept
            .iter()
            .find(|(key, _)| key == group_key)
            .map(|(_, folder)| folder.clone())
            .or_else(|| groups.folder(group_key).map(str::to_owned));
        let chosen = if let Some(folder) = known {
            folder
        } else {
            self.unstarted.insert(*group_key);
            free_folder_name(folder, |name| {
                kept.iter().any(|(_, used)| used == name)
                    || groups.open_folders().any(|used| used == name)
                    || storage.exists(&format!("{FOLDERS_DIR}/{name}"))
            })
        };
        groups.insert(*group_key, &chosen);
        drop(groups);
        Ok(chosen)
    }

    fn truncate(&mut self, partial: &mut Partial, len: u64) -> SynkResult<()> {
        if let Partial::File(partial) = partial {
            partial.file.set_len(len).map_err(SynkError::Io)?;
            // The cut bytes are free again, and needed again.
            let freed = partial.len.saturating_sub(len);
            partial.len = partial.len.min(len);
            partial.reserved += freed;
            self.reserved.fetch_add(freed, Ordering::Relaxed);
        }
        Ok(())
    }

    fn write_at(&mut self, partial: &mut Partial, offset: u64, data: &[u8]) -> SynkResult<()> {
        match partial {
            Partial::Image(bytes) => bytes.extend_from_slice(data),
            Partial::File(partial) => {
                partial.storage.write_at(&partial.file, offset, data)?;
                let end = offset.saturating_add(data.len() as u64);
                let grown = end.saturating_sub(partial.len).min(partial.reserved);
                partial.len = partial.len.max(end);
                partial.reserved -= grown;
                self.reserved.fetch_sub(grown, Ordering::Relaxed);
            }
        }
        Ok(())
    }

    /// A file this phone committed within `RECEIVED_MAX_AGE`, same key and size: its row is shown
    /// done, where it was saved.
    fn already_received(&mut self, file: &IncomingFile<'_>) -> bool {
        let Some(uri) = lock(&self.shared.received).get(&file.file_key, file.size) else {
            return false;
        };
        self.see(file);
        if let Some(seen) = lock(&self.registry).get_mut(&file.transfer_id) {
            seen.uri = uri;
        }
        true
    }

    fn commit(&mut self, partial: Partial, mtime_ms: u64, done: Commit) {
        match partial {
            Partial::Image(png) => {
                let stored = check_png(&png).and_then(|()| self.store_image(&png));
                done.finish(stored.map(|path| {
                    self.shared.events.push(Event::IncomingClipboardImage {
                        path: path.to_string_lossy().into_owned(),
                    });
                }));
            }
            Partial::File(partial) => {
                let registry = Arc::clone(&self.registry);
                let reserved = Arc::clone(&self.reserved);
                let shared = Arc::clone(&self.shared);
                self.pool.run(Box::new(move || {
                    reserved.fetch_sub(partial.reserved, Ordering::Relaxed);
                    let (id, key, size) = (partial.transfer_id, partial.file_key, partial.size);
                    let result = finish_file(partial, mtime_ms);
                    lock(&shared.live).remove(&key);
                    if let Ok(uri) = &result {
                        lock(&shared.received).insert(key, size, uri);
                        if let Some(seen) = lock(&registry).get_mut(&id) {
                            seen.uri.clone_from(uri);
                        }
                    }
                    done.finish(result.map(|_| ()));
                }));
            }
        }
    }

    /// Delete what is kept of the file `key`, or of every member of the folder `key`.
    fn discard(&mut self, key: &[u8; 16], whole_group: bool) {
        discard_kept(&self.shared, key, whole_group);
    }

    fn abort(&mut self, partial: Partial, keep: bool) {
        if let Partial::File(partial) = partial {
            self.reserved.fetch_sub(partial.reserved, Ordering::Relaxed);
            let FilePartial {
                file_key,
                file,
                location,
                record,
                storage,
                ..
            } = partial;
            drop(file);
            lock(&self.shared.live).remove(&file_key);
            if !keep {
                storage.delete_partial(&location);
                let _ = std::fs::remove_file(record);
            }
        }
    }
}

/// Make the file durable, set its modified time, publish it and forget its record; on failure
/// delete it. Returns where it was published.
fn finish_file(partial: FilePartial, mtime_ms: u64) -> SynkResult<String> {
    let FilePartial {
        file,
        location,
        rel_path,
        record,
        storage,
        ..
    } = partial;
    let flushed = file.sync_all();
    if mtime_ms > 0 {
        let at = UNIX_EPOCH + Duration::from_millis(mtime_ms);
        if let Err(err) = file.set_modified(at) {
            debug!(error = %err, "could not set the modified time through the descriptor");
        }
    }
    drop(file);
    let published = flushed.and_then(|()| storage.publish(&location, &rel_path, mtime_ms));
    let _ = std::fs::remove_file(&record);
    match published {
        Ok(uri) => Ok(uri),
        Err(err) => {
            storage.delete_partial(&location);
            Err(err.into())
        }
    }
}

/// The path relative to the save root, `/`-separated on every platform.
pub(crate) fn rel_path(placement: &Placement) -> String {
    placement
        .dirs
        .iter()
        .chain(Some(&placement.name))
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join("/")
}

/// Lower-case hex, as Kotlin carries keys.
pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

/// The folders chosen for folder transfers, by group key, kept in a small file
/// (`key folder finished-unix-ms`, 0 while open) so a resume after a restart lands in the same
/// folder even when no member has a resume record (the folder paused between two files, or all its
/// files are small). A finished folder stays for `RECEIVED_MAX_AGE`, like the received marks, so
/// its directories arriving late (offered after its files, maybe on a new link) still land in it;
/// it no longer reserves its name. At most `GROUPS_KEPT` open and `GROUPS_KEPT` finished are kept,
/// the oldest going first.
pub(crate) struct Groups {
    path: PathBuf,
    entries: Vec<Group>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Group {
    key: [u8; 16],
    folder: String,
    /// When its row finished, in Unix milliseconds; 0 while the folder transfer is open.
    finished_ms: u64,
}

impl Groups {
    pub(crate) fn load(path: PathBuf) -> Self {
        Self::load_at(path, SystemTime::now())
    }

    fn load_at(path: PathBuf, now: SystemTime) -> Self {
        let oldest = now
            .checked_sub(RECEIVED_MAX_AGE)
            .map_or(0, millis_since_epoch);
        let entries = std::fs::read_to_string(&path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| {
                let mut fields = line.split('\t');
                let key = parse_hex(fields.next()?)?;
                let folder = fields.next()?.to_owned();
                let finished_ms = fields.next().and_then(|at| at.parse().ok()).unwrap_or(0);
                Some(Group {
                    key,
                    folder,
                    finished_ms,
                })
            })
            .filter(|group| group.finished_ms == 0 || group.finished_ms >= oldest)
            .collect();
        Self { path, entries }
    }

    /// The folder of the folder transfer `key`, open or finished.
    fn folder(&self, key: &[u8; 16]) -> Option<&str> {
        self.entries
            .iter()
            .find(|group| group.key == *key)
            .map(|group| group.folder.as_str())
    }

    /// The folders of open folder transfers: their names are taken.
    fn open_folders(&self) -> impl Iterator<Item = &str> {
        self.entries
            .iter()
            .filter(|group| group.finished_ms == 0)
            .map(|group| group.folder.as_str())
    }

    fn insert(&mut self, key: [u8; 16], folder: &str) {
        if self
            .entries
            .iter()
            .any(|group| group.key == key && group.folder == folder)
        {
            return;
        }
        self.entries.retain(|group| group.key != key);
        self.entries.push(Group {
            key,
            folder: folder.to_owned(),
            finished_ms: 0,
        });
        self.trim();
        self.save();
    }

    /// The folder transfer `key` is done or cancelled: keep its folder for late directories, but
    /// free its name.
    pub(crate) fn finish(&mut self, key: &[u8; 16]) {
        let now = millis_since_epoch(SystemTime::now()).max(1);
        let Some(group) = self
            .entries
            .iter_mut()
            .find(|group| group.key == *key && group.finished_ms == 0)
        else {
            return;
        };
        group.finished_ms = now;
        self.trim();
        self.save();
    }

    pub(crate) fn remove(&mut self, key: &[u8; 16]) {
        let before = self.entries.len();
        self.entries.retain(|group| group.key != *key);
        if self.entries.len() != before {
            self.save();
        }
    }

    fn trim(&mut self) {
        for finished in [false, true] {
            let mut excess = self
                .entries
                .iter()
                .filter(|group| (group.finished_ms != 0) == finished)
                .count()
                .saturating_sub(GROUPS_KEPT);
            self.entries.retain(|group| {
                let drop = excess > 0 && (group.finished_ms != 0) == finished;
                excess -= usize::from(drop);
                !drop
            });
        }
    }

    fn save(&self) {
        let text = self.entries.iter().fold(String::new(), |mut text, group| {
            use std::fmt::Write;
            let _ = writeln!(
                text,
                "{}\t{}\t{}",
                hex(&group.key),
                group.folder,
                group.finished_ms
            );
            text
        });
        let saved = self
            .path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| write_atomic(&self.path, text.as_bytes()));
        if let Err(err) = saved {
            warn!(error = %err, "could not remember a folder transfer's folder");
        }
    }
}

/// The files committed in the last `RECEIVED_MAX_AGE`, by key and size, with where each went: an
/// append-only log (`<dataDir>/transfers/received.txt`, one `key size unix-ms uri` line per
/// commit), rewritten without expired lines when it is loaded.
pub(crate) struct Received {
    path: PathBuf,
    entries: HashMap<[u8; 16], (u64, String)>,
}

impl Received {
    pub(crate) fn load(path: PathBuf) -> Self {
        Self::load_at(path, SystemTime::now())
    }

    fn load_at(path: PathBuf, now: SystemTime) -> Self {
        let oldest = now
            .checked_sub(RECEIVED_MAX_AGE)
            .map_or(0, millis_since_epoch);
        let mut lines = Vec::new();
        let mut entries = HashMap::new();
        let saved = std::fs::read_to_string(&path).unwrap_or_default();
        for line in saved.lines() {
            let mut fields = line.splitn(4, '\t');
            let parsed = (|| {
                let key = parse_hex(fields.next()?)?;
                let size = fields.next()?.parse::<u64>().ok()?;
                let at = fields.next()?.parse::<u64>().ok()?;
                (at >= oldest).then(|| (key, size, fields.next().unwrap_or_default().to_owned()))
            })();
            if let Some((key, size, uri)) = parsed {
                entries.insert(key, (size, uri));
                lines.push(line);
            }
        }
        let text = lines
            .iter()
            .fold(String::new(), |text, line| text + line + "\n");
        if let Err(err) = write_atomic(&path, text.as_bytes()) {
            debug!(error = %err, "could not rewrite the received-files log");
        }
        Self { path, entries }
    }

    /// Where the file `key` of `size` bytes was saved, if it was committed recently.
    fn get(&self, key: &[u8; 16], size: u64) -> Option<String> {
        self.entries
            .get(key)
            .filter(|(known, _)| *known == size)
            .map(|(_, uri)| uri.clone())
    }

    fn insert(&mut self, key: [u8; 16], size: u64, uri: &str) {
        use std::io::Write;
        self.entries.insert(key, (size, uri.to_owned()));
        let line = format!(
            "{}\t{size}\t{}\t{uri}\n",
            hex(&key),
            millis_since_epoch(SystemTime::now())
        );
        let appended = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .and_then(|mut log| log.write_all(line.as_bytes()));
        if let Err(err) = appended {
            warn!(error = %err, "could not remember a received file");
        }
    }
}

fn millis_since_epoch(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// A 16-byte key from its 32 hex digits.
pub(crate) fn parse_hex(hex: &str) -> Option<[u8; 16]> {
    if hex.len() != 32 || !hex.is_ascii() {
        return None;
    }
    let mut key = [0u8; 16];
    for (i, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(key)
}

type Job = Box<dyn FnOnce() + Send>;

/// A few threads that run commits. They finish what is queued and exit when the pool is dropped.
struct CommitPool {
    jobs: std_mpsc::Sender<Job>,
}

impl CommitPool {
    fn start(threads: usize) -> io::Result<Self> {
        let (jobs, queue) = std_mpsc::channel::<Job>();
        let queue = Arc::new(Mutex::new(queue));
        for _ in 0..threads {
            let queue = Arc::clone(&queue);
            thread::Builder::new()
                .name("synk-commit".to_owned())
                .spawn(move || loop {
                    let next = lock(&queue).recv();
                    match next {
                        Ok(job) => job(),
                        Err(_) => return,
                    }
                })?;
        }
        Ok(Self { jobs })
    }

    fn run(&self, job: Job) {
        if let Err(std_mpsc::SendError(job)) = self.jobs.send(job) {
            job();
        }
    }
}

/// Only a PNG whose header reports a sane size is handed to the clipboard.
fn check_png(bytes: &[u8]) -> SynkResult<()> {
    if detect_image_magic(bytes) != Some(DetectedImageFormat::Png) {
        return Err(SynkError::Sanitize("not a PNG image".into()));
    }
    match png_dimensions(bytes) {
        Some((w, h))
            if (1..=MAX_IMAGE_DIMENSION).contains(&w) && (1..=MAX_IMAGE_DIMENSION).contains(&h) =>
        {
            Ok(())
        }
        _ => Err(SynkError::Sanitize("image dimensions out of range".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png_header(width: u32, height: u32) -> Vec<u8> {
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&width.to_be_bytes());
        png.extend_from_slice(&height.to_be_bytes());
        png.extend_from_slice(&[8, 6, 0, 0, 0]);
        png.extend_from_slice(&[0; 4]);
        png
    }

    #[test]
    fn accepts_a_png_within_the_dimension_cap() {
        assert!(check_png(&png_header(1, 1)).is_ok());
        assert!(check_png(&png_header(10_000, 10_000)).is_ok());
    }

    #[test]
    fn refuses_oversized_empty_and_non_png_images() {
        assert!(check_png(&png_header(20_000, 20_000)).is_err());
        assert!(check_png(&png_header(10_001, 1)).is_err());
        assert!(check_png(&png_header(0, 5)).is_err());
        assert!(check_png(b"\xFF\xD8\xFF\xE0 jpeg").is_err());
        assert!(check_png(b"").is_err());
    }

    #[test]
    fn relative_paths_use_slashes_and_hex_is_lowercase() {
        let placement = Placement::in_folder("Trip (2)", "a/b/c.jpg");
        assert_eq!(rel_path(&placement), "Folders/Trip (2)/a/b/c.jpg");
        assert_eq!(
            rel_path(&Placement::single("x.mp4", PlacementPolicy::Flat)),
            "x.mp4"
        );
        assert_eq!(rel_path(&Placement::in_folder("Trip", "")), "Folders/Trip");
        assert_eq!(hex(&[0, 0xAB, 0x10]), "00ab10");
        assert_eq!(parse_hex(&hex(&[7; 16])), Some([7; 16]));
        assert!(parse_hex("00").is_none());
        assert!(parse_hex(&"g".repeat(32)).is_none());
        assert!(parse_hex(&"é".repeat(16)).is_none());
    }

    #[test]
    fn received_files_are_remembered_for_seven_days_by_key_and_size() {
        let path = std::env::temp_dir().join(format!("synk-received-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut received = Received::load(path.clone());
        received.insert([1; 16], 10, "content://media/1");
        received.insert([2; 16], 20, "content://media/2");
        let reloaded = Received::load(path.clone());
        assert_eq!(
            reloaded.get(&[1; 16], 10).as_deref(),
            Some("content://media/1")
        );
        assert_eq!(
            reloaded.get(&[1; 16], 11),
            None,
            "another size is another file"
        );
        assert_eq!(reloaded.get(&[3; 16], 10), None);
        let later = SystemTime::now() + RECEIVED_MAX_AGE + Duration::from_secs(60);
        assert_eq!(
            Received::load_at(path.clone(), later).get(&[2; 16], 20),
            None
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap_or_default(),
            "",
            "expired lines are dropped from the log"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_folder_name_is_remembered_while_open_and_for_seven_days_once_finished() {
        let path = std::env::temp_dir().join(format!("synk-groups-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut groups = Groups::load(path.clone());
        groups.insert([1; 16], "Trip");
        groups.insert([2; 16], "Trip (2)");
        groups.finish(&[1; 16]);
        let reloaded = Groups::load(path.clone());
        assert_eq!(
            reloaded.folder(&[1; 16]),
            Some("Trip"),
            "a finished folder is kept"
        );
        assert_eq!(
            reloaded.open_folders().collect::<Vec<_>>(),
            ["Trip (2)"],
            "but frees its name"
        );
        let later = SystemTime::now() + RECEIVED_MAX_AGE + Duration::from_secs(60);
        let expired = Groups::load_at(path.clone(), later);
        assert_eq!(expired.folder(&[1; 16]), None);
        assert_eq!(
            expired.folder(&[2; 16]),
            Some("Trip (2)"),
            "an open one stays"
        );

        let mut many = Groups::load(path.clone());
        for i in 0..GROUPS_KEPT {
            let mut key = [3; 16];
            key[..8].copy_from_slice(&(i as u64).to_be_bytes());
            many.insert(key, "x");
        }
        let last = Groups::load(path.clone());
        assert_eq!(last.open_folders().count(), GROUPS_KEPT);
        assert_eq!(last.folder(&[2; 16]), None, "the oldest open one went");
        assert_eq!(
            last.folder(&[1; 16]),
            Some("Trip"),
            "finished ones are counted apart"
        );
        let _ = std::fs::remove_file(&path);
    }
}
