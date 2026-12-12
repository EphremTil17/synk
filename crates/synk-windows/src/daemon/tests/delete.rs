//! Deleting finished rows, against a real phone-side session over loopback: received files and
//! folders go to a stand-in Recycle Bin (never the real one), sent rows only leave the list, and
//! what cannot be recycled stays and is named.

use synk_core::protocol::{TransferGroup, TRANSFER_CHUNK_BYTES};
use synk_core::transfer::FileSource;

use super::super::hub::{Deleted, RecycleBin, RowState, TransferRow};
use super::files::{files_harness, phone_inbox, phone_sends_folder, row, row_is, wait_long};
use super::*;
use crate::files::identity::identify;
use crate::files::receiver::{hex, PARTIAL_DIR};
use crate::shell::PERMANENT;

/// Stands in for the Recycle Bin: moves an item whole into its own folder (a folder as one
/// entry) and records every path it is given; it turns down the paths in `refuse` the way the
/// shell turns down a delete that would be permanent.
struct FakeBin {
    dir: PathBuf,
    refuse: Vec<PathBuf>,
    asked: StdMutex<Vec<PathBuf>>,
    /// How long each item takes (a long shell operation).
    delay: Duration,
    /// When set, each item waits in the Recycle Bin until the test lets it go.
    gate: Option<Gate>,
}

/// The test hears each path that enters the Recycle Bin, and lets it go on.
struct Gate {
    entered: StdMutex<mpsc::Sender<PathBuf>>,
    proceed: StdMutex<mpsc::Receiver<()>>,
}

impl FakeBin {
    fn new(dir: PathBuf, refuse: Vec<PathBuf>) -> Self {
        Self {
            dir,
            refuse,
            asked: StdMutex::default(),
            delay: Duration::ZERO,
            gate: None,
        }
    }

    /// A Recycle Bin that holds each item until told: the test receives the path from the first
    /// channel and lets it go with the second.
    fn gated(dir: PathBuf) -> (Self, mpsc::Receiver<PathBuf>, mpsc::Sender<()>) {
        let (entered, heard) = mpsc::channel();
        let (go, proceed) = mpsc::channel();
        let mut bin = Self::new(dir, Vec::new());
        bin.gate = Some(Gate {
            entered: StdMutex::new(entered),
            proceed: StdMutex::new(proceed),
        });
        (bin, heard, go)
    }

    fn asked(&self) -> Vec<PathBuf> {
        lock(&self.asked).clone()
    }
}

impl RecycleBin for FakeBin {
    fn recycle(&self, path: &Path) -> io::Result<()> {
        lock(&self.asked).push(path.to_owned());
        fs::symlink_metadata(path)?;
        if self.refuse.iter().any(|p| p == path) {
            return Err(io::Error::other(PERMANENT));
        }
        std::thread::sleep(self.delay);
        if let Some(gate) = &self.gate {
            let _ = lock(&gate.entered).send(path.to_owned());
            let _ = lock(&gate.proceed).recv();
        }
        fs::create_dir_all(&self.dir)?;
        fs::rename(path, self.dir.join(path.file_name().unwrap()))
    }
}

const WHEN: u64 = 1_600_000_000_000;

fn ids(h: &Harness, names: &[&str]) -> Vec<String> {
    names.iter().map(|name| row(h, name).id).collect()
}

fn sorted(mut ids: Vec<String>) -> Vec<String> {
    ids.sort();
    ids
}

/// W1: a received file and a received folder go to the Recycle Bin, the folder as one item with
/// everything in it, empty folders too; their rows leave the list for good (also after a
/// restart) and the notice counts them. The same file sent again afterwards arrives again
/// (Decision 10: every send has a new key).
#[tokio::test(flavor = "multi_thread")]
async fn w1_received_files_and_folders_go_to_the_recycle_bin_one_item_each() {
    let h = files_harness("del-w1", isolated(&RecordingSink::default())).await;
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;
    let pdf = b"%PDF".to_vec();
    assert_eq!(
        send(&mut phone, 1, TransferKind::File, "report.pdf", pdf.clone()).await,
        (true, String::new())
    );
    let src = h.dir.0.join("phone-src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.txt"), b"a").unwrap();
    fs::write(src.join("b.txt"), b"b").unwrap();
    let album = TransferGroup {
        key: [7; 16],
        folder: "Album".into(),
        files: 2,
        bytes: 2,
    };
    phone_sends_folder(
        &mut phone,
        &album,
        &[("sub", WHEN), ("empty", WHEN)],
        &[
            ("a.txt", src.join("a.txt")),
            ("sub/b.txt", src.join("b.txt")),
        ],
    )
    .await;
    wait_for("both rows", || {
        row_is(&h, "report.pdf", RowState::Done) && row_is(&h, "Album", RowState::Done)
    })
    .await;
    let root = h.downloads();
    let (file, folder) = (row(&h, "report.pdf").id, row(&h, "Album").id);

    let bin = FakeBin::new(h.dir.0.join("bin"), Vec::new());
    let before = h.state.ui_refreshes.load(Ordering::Relaxed);
    let deleted = h
        .state
        .delete_transfers(&[file.clone(), folder.clone()], true, &bin);

    assert_eq!(
        bin.asked(),
        [
            root.join("Documents").join("report.pdf"),
            root.join("Folders").join("Album")
        ],
        "one request per row: the file, and the folder itself"
    );
    assert_eq!(
        files_under(&h.dir.0.join("bin")),
        ["Album/a.txt", "Album/sub/b.txt", "report.pdf"]
    );
    assert!(h.dir.0.join("bin/Album/empty").is_dir());
    assert_eq!(files_under(&root), Vec::<String>::new());
    assert_eq!(
        deleted,
        Deleted {
            removed: vec![file, folder],
            kept: Vec::new(),
            notice: "Moved 2 items to the Recycle Bin".into(),
        }
    );
    assert_eq!(h.state.transfer_rows(), Vec::<TransferRow>::new());
    assert!(
        h.state.ui_refreshes.load(Ordering::Relaxed) > before,
        "the window gets the shorter list"
    );

    h.state.save_transfers().unwrap();
    let restarted = DaemonState::with_dirs(h.dir.0.join("data"), root.clone()).unwrap();
    assert!(restarted.transfer_rows().is_empty(), "gone after a restart");

    assert_eq!(
        send(&mut phone, 2, TransferKind::File, "report.pdf", pdf.clone()).await,
        (true, String::new())
    );
    wait_for("the new row", || row_is(&h, "report.pdf", RowState::Done)).await;
    assert_eq!(fs::read(root.join("Documents/report.pdf")).unwrap(), pdf);
}

