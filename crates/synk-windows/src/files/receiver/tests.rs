use std::fs::FileTimes;
use std::sync::atomic::AtomicU64;

use synk_core::protocol::{TransferGroup, TransferKind};

use super::*;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("synk-files-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn names(&self, sub: &str) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(self.0.join(sub)).map_or_default(|d| {
            d.map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        });
        names.sort();
        names
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sink(dir: &TempDir, enabled: bool) -> DiskSink {
    DiskSink::new(
        Arc::new(RwLock::new(dir.0.clone())),
        Arc::new(AtomicBool::new(enabled)),
        1,
        Arc::new(|_, _| {}),
    )
}

fn offer(key: u8, placement: &Placement, size: u64) -> IncomingFile<'_> {
    IncomingFile {
        transfer_id: u64::from(key),
        kind: TransferKind::File,
        to_clipboard: false,
        file_key: [key; 16],
        placement,
        size,
        mtime_ms: 0,
        group: None,
    }
}

#[test]
fn a_paused_partial_is_offered_back_for_the_same_file_only() {
    let dir = TempDir::new("resume");
    let mut files = sink(&dir, true);
    let placement = Placement::single("movie.mp4", PlacementPolicy::ByCategory);

    let size = 5 * PIECE_BYTES;
    let (mut partial, held) = files.begin(&offer(1, &placement, size)).unwrap();
    assert!(held.is_none(), "nothing kept yet");
    files.write_at(&mut partial, 0, b"0123456789").unwrap();
    files.abort(partial, true);

    let (_partial, held) = files.begin(&offer(1, &placement, size)).unwrap();
    assert_eq!(held.expect("the kept partial").size(), 10);

    // Another file, or the same key with another size, starts empty.
    assert!(files
        .begin(&offer(2, &placement, size))
        .unwrap()
        .1
        .is_none());
    let (partial, held) = files.begin(&offer(1, &placement, size - 1)).unwrap();
    assert!(held.is_none());
    files.abort(partial, false);

    // A file of one piece never resumes, so nothing of it is kept.
    let (partial, held) = files.begin(&offer(4, &placement, PIECE_BYTES)).unwrap();
    assert!(held.is_none());
    files.abort(partial, true);
    let stem = dir.0.join(PARTIAL_DIR).join(hex(&[4; 16]));
    assert!(!stem.with_extension("rec").exists());
    assert!(!stem.with_extension("part").exists());
    assert_eq!(
        dir.names(PARTIAL_DIR)
            .iter()
            .filter(|n| n.starts_with("01"))
            .count(),
        0
    );
}

#[test]
fn a_cancelled_partial_leaves_nothing_behind_and_the_area_is_hidden() {
    use std::os::windows::fs::MetadataExt;

    let dir = TempDir::new("cancel");
    let mut files = sink(&dir, true);
    let placement = Placement::single("a.bin", PlacementPolicy::ByCategory);
    let (mut partial, _) = files.begin(&offer(3, &placement, 2 * PIECE_BYTES)).unwrap();
    files.write_at(&mut partial, 0, b"data").unwrap();
    assert_eq!(dir.names(PARTIAL_DIR).len(), 2, "data and record");
    files.abort(partial, false);
    assert_eq!(dir.names(PARTIAL_DIR), Vec::<String>::new());
    let attributes = fs::metadata(dir.0.join(PARTIAL_DIR))
        .unwrap()
        .file_attributes();
    assert_ne!(attributes & FILE_ATTRIBUTE_HIDDEN, 0);
}

#[test]
fn offers_are_refused_while_receiving_is_off_or_space_is_short() {
    let dir = TempDir::new("refuse");
    let placement = Placement::single("a.txt", PlacementPolicy::ByCategory);
    let Err(err) = sink(&dir, false).begin(&offer(1, &placement, 1)) else {
        panic!("expected a refusal");
    };
    assert!(err.to_string().contains("turned off"), "{err}");
    let Err(SynkError::Refused(reason)) =
        sink(&dir, true).begin(&offer(1, &placement, u64::MAX / 2))
    else {
        panic!("expected a refusal");
    };
    assert_eq!(reason, NO_SPACE);
}