/// W2: in one delete with a received file, sent rows (a file and a folder) only leave the list:
/// the Recycle Bin is asked for the received file alone and the sends' sources are untouched,
/// byte for byte.
#[tokio::test(flavor = "multi_thread")]
async fn w2_sent_rows_in_a_delete_only_leave_the_list_and_their_sources_stay() {
    let h = files_harness("del-w2", isolated(&RecordingSink::default())).await;
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;
    assert_eq!(
        send(
            &mut phone,
            1,
            TransferKind::File,
            "photo.jpg",
            b"jpeg".to_vec()
        )
        .await,
        (true, String::new())
    );
    phone.closed.close();
    wait_for("the phone to go", || !h.state.sessions.is_active()).await;

    let src = h.dir.0.join("src");
    fs::create_dir_all(src.join("Trip/day 1")).unwrap();
    fs::write(src.join("notes.txt"), b"mine").unwrap();
    fs::write(src.join("Trip/day 1/map.png"), b"png").unwrap();
    let (phone, _) = h.connect().await.unwrap();
    let _inbox = phone_inbox(phone, &h.dir.0.join("phone"), Duration::ZERO);
    h.state
        .send_paths(&[src.join("notes.txt"), src.join("Trip")], false)
        .unwrap();
    wait_for("both sent", || {
        row_is(&h, "notes.txt", RowState::Done) && row_is(&h, "Trip", RowState::Done)
    })
    .await;

    let all = ids(&h, &["photo.jpg", "notes.txt", "Trip"]);
    let bin = FakeBin::new(h.dir.0.join("bin"), Vec::new());
    let deleted = h.state.delete_transfers(&all, true, &bin);

    assert_eq!(
        bin.asked(),
        [h.downloads().join("Pictures").join("photo.jpg")]
    );
    assert_eq!(
        deleted.notice,
        "Moved 1 item to the Recycle Bin and removed 2 from the list"
    );
    assert_eq!(sorted(deleted.removed), sorted(all));
    assert_eq!(deleted.kept, Vec::<String>::new());
    assert_eq!(h.state.transfer_rows(), Vec::<TransferRow>::new());
    assert_eq!(files_under(&src), ["Trip/day 1/map.png", "notes.txt"]);
    assert_eq!(fs::read(src.join("notes.txt")).unwrap(), b"mine");
    assert_eq!(fs::read(src.join("Trip/day 1/map.png")).unwrap(), b"png");
}

/// W3: a received file the Recycle Bin turns down (Windows would delete it permanently) keeps
/// its file and its row and is named in the notice with why; a received file already deleted
/// elsewhere just leaves the list (Decision 8); a row still running is left alone and named.
#[tokio::test(flavor = "multi_thread")]
async fn w3_what_cannot_be_recycled_stays_and_is_named() {
    let h = files_harness("del-w3", isolated(&RecordingSink::default())).await;
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;
    for (id, name) in [(1, "keep.pdf"), (2, "go.pdf"), (3, "gone.pdf")] {
        assert_eq!(
            send(&mut phone, id, TransferKind::File, name, name.into()).await,
            (true, String::new())
        );
    }
    phone.closed.close();
    wait_for("the phone to go", || !h.state.sessions.is_active()).await;
    let docs = h.downloads().join("Documents");
    fs::remove_file(docs.join("gone.pdf")).unwrap();
    let src = h.dir.0.join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("later.txt"), b"later").unwrap();
    h.state.send_paths(&[src.join("later.txt")], false).unwrap();
    assert!(row_is(&h, "later.txt", RowState::Queued));

    let all = ids(&h, &["keep.pdf", "go.pdf", "gone.pdf", "later.txt"]);
    let bin = FakeBin::new(h.dir.0.join("bin"), vec![docs.join("keep.pdf")]);
    let deleted = h.state.delete_transfers(&all, true, &bin);

    assert_eq!(
        deleted.notice,
        "Moved 1 item to the Recycle Bin and removed 1 from the list. Not moved: keep.pdf \
         (Windows would delete it permanently) and later.txt (still in progress)"
    );
    assert_eq!(deleted.kept, [all[0].clone(), all[3].clone()]);
    assert_eq!(
        sorted(deleted.removed),
        sorted(vec![all[1].clone(), all[2].clone()])
    );
    assert_eq!(fs::read(docs.join("keep.pdf")).unwrap(), b"keep.pdf");
    assert!(row_is(&h, "keep.pdf", RowState::Done));
    assert!(row_is(&h, "later.txt", RowState::Queued));
    assert_eq!(h.state.transfer_rows().len(), 2);
    assert_eq!(files_under(&h.dir.0.join("bin")), ["go.pdf"]);
    assert_eq!(fs::read(src.join("later.txt")).unwrap(), b"later");
}

/// Both: Remove from list, for one row or for a selection, never touches a file, and Clear
/// finished still only clears the list.
#[tokio::test(flavor = "multi_thread")]
async fn removing_from_the_list_never_touches_a_file() {
    let h = files_harness("del-both", isolated(&RecordingSink::default())).await;
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;
    for (id, name) in [(1, "a.pdf"), (2, "b.pdf"), (3, "c.pdf")] {
        assert_eq!(
            send(&mut phone, id, TransferKind::File, name, name.into()).await,
            (true, String::new())
        );
    }
    let src = h.dir.0.join("phone-src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.txt"), b"a").unwrap();
    let album = TransferGroup {
        key: [9; 16],
        folder: "Album".into(),
        files: 1,
        bytes: 1,
    };
    phone_sends_folder(&mut phone, &album, &[], &[("a.txt", src.join("a.txt"))]).await;
    wait_for("every row", || {
        ["a.pdf", "b.pdf", "c.pdf", "Album"]
            .iter()
            .all(|name| row_is(&h, name, RowState::Done))
    })
    .await;
    let saved = [
        "Documents/a.pdf",
        "Documents/b.pdf",
        "Documents/c.pdf",
        "Folders/Album/a.txt",
    ];
    assert_eq!(files_under(&h.downloads()), saved);

    let bin = FakeBin::new(h.dir.0.join("bin"), Vec::new());
    h.state
        .transfer_action(&row(&h, "a.pdf").id, "remove")
        .unwrap();
    let deleted = h
        .state
        .delete_transfers(&ids(&h, &["b.pdf", "Album"]), false, &bin);
    assert_eq!(deleted.notice, "Removed 2 items from the list");
    assert_eq!(h.state.transfer_rows().len(), 1);
    h.state.clear_transfers();
    assert_eq!(h.state.transfer_rows(), Vec::<TransferRow>::new());

    assert_eq!(bin.asked(), Vec::<PathBuf>::new());
    assert_eq!(files_under(&h.downloads()), saved);
}