/// Decision 25: an offer is taken while it leaves `FREE_MARGIN` free after what the files being
/// received still need. Written bytes leave the promise as they leave the volume, a partial cut
/// back needs its bytes again, and an ended file gives back what it still held.
#[test]
fn space_promised_to_the_files_being_received_is_counted_once() {
    const MIB: u64 = 1 << 20;
    let dir = TempDir::new("promise");
    let volume = Arc::new(AtomicU64::new(10 * MIB + FREE_MARGIN));
    let free = Arc::clone(&volume);
    let mut files = sink(&dir, true).with_free_space(Arc::new(move |_| {
        Some(Volume {
            root: PathBuf::from("V:\\"),
            free: free.load(Ordering::SeqCst),
        })
    }));
    let placement = Placement::single("a.bin", PlacementPolicy::ByCategory);
    let refused = |files: &mut DiskSink, key, size| matches!(files.begin(&offer(key, &placement, size)), Err(SynkError::Refused(r)) if r == NO_SPACE);

    let (mut a, _) = files.begin(&offer(1, &placement, 6 * MIB)).unwrap();
    assert!(refused(&mut files, 2, 4 * MIB + 1), "4 MiB are left");
    files.write_at(&mut a, 0, &vec![0; 2 << 20]).unwrap();
    volume.fetch_sub(2 * MIB, Ordering::SeqCst);
    assert!(refused(&mut files, 2, 4 * MIB + 1), "still 4 MiB");
    let (b, _) = files.begin(&offer(3, &placement, 4 * MIB)).unwrap();
    files.truncate(&mut a, 0).unwrap();
    volume.fetch_add(2 * MIB, Ordering::SeqCst);
    assert!(refused(&mut files, 4, 1), "the cut 2 MiB are needed again");
    files.abort(a, false);
    files.abort(b, false);
    let (c, _) = files.begin(&offer(5, &placement, 10 * MIB)).unwrap();
    files.abort(c, false);
}

/// Review r6, finding 2: promises are counted per volume, so a file still arriving on one drive
/// holds no space on another one the save root moved to.
#[test]
fn space_is_promised_per_volume() {
    const GIB: u64 = 1 << 30;
    let (a, b) = (TempDir::new("volume-a"), TempDir::new("volume-b"));
    let root = Arc::new(RwLock::new(a.0.clone()));
    let on_b = b.0.clone();
    let mut files = DiskSink::new(
        Arc::clone(&root),
        Arc::new(AtomicBool::new(true)),
        1,
        Arc::new(|_, _| {}),
    )
    .with_free_space(Arc::new(move |dir: &Path| {
        let (drive, free) = if dir.starts_with(&on_b) {
            ("B:\\", 60 * GIB)
        } else {
            ("A:\\", 50 * GIB)
        };
        Some(Volume {
            root: PathBuf::from(drive),
            free: free + FREE_MARGIN,
        })
    }));
    let placement = Placement::single("big.mkv", PlacementPolicy::ByCategory);

    let (on_a, _) = files.begin(&offer(1, &placement, 50 * GIB)).unwrap();
    assert!(
        files.begin(&offer(2, &placement, 1)).is_err(),
        "A is promised"
    );
    *root.write().unwrap() = b.0.clone();
    let (on_b, _) = files.begin(&offer(3, &placement, 60 * GIB)).unwrap();
    files.abort(on_a, false);
    files.abort(on_b, false);
}