/// Deleting a failed received file leaves nothing of it behind: the partial it kept for a resume
/// goes with its row (nothing will resume it now), while Remove from list keeps a partial as it
/// always has, for the phone to continue.
#[tokio::test(flavor = "multi_thread")]
async fn deleting_a_failed_received_file_drops_the_partial_it_kept() {
    let h = files_harness("del-partial", isolated(&RecordingSink::default())).await;
    let (phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;
    let size = 12 * 1024 * 1024;
    let cut = size / 2 / TRANSFER_CHUNK_BYTES * TRANSFER_CHUNK_BYTES;
    let files = [
        (1, "deleted.mov", [0x31; 16]),
        (2, "listed.mov", [0x32; 16]),
    ];
    for (id, name, key) in files {
        let offer = ControlFrame::TransferOffer {
            transfer_id: id,
            kind: TransferKind::File,
            to_clipboard: false,
            file_key: key,
            name: name.into(),
            size: size as u64,
            mtime_ms: 0,
            group: None,
        };
        phone.bulk.send(BulkItem::Frame(offer)).await.unwrap();
        for offset in (0..cut).step_by(TRANSFER_CHUNK_BYTES) {
            let chunk = BulkItem::Chunk {
                transfer_id: id,
                offset: offset as u64,
                data: vec![0x5a; TRANSFER_CHUNK_BYTES].into(),
            };
            phone.bulk.send(chunk).await.unwrap();
        }
    }
    let area = h.downloads().join(PARTIAL_DIR);
    let kept = |key: [u8; 16]| {
        let stem = area.join(hex(&key));
        fs::metadata(stem.with_extension("part")).is_ok_and(|m| m.len() == cut as u64)
            && stem.with_extension("rec").is_file()
    };
    wait_long("half of each on the PC", 30, || {
        files.iter().all(|(_, _, key)| kept(*key))
    })
    .await;
    drop(phone);
    wait_for("both rows to stop", || {
        row_is(&h, "deleted.mov", RowState::Failed) && row_is(&h, "listed.mov", RowState::Failed)
    })
    .await;
    assert!(
        kept([0x31; 16]) && kept([0x32; 16]),
        "a failed row keeps its partial"
    );
    // Saving elsewhere now does not lose track of where these partials are.
    h.state.set_save_root(h.dir.0.join("elsewhere"));

    let bin = FakeBin::new(h.dir.0.join("bin"), Vec::new());
    let deleted = h
        .state
        .delete_transfers(&[row(&h, "deleted.mov").id], true, &bin);
    assert_eq!(deleted.notice, "Discarded 1 partial download");
    assert_eq!(bin.asked(), Vec::<PathBuf>::new());
    let stem = area.join(hex(&[0x31; 16]));
    assert!(!stem.with_extension("part").exists());
    assert!(!stem.with_extension("rec").exists());

    let listed = h
        .state
        .delete_transfers(&[row(&h, "listed.mov").id], false, &bin);
    assert_eq!(listed.notice, "Removed 1 item from the list");
    assert!(kept([0x32; 16]), "Remove from list keeps the partial");
    assert_eq!(h.state.transfer_rows(), Vec::<TransferRow>::new());
}

/// The phone sends `members` (file key, path in the folder, source) of `group`, waiting for
/// each to be saved; transfer ids start at `first`.
async fn send_members(
    phone: &mut SessionHandles,
    group: &TransferGroup,
    members: &[([u8; 16], &str, PathBuf)],
    first: u64,
) {
    let sender = TransferSender::start(phone.bulk.clone(), Arc::new(|_| {}));
    for (n, (key, rel, path)) in (first..).zip(members) {
        let source = Arc::new(FileSource::new(fs::File::open(path).unwrap()).unwrap());
        let file = OutgoingFile::file(n, TransferKind::File, *key, *rel, source);
        assert!(sender.send(file.in_group(group.clone())));
    }
    let mut left: HashSet<u64> = (first..first + members.len() as u64).collect();
    tokio::time::timeout(Duration::from_secs(30), async {
        while !left.is_empty() {
            match phone.incoming.recv().await {
                Some(ControlFrame::TransferResult {
                    transfer_id, ok, ..
                }) => {
                    assert!(ok, "member {transfer_id} failed");
                    left.remove(&transfer_id);
                }
                Some(frame) => sender.handle(frame),
                None => panic!("the session ended"),
            }
        }
    })
    .await
    .expect("every member answered");
}

/// Decision 8 by identity: after the owner deletes a received file or folder in Explorer, a
/// newer one of the same name takes its path; deleting the old row then takes nothing and the
/// newer item stays. The same for the user's own file put where a received one was.
#[tokio::test(flavor = "multi_thread")]
async fn a_name_used_again_is_never_taken_for_the_deleted_item() {
    let h = files_harness("del-reuse", isolated(&RecordingSink::default())).await;
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;
    let docs = h.downloads().join("Documents");
    let bin = FakeBin::new(h.dir.0.join("bin"), Vec::new());
    let rows_named = |name: &str| -> Vec<TransferRow> {
        h.state
            .transfer_rows()
            .into_iter()
            .filter(|r| r.name == name)
            .collect()
    };

    assert_eq!(
        send(
            &mut phone,
            1,
            TransferKind::File,
            "report.pdf",
            b"OLD".to_vec()
        )
        .await,
        (true, String::new())
    );
    fs::remove_file(docs.join("report.pdf")).unwrap();
    assert_eq!(
        send(
            &mut phone,
            2,
            TransferKind::File,
            "report.pdf",
            b"NEW".to_vec()
        )
        .await,
        (true, String::new())
    );
    let [newer, older] = rows_named("report.pdf").try_into().unwrap();
    assert_eq!(older.path, newer.path, "the newer file took the old path");
    let deleted = h
        .state
        .delete_transfers(std::slice::from_ref(&older.id), true, &bin);
    assert_eq!(
        deleted.notice,
        "Removed 1 item from the list. Left alone: report.pdf (another item is there now)"
    );
    assert_eq!(fs::read(docs.join("report.pdf")).unwrap(), b"NEW");
    assert_eq!(rows_named("report.pdf"), [newer]);

    assert_eq!(
        send(
            &mut phone,
            3,
            TransferKind::File,
            "notes.txt",
            b"phone".to_vec()
        )
        .await,
        (true, String::new())
    );
    fs::remove_file(docs.join("notes.txt")).unwrap();
    fs::write(docs.join("notes.txt"), b"mine").unwrap();
    let deleted = h
        .state
        .delete_transfers(&[row(&h, "notes.txt").id], true, &bin);
    assert_eq!(
        deleted.notice,
        "Removed 1 item from the list. Left alone: notes.txt (another item is there now)"
    );
    assert_eq!(fs::read(docs.join("notes.txt")).unwrap(), b"mine");

    let src = h.dir.0.join("phone-src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.txt"), b"a").unwrap();
    fs::write(src.join("b.txt"), b"b").unwrap();
    let album = |key: u8| TransferGroup {
        key: [key; 16],
        folder: "Album".into(),
        files: 1,
        bytes: 1,
    };
    let area = h.downloads().join(PARTIAL_DIR);
    phone_sends_folder(&mut phone, &album(1), &[], &[("a.txt", src.join("a.txt"))]).await;
    wait_for("the first folder", || row_is(&h, "Album", RowState::Done)).await;
    wait_for("its name to be let go", || {
        !area.join(hex(&[1; 16])).with_extension("grp").exists()
    })
    .await;
    fs::remove_dir_all(h.downloads().join("Folders").join("Album")).unwrap();
    phone_sends_folder(&mut phone, &album(2), &[], &[("b.txt", src.join("b.txt"))]).await;
    wait_for("the second folder", || {
        let rows = rows_named("Album");
        rows.len() == 2 && rows.iter().all(|r| r.state == RowState::Done)
    })
    .await;
    let [newer, older] = rows_named("Album").try_into().unwrap();
    assert_eq!(older.path, newer.path);
    let deleted = h.state.delete_transfers(&[older.id], true, &bin);
    assert_eq!(
        deleted.notice,
        "Removed 1 item from the list. Left alone: Album (another item is there now)"
    );
    assert_eq!(files_under(&h.downloads().join("Folders")), ["Album/b.txt"]);

    assert_eq!(bin.asked(), Vec::<PathBuf>::new(), "nothing was taken");
}

/// A failed received folder holds the files it already saved: deleting it moves them to the
/// Recycle Bin as one folder, drops the partial of the file it was in the middle of and the
/// folder's name record, and forgets that its files were received, so the phone sending the
/// same folder again fills one complete folder under the same name.
#[tokio::test(flavor = "multi_thread")]
async fn deleting_a_failed_received_folder_recycles_what_it_saved() {
    let h = files_harness("del-folder", isolated(&RecordingSink::default())).await;
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;
    let src = h.dir.0.join("phone-src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.txt"), b"a").unwrap();
    fs::write(src.join("b.txt"), b"b").unwrap();
    let big = 12 * 1024 * 1024;
    fs::write(src.join("big.mov"), vec![0x5a; big]).unwrap();
    let group = TransferGroup {
        key: [0x41; 16],
        folder: "Album".into(),
        files: 3,
        bytes: 2 + big as u64,
    };
    let (ka, kb, kc) = ([0x61; 16], [0x62; 16], [0x63; 16]);
    send_members(
        &mut phone,
        &group,
        &[
            (ka, "a.txt", src.join("a.txt")),
            (kb, "sub/b.txt", src.join("b.txt")),
        ],
        4000,
    )
    .await;
    // The third member stops halfway when the phone goes.
    let offer = ControlFrame::TransferOffer {
        transfer_id: 4002,
        kind: TransferKind::File,
        to_clipboard: false,
        file_key: kc,
        name: "big.mov".into(),
        size: big as u64,
        mtime_ms: 0,
        group: Some(group.clone()),
    };
    phone.bulk.send(BulkItem::Frame(offer)).await.unwrap();
    let cut = big / 2 / TRANSFER_CHUNK_BYTES * TRANSFER_CHUNK_BYTES;
    for offset in (0..cut).step_by(TRANSFER_CHUNK_BYTES) {
        let chunk = BulkItem::Chunk {
            transfer_id: 4002,
            offset: offset as u64,
            data: vec![0x5a; TRANSFER_CHUNK_BYTES].into(),
        };
        phone.bulk.send(chunk).await.unwrap();
    }
    let area = h.downloads().join(PARTIAL_DIR);
    let at = |key: &[u8; 16], ext: &str| area.join(hex(key)).with_extension(ext);
    wait_long("half of big.mov", 30, || {
        fs::metadata(at(&kc, "part")).is_ok_and(|m| m.len() == cut as u64)
    })
    .await;
    drop(phone);
    wait_for("the folder to stop", || {
        row_is(&h, "Album", RowState::Failed)
    })
    .await;
    let folder = h.downloads().join("Folders").join("Album");
    for record in [
        at(&kc, "part"),
        at(&group.key, "grp"),
        at(&ka, "got"),
        at(&kb, "got"),
    ] {
        assert!(record.is_file(), "{} kept for a resume", record.display());
    }

    let bin = FakeBin::new(h.dir.0.join("bin"), Vec::new());
    let deleted = h.state.delete_transfers(&[row(&h, "Album").id], true, &bin);
    assert_eq!(deleted.notice, "Moved 1 item to the Recycle Bin");
    assert_eq!(bin.asked(), [folder]);
    assert_eq!(
        files_under(&h.dir.0.join("bin")),
        ["Album/a.txt", "Album/sub/b.txt"]
    );
    for record in [
        at(&kc, "part"),
        at(&kc, "rec"),
        at(&group.key, "grp"),
        at(&ka, "got"),
        at(&kb, "got"),
    ] {
        assert!(!record.exists(), "{} left behind", record.display());
    }

    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the phone back", || h.state.sessions.is_active()).await;
    send_members(
        &mut phone,
        &group,
        &[
            (ka, "a.txt", src.join("a.txt")),
            (kb, "sub/b.txt", src.join("b.txt")),
            (kc, "big.mov", src.join("big.mov")),
        ],
        5000,
    )
    .await;
    wait_for("the folder again", || row_is(&h, "Album", RowState::Done)).await;
    assert_eq!(
        files_under(&h.downloads()),
        [
            "Folders/Album/a.txt",
            "Folders/Album/big.mov",
            "Folders/Album/sub/b.txt"
        ]
    );
}

/// A folder row follows the save root of its latest attempt: when Save to changes between two
/// of its files, the row points at the folder in the new root, and that is what a delete takes.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_row_follows_the_root_of_its_latest_attempt() {
    let h = files_harness("del-root", isolated(&RecordingSink::default())).await;
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;
    let src = h.dir.0.join("phone-src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.txt"), b"a").unwrap();
    fs::write(src.join("b.txt"), b"b").unwrap();
    let group = TransferGroup {
        key: [0x54; 16],
        folder: "Trip".into(),
        files: 2,
        bytes: 2,
    };
    send_members(
        &mut phone,
        &group,
        &[([0x71; 16], "a.txt", src.join("a.txt"))],
        6000,
    )
    .await;
    let elsewhere = h.dir.0.join("elsewhere");
    h.state.set_save_root(elsewhere.clone());
    send_members(
        &mut phone,
        &group,
        &[([0x72; 16], "b.txt", src.join("b.txt"))],
        6100,
    )
    .await;
    wait_for("the folder", || row_is(&h, "Trip", RowState::Done)).await;
    let moved = elsewhere.join("Folders").join("Trip");
    assert_eq!(
        row(&h, "Trip").path.as_deref(),
        Some(moved.to_string_lossy().as_ref())
    );
    let bin = FakeBin::new(h.dir.0.join("bin"), Vec::new());
    h.state.delete_transfers(&[row(&h, "Trip").id], true, &bin);
    assert_eq!(bin.asked(), [moved]);
}

/// One delete at a time: the same delete twice at once (a held Delete key) takes the item once
/// and reports it once; the repeat waits and finds nothing left to do.
#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_delete_waits_and_finds_nothing_left() {
    let h = files_harness("del-twice", isolated(&RecordingSink::default())).await;
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;
    assert_eq!(
        send(
            &mut phone,
            1,
            TransferKind::File,
            "report.pdf",
            b"%PDF".to_vec()
        )
        .await,
        (true, String::new())
    );
    let mut bin = FakeBin::new(h.dir.0.join("bin"), Vec::new());
    bin.delay = Duration::from_millis(300);
    let id = vec![row(&h, "report.pdf").id];
    let (one, two) = std::thread::scope(|scope| {
        let one = scope.spawn(|| h.state.delete_transfers(&id, true, &bin));
        let two = scope.spawn(|| h.state.delete_transfers(&id, true, &bin));
        (one.join().unwrap(), two.join().unwrap())
    });
    assert_eq!(bin.asked().len(), 1, "the item was asked for once");
    let mut notices = [one.notice, two.notice];
    notices.sort();
    assert_eq!(notices, ["", "Moved 1 item to the Recycle Bin"]);
}