#[test]
fn a_new_folder_transfer_gets_a_free_name_and_keeps_it() {
    let dir = TempDir::new("groups");
    fs::create_dir_all(dir.0.join("Folders/Album")).unwrap();
    let mut files = sink(&dir, true);
    assert_eq!(files.group_folder(&[1; 16], "Album").unwrap(), "Album (2)");
    assert_eq!(files.group_folder(&[2; 16], "Album").unwrap(), "Album (3)");
    // A later receiver (a new session, or a restart) gives the same key the same folder.
    let mut later = sink(&dir, true);
    assert_eq!(later.group_folder(&[1; 16], "Album").unwrap(), "Album (2)");
    assert_eq!(later.group_folder(&[3; 16], "Album").unwrap(), "Album (4)");
}

#[test]
fn a_received_directory_keeps_its_time_after_something_is_made_in_it() {
    let dir = TempDir::new("dirs");
    let mut files = sink(&dir, true);
    let group = TransferGroup {
        key: [9; 16],
        folder: "Trip".into(),
        files: 0,
        bytes: 0,
    };
    let when = 1_600_000_000_000;
    let make = |files: &mut DiskSink, rel: &str| {
        let placement = Placement::in_folder("Trip", rel);
        files
            .make_dir(&IncomingFile {
                transfer_id: 1,
                kind: TransferKind::Directory,
                to_clipboard: false,
                file_key: [0; 16],
                placement: &placement,
                size: 0,
                mtime_ms: when,
                group: Some(&group),
            })
            .unwrap();
    };
    make(&mut files, "a");
    make(&mut files, "a/b");
    let modified = |path: &Path| {
        fs::metadata(path)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis()
    };
    assert_eq!(modified(&dir.0.join("Folders/Trip/a")), u128::from(when));
    assert_eq!(modified(&dir.0.join("Folders/Trip/a/b")), u128::from(when));
}

#[test]
fn stale_partials_and_legacy_temp_files_are_swept_and_nothing_else() {
    let dir = TempDir::new("sweep");
    let area = dir.0.join(PARTIAL_DIR);
    fs::create_dir_all(&area).unwrap();
    for name in ["old.part", "old.rec", "fresh.part", "fresh.rec"] {
        fs::write(area.join(name), b"x").unwrap();
    }
    let eight_days_ago = SystemTime::now() - Duration::from_hours(8 * 24);
    for name in ["old.part", "old.rec"] {
        File::options()
            .write(true)
            .open(area.join(name))
            .unwrap()
            .set_times(FileTimes::new().set_modified(eight_days_ago))
            .unwrap();
    }
    for name in [".synk-0011223344556677.part", "keep.part", "notes.txt"] {
        fs::write(dir.0.join(name), b"x").unwrap();
    }

    assert_eq!(sweep_partials(&dir.0, PARTIAL_MAX_AGE), 3);
    assert_eq!(dir.names(PARTIAL_DIR), ["fresh.part", "fresh.rec"]);
    assert_eq!(dir.names(""), [PARTIAL_DIR, "keep.part", "notes.txt"]);
    assert_eq!(sweep_partials(&dir.0.join("missing"), PARTIAL_MAX_AGE), 0);
}