/// The phone offers `size` bytes of `name` (file key `key`) as transfer `id` and sends half of
/// it, whole chunks only; returns how much it sent.
async fn send_half(
    phone: &SessionHandles,
    id: u64,
    name: &str,
    key: [u8; 16],
    size: usize,
) -> usize {
    let offer = ControlFrame::TransferOffer {
        transfer_id: id,
        kind: TransferKind::File,
        to_clipboard: false,
        file_key: key,
        name: name.into(),
        size: size as u64,
        mtime_ms: 0,
        group: None,
    };
    phone.bulk.send(BulkItem::Frame(offer)).await.unwrap();
    let cut = size / 2 / TRANSFER_CHUNK_BYTES * TRANSFER_CHUNK_BYTES;
    for offset in (0..cut).step_by(TRANSFER_CHUNK_BYTES) {
        let chunk = BulkItem::Chunk {
            transfer_id: id,
            offset: offset as u64,
            data: vec![0x5a; TRANSFER_CHUNK_BYTES].into(),
        };
        phone.bulk.send(chunk).await.unwrap();
    }
    cut
}

/// The partial download `root` keeps of the file `key`, when it is `len` bytes.
fn partial_of(root: &Path, key: [u8; 16], len: usize) -> bool {
    let stem = root.join(PARTIAL_DIR).join(hex(&key));
    fs::metadata(stem.with_extension("part")).is_ok_and(|m| m.len() == len as u64)
}

/// A save that lands on a path marks every older row's entry for it replaced, and a replaced
/// entry is never recycled. Here the older row has no file ID (as on FAT or exFAT) and the newer
/// file has its creation time (a name reused within seconds gets it back), size and last write
/// (the phone's), and the newer row has left the list: the older row still takes nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_path_saved_again_is_never_recycled_for_the_older_row() {
    let h = files_harness("del-replaced", isolated(&RecordingSink::default())).await;
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;
    let src = h.dir.0.join("phone-src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("report.pdf"), b"same bytes").unwrap();
    fs::File::options()
        .write(true)
        .open(src.join("report.pdf"))
        .unwrap()
        .set_times(
            fs::FileTimes::new()
                .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
        )
        .unwrap();
    let report = |id| {
        let source = FileSource::new(fs::File::open(src.join("report.pdf")).unwrap()).unwrap();
        OutgoingFile::file(
            id,
            TransferKind::File,
            random_bytes(),
            "report.pdf",
            Arc::new(source),
        )
    };
    let docs = h.downloads().join("Documents");
    assert_eq!(
        send_file(&mut phone, report(1)).await,
        (true, String::new())
    );
    let older = row(&h, "report.pdf").id;
    h.state.forget_file_id(&older);
    fs::remove_file(docs.join("report.pdf")).unwrap();
    assert_eq!(
        send_file(&mut phone, report(2)).await,
        (true, String::new())
    );
    let newer = row(&h, "report.pdf").id;
    assert_ne!(newer, older);
    let was = h.state.identity_of(&older).unwrap();
    let now = identify(&docs.join("report.pdf")).unwrap();
    assert_eq!(
        (now.volume, now.created, now.written),
        (was.volume, was.created, was.written),
        "the newer file looks like the older one"
    );
    h.state.transfer_action(&newer, "remove").unwrap();

    let bin = FakeBin::new(h.dir.0.join("bin"), Vec::new());
    let deleted = h.state.delete_transfers(&[older], true, &bin);
    assert_eq!(
        deleted.notice,
        "Removed 1 item from the list. Left alone: report.pdf (another item is there now)"
    );
    assert_eq!(bin.asked(), Vec::<PathBuf>::new());
    assert_eq!(fs::read(docs.join("report.pdf")).unwrap(), b"same bytes");
}

/// A failed folder retried after its folder was deleted saves into a new folder of the same
/// name: what the row saved is recorded again when it ends, so Delete takes the new folder.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_retried_after_its_folder_was_deleted_is_recognised_again() {
    let h = files_harness("del-retry-id", isolated(&RecordingSink::default())).await;
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;
    let src = h.dir.0.join("phone-src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.txt"), b"a").unwrap();
    fs::write(src.join("b.txt"), b"b").unwrap();
    let group = TransferGroup {
        key: [0x52; 16],
        folder: "Trip".into(),
        files: 2,
        bytes: 2,
    };
    send_members(
        &mut phone,
        &group,
        &[([0x81; 16], "a.txt", src.join("a.txt"))],
        7000,
    )
    .await;
    drop(phone);
    wait_for("the folder to stop", || {
        row_is(&h, "Trip", RowState::Failed)
    })
    .await;
    let folder = h.downloads().join("Folders").join("Trip");
    fs::remove_dir_all(&folder).unwrap();

    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the phone back", || h.state.sessions.is_active()).await;
    send_members(
        &mut phone,
        &group,
        &[
            ([0x83; 16], "a.txt", src.join("a.txt")),
            ([0x84; 16], "b.txt", src.join("b.txt")),
        ],
        7100,
    )
    .await;
    wait_for("the folder", || row_is(&h, "Trip", RowState::Done)).await;
    let bin = FakeBin::new(h.dir.0.join("bin"), Vec::new());
    let deleted = h.state.delete_transfers(&[row(&h, "Trip").id], true, &bin);
    assert_eq!(deleted.notice, "Moved 1 item to the Recycle Bin");
    assert_eq!(bin.asked(), [folder]);
}

/// While a delete works on a row, the phone cannot send it again: its offer is turned away, so
/// nothing lands in the folder being moved to the Recycle Bin.
#[tokio::test(flavor = "multi_thread")]
async fn an_offer_for_a_row_being_deleted_is_turned_away() {
    let h = files_harness("del-offer", isolated(&RecordingSink::default())).await;
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;
    let src = h.dir.0.join("phone-src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.txt"), b"a").unwrap();
    fs::write(src.join("b.txt"), b"b").unwrap();
    let group = TransferGroup {
        key: [0x53; 16],
        folder: "Album".into(),
        files: 2,
        bytes: 2,
    };
    send_members(
        &mut phone,
        &group,
        &[([0x85; 16], "a.txt", src.join("a.txt"))],
        7200,
    )
    .await;
    drop(phone);
    wait_for("the folder to stop", || {
        row_is(&h, "Album", RowState::Failed)
    })
    .await;
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the phone back", || h.state.sessions.is_active()).await;

    let (bin, entered, proceed) = FakeBin::gated(h.dir.0.join("bin"));
    let bin = Arc::new(bin);
    let deleting = {
        let (state, bin, id) = (Arc::clone(&h.state), Arc::clone(&bin), row(&h, "Album").id);
        tokio::task::spawn_blocking(move || state.delete_transfers(&[id], true, &*bin))
    };
    // The delete is in the Recycle Bin with the folder when the phone sends it again.
    tokio::task::spawn_blocking(move || entered.recv())
        .await
        .unwrap()
        .unwrap();
    let source = Arc::new(FileSource::new(fs::File::open(src.join("b.txt")).unwrap()).unwrap());
    let member = OutgoingFile::file(7300, TransferKind::File, [0x86; 16], "b.txt", source)
        .in_group(group.clone());
    assert_eq!(
        send_file(&mut phone, member).await,
        (false, "It is being deleted on the PC".into())
    );
    proceed.send(()).unwrap();
    let deleted = deleting.await.unwrap();
    assert_eq!(deleted.notice, "Moved 1 item to the Recycle Bin");
    assert_eq!(files_under(&h.dir.0.join("bin")), ["Album/a.txt"]);
    assert!(!h.downloads().join("Folders").join("Album").exists());
}

/// A row that starts again while a delete is busy with another stays in the list, and the
/// notice says so.
#[tokio::test(flavor = "multi_thread")]
async fn a_row_that_starts_again_during_a_delete_stays_and_is_named() {
    let h = files_harness("del-again", isolated(&RecordingSink::default())).await;
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;
    assert_eq!(
        send(&mut phone, 1, TransferKind::File, "r.pdf", b"r".to_vec()).await,
        (true, String::new())
    );
    phone.closed.close();
    wait_for("the phone to go", || !h.state.sessions.is_active()).await;
    let src = h.dir.0.join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("later.txt"), b"later").unwrap();
    h.state.send_paths(&[src.join("later.txt")], false).unwrap();
    let later = row(&h, "later.txt").id;
    h.state.transfer_action(&later, "cancel").unwrap();

    let (bin, entered, proceed) = FakeBin::gated(h.dir.0.join("bin"));
    let ids = [row(&h, "r.pdf").id, later.clone()];
    let deleted = std::thread::scope(|scope| {
        let deleting = scope.spawn(|| h.state.delete_transfers(&ids, true, &bin));
        // While the delete is in the Recycle Bin with r.pdf, the sent row is retried.
        entered.recv().unwrap();
        h.state.transfer_action(&later, "retry").unwrap();
        proceed.send(()).unwrap();
        deleting.join().unwrap()
    });
    assert_eq!(
        deleted.notice,
        "Moved 1 item to the Recycle Bin. Not moved: later.txt (it started again)"
    );
    assert_eq!(deleted.kept, [later]);
    assert!(row_is(&h, "later.txt", RowState::Queued));
}

/// A failed received file keeps a partial in every save root its attempts used; deleting it
/// drops them all.
#[tokio::test(flavor = "multi_thread")]
async fn deleting_a_failed_file_drops_its_partials_in_every_save_root() {
    let h = files_harness("del-roots", isolated(&RecordingSink::default())).await;
    let key = [0x34; 16];
    let size = 12 * 1024 * 1024;
    let (phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;
    let cut = send_half(&phone, 1, "clip.mov", key, size).await;
    wait_long("half on the PC", 30, || {
        partial_of(&h.downloads(), key, cut)
    })
    .await;
    drop(phone);
    wait_for("the row to stop", || {
        row_is(&h, "clip.mov", RowState::Failed)
    })
    .await;

    let elsewhere = h.dir.0.join("elsewhere");
    h.state.set_save_root(elsewhere.clone());
    let (phone, _) = h.connect().await.unwrap();
    wait_for("the phone back", || h.state.sessions.is_active()).await;
    send_half(&phone, 2, "clip.mov", key, size).await;
    wait_long("half again elsewhere", 30, || {
        partial_of(&elsewhere, key, cut)
    })
    .await;
    drop(phone);
    wait_for("the row to stop again", || {
        row_is(&h, "clip.mov", RowState::Failed) && !h.state.sessions.is_active()
    })
    .await;

    let bin = FakeBin::new(h.dir.0.join("bin"), Vec::new());
    let deleted = h
        .state
        .delete_transfers(&[row(&h, "clip.mov").id], true, &bin);
    assert_eq!(deleted.notice, "Discarded 1 partial download");
    for root in [h.downloads(), elsewhere] {
        let stem = root.join(PARTIAL_DIR).join(hex(&key));
        assert!(!stem.with_extension("part").exists(), "{}", root.display());
        assert!(!stem.with_extension("rec").exists(), "{}", root.display());
    }
}

/// Directories that come after a folder finished do not move its row: after Save to changes,
/// the row still points at the folder it saved, and a delete takes that folder.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_directory_does_not_move_a_finished_folder() {
    let h = files_harness("del-late", isolated(&RecordingSink::default())).await;
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;
    let src = h.dir.0.join("phone-src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.txt"), b"a").unwrap();
    let group = TransferGroup {
        key: [0x55; 16],
        folder: "Trip".into(),
        files: 1,
        bytes: 1,
    };
    phone_sends_folder(&mut phone, &group, &[], &[("a.txt", src.join("a.txt"))]).await;
    wait_for("the folder", || row_is(&h, "Trip", RowState::Done)).await;
    let folder = h.downloads().join("Folders").join("Trip");

    h.state.set_save_root(h.dir.0.join("elsewhere"));
    phone_sends_folder(&mut phone, &group, &[("late", WHEN)], &[]).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        row(&h, "Trip").path.as_deref(),
        Some(folder.to_string_lossy().as_ref())
    );
    let bin = FakeBin::new(h.dir.0.join("bin"), Vec::new());
    h.state.delete_transfers(&[row(&h, "Trip").id], true, &bin);
    assert_eq!(bin.asked(), [folder]);
}