#[test]
fn a_whole_buffer_is_saved_into_its_category_without_replacing_anything() {
    let dir = TempDir::new("whole");
    let on = AtomicBool::new(true);
    let first = save_whole(&dir.0, &on, "clipboard-image.heic", b"payload").unwrap();
    assert_eq!(first, dir.0.join("Pictures").join("clipboard-image.heic"));
    let again = save_whole(&dir.0, &on, "clipboard-image.heic", b"more").unwrap();
    assert_eq!(again.file_name().unwrap(), "clipboard-image (2).heic");
    let zone = fs::read_to_string(format!("{}:Zone.Identifier", first.display())).unwrap();
    assert!(zone.contains("ZoneId=3"));
    assert!(save_whole(&dir.0, &AtomicBool::new(false), "x.bin", b"1").is_err());
    assert_eq!(dir.names(PARTIAL_DIR), Vec::<String>::new());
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
fn numbered_names_keep_the_extension_and_keys_round_trip() {
    assert_eq!(numbered("a.txt", 1), "a.txt");
    assert_eq!(numbered("a.txt", 2), "a (2).txt");
    assert_eq!(numbered("a.txt", 3), "a (3).txt");
    assert_eq!(numbered("a.tar.gz", 2), "a.tar (2).gz");
    assert_eq!(numbered("noext", 2), "noext (2)");
    let key = [0xab; 16];
    assert_eq!(unhex(&hex(&key)), Some(key));
    assert_eq!(unhex("zz"), None);
}

/// W7b: a new save root does not inherit the old root's folder names, a finished folder frees
/// its name, and a name read back from the partial area is sanitized like a new one.
#[test]
fn folder_names_follow_the_save_root_and_end_with_their_folder() {
    let a = TempDir::new("names-a");
    let b = TempDir::new("names-b");
    let root = Arc::new(RwLock::new(a.0.clone()));
    let mut files = DiskSink::new(
        Arc::clone(&root),
        Arc::new(AtomicBool::new(true)),
        1,
        Arc::new(|_, _| {}),
    );
    assert_eq!(files.group_folder(&[1; 16], "Album").unwrap(), "Album");
    assert_eq!(files.group_folder(&[2; 16], "Album").unwrap(), "Album (2)");
    *root.write().unwrap() = b.0.clone();
    assert_eq!(
        files.group_folder(&[3; 16], "Album").unwrap(),
        "Album",
        "B has no Album yet"
    );

    // Album finishes in A and the user deletes it: the name is free there again.
    *root.write().unwrap() = a.0.clone();
    group_arrived(&a.0, &[1; 16]);
    assert_eq!(files.group_folder(&[4; 16], "Album").unwrap(), "Album");
    // Its own late directories still find it.
    assert_eq!(files.group_folder(&[1; 16], "Album").unwrap(), "Album");
    // "Album (2)" is still on its way, so it keeps its name.
    assert_eq!(
        files.group_folder(&[5; 16], "Album (2)").unwrap(),
        "Album (2) (2)"
    );

    fs::write(
        a.0.join(PARTIAL_DIR)
            .join(hex(&[6; 16]))
            .with_extension("grp"),
        r"..\..\Windows",
    )
    .unwrap();
    assert_eq!(
        files.group_folder(&[6; 16], "x").unwrap(),
        sanitize_name(r"..\..\Windows")
    );
}

/// W11b: cancelling a folder while no phone is connected deletes the partial of every member,
/// and a partial of one piece, which can never resume, is not kept at all.
#[test]
fn a_cancelled_folder_leaves_no_member_behind() {
    let dir = TempDir::new("group-discard");
    let mut files = sink(&dir, true);
    let group = TransferGroup {
        key: [7; 16],
        folder: "Trip".into(),
        files: 3,
        bytes: 0,
    };
    for (key, size) in [
        (1u8, 2 * PIECE_BYTES),
        (2, 3 * PIECE_BYTES),
        (3, PIECE_BYTES),
    ] {
        let placement = Placement::in_folder("Trip", &format!("f{key}.bin"));
        let offer = IncomingFile {
            group: Some(&group),
            ..offer(key, &placement, size)
        };
        let (mut partial, _) = files.begin(&offer).unwrap();
        files.write_at(&mut partial, 0, b"some data").unwrap();
        files.abort(partial, true);
    }
    let parts = |dir: &TempDir| {
        dir.names(PARTIAL_DIR)
            .into_iter()
            .filter(|n| Path::new(n).extension().is_some_and(|x| x == "part"))
            .count()
    };
    assert_eq!(parts(&dir), 2, "the one-piece member kept nothing");
    discard_partials(&dir.0, &group.key, true);
    assert_eq!(dir.names(PARTIAL_DIR), Vec::<String>::new());
}