/// Right before its folder goes to the Recycle Bin, a row is checked again: a failed folder
/// retried while the delete was busy with another row stays, its folder untouched, and the
/// notice says so.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_retried_during_a_delete_is_not_recycled() {
    let h = files_harness("del-recheck", isolated(&RecordingSink::default())).await;
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;
    assert_eq!(
        send(&mut phone, 1, TransferKind::File, "r.pdf", b"r".to_vec()).await,
        (true, String::new())
    );
    let src = h.dir.0.join("phone-src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.txt"), b"a").unwrap();
    let group = TransferGroup {
        key: [0x56; 16],
        folder: "Album".into(),
        files: 2,
        bytes: 2,
    };
    send_members(
        &mut phone,
        &group,
        &[([0x87; 16], "a.txt", src.join("a.txt"))],
        7400,
    )
    .await;
    drop(phone);
    wait_for("the folder to stop", || {
        row_is(&h, "Album", RowState::Failed)
    })
    .await;
    let (_phone, _) = h.connect().await.unwrap();
    wait_for("the phone back", || h.state.sessions.is_active()).await;

    let (bin, entered, proceed) = FakeBin::gated(h.dir.0.join("bin"));
    let album = row(&h, "Album").id;
    let ids = [row(&h, "r.pdf").id, album.clone()];
    let deleted = std::thread::scope(|scope| {
        let deleting = scope.spawn(|| h.state.delete_transfers(&ids, true, &bin));
        // While the delete is in the Recycle Bin with r.pdf, the folder is retried. A second
        // go-ahead is waiting in case the folder reached the bin too, so a failure cannot hang.
        entered.recv().unwrap();
        h.state.transfer_action(&album, "retry").unwrap();
        proceed.send(()).unwrap();
        proceed.send(()).unwrap();
        deleting.join().unwrap()
    });
    assert_eq!(
        deleted.notice,
        "Moved 1 item to the Recycle Bin. Not moved: Album (it started again)"
    );
    assert_eq!(bin.asked(), [h.downloads().join("Documents").join("r.pdf")]);
    assert!(h.downloads().join("Folders/Album/a.txt").is_file());
}

/// A row marked replaced (a newer save took its path) is its own again once its retry saves
/// somewhere new: Delete then takes the folder it saved.
#[tokio::test(flavor = "multi_thread")]
async fn a_replaced_row_that_saves_again_elsewhere_is_its_own_again() {
    let h = files_harness("del-own-again", isolated(&RecordingSink::default())).await;
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;
    let src = h.dir.0.join("phone-src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.txt"), b"a").unwrap();
    fs::write(src.join("b.txt"), b"b").unwrap();
    let group = TransferGroup {
        key: [0x57; 16],
        folder: "Album".into(),
        files: 2,
        bytes: 2,
    };
    send_members(
        &mut phone,
        &group,
        &[([0x88; 16], "a.txt", src.join("a.txt"))],
        7500,
    )
    .await;
    drop(phone);
    wait_for("the folder to stop", || {
        row_is(&h, "Album", RowState::Failed)
    })
    .await;
    let id = row(&h, "Album").id;
    // As after a newer folder took "Album" while this one no longer held the name.
    h.state.mark_replaced(&id);
    fs::remove_file(
        h.downloads()
            .join(PARTIAL_DIR)
            .join(hex(&group.key))
            .with_extension("grp"),
    )
    .unwrap();

    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the phone back", || h.state.sessions.is_active()).await;
    send_members(
        &mut phone,
        &group,
        &[
            ([0x89; 16], "a.txt", src.join("a.txt")),
            ([0x8a; 16], "b.txt", src.join("b.txt")),
        ],
        7600,
    )
    .await;
    wait_for("the folder", || row_is(&h, "Album", RowState::Done)).await;
    let own = h.downloads().join("Folders").join("Album (2)");
    assert_eq!(
        row(&h, "Album").path.as_deref(),
        Some(own.to_string_lossy().as_ref())
    );
    let bin = FakeBin::new(h.dir.0.join("bin"), Vec::new());
    let deleted = h.state.delete_transfers(&[id], true, &bin);
    assert_eq!(deleted.notice, "Moved 1 item to the Recycle Bin");
    assert_eq!(bin.asked(), [own]);
    assert!(h.downloads().join("Folders/Album/a.txt").is_file());
}
