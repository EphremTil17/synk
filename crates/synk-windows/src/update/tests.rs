//! Adversarial tests covering I3 (verification, redirects, caps, TOCTOU, non-ASCII paths)
//! and I4 (check-on-open gating, 24 h throttle, dismissal persistence, generic User-Agent).

use std::collections::HashMap;
use std::io::{self, Cursor, Read};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair};

use super::super::http::{HttpResponse, HttpTransport};
use super::super::url::{PinnedHttpsUrl, SemVer, LATEST_RELEASE_URL, MAX_INSTALLER_BYTES};
use super::super::verify::{self, encode_base64};
use super::*;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("synk-update-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct FakeClock(AtomicU64);

impl Clock for FakeClock {
    fn now_unix(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

#[derive(Clone)]
struct RecordedRequest {
    url: String,
    user_agent: String,
    accept: Option<String>,
}

enum ScriptedResponse {
    Static {
        status: u16,
        location: Option<String>,
        content_length: Option<u64>,
        body: Vec<u8>,
    },
    RepeatedChunk {
        content_length: Option<u64>,
        chunk: Vec<u8>,
        repeats: usize,
    },
    Error(String),
}

#[derive(Default)]
struct FakeTransport {
    routes: Mutex<HashMap<String, Vec<ScriptedResponse>>>,
    requests: Mutex<Vec<RecordedRequest>>,
}

impl FakeTransport {
    fn push(&self, url: &str, resp: ScriptedResponse) {
        self.routes
            .lock()
            .unwrap()
            .entry(url.to_owned())
            .or_default()
            .push(resp);
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }
}

struct RepeatingReader {
    chunk: Vec<u8>,
    pos: usize,
    remaining_repeats: usize,
}

impl Read for RepeatingReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.remaining_repeats == 0 {
            return Ok(0);
        }
        let avail = self.chunk.len() - self.pos;
        let copy_n = avail.min(out.len());
        out[..copy_n].copy_from_slice(&self.chunk[self.pos..self.pos + copy_n]);
        self.pos += copy_n;
        if self.pos == self.chunk.len() {
            self.pos = 0;
            self.remaining_repeats -= 1;
        }
        Ok(copy_n)
    }
}

impl HttpTransport for FakeTransport {
    fn get(
        &self,
        url: &PinnedHttpsUrl,
        user_agent: &str,
        accept: Option<&str>,
    ) -> Result<HttpResponse, String> {
        let url_str = url.to_string();
        self.requests.lock().unwrap().push(RecordedRequest {
            url: url_str.clone(),
            user_agent: user_agent.to_owned(),
            accept: accept.map(str::to_owned),
        });
        let next = {
            let mut map = self.routes.lock().unwrap();
            let queue = map
                .get_mut(&url_str)
                .ok_or_else(|| format!("no scripted response for {url_str}"))?;
            if queue.is_empty() {
                return Err(format!("scripted response exhausted for {url_str}"));
            }
            let item = queue.remove(0);
            drop(map);
            item
        };
        match next {
            ScriptedResponse::Static {
                status,
                location,
                content_length,
                body,
            } => Ok(HttpResponse {
                status,
                location,
                content_length,
                body: Box::new(Cursor::new(body)),
            }),
            ScriptedResponse::RepeatedChunk {
                content_length,
                chunk,
                repeats,
            } => Ok(HttpResponse {
                status: 200,
                location: None,
                content_length,
                body: Box::new(RepeatingReader {
                    chunk,
                    pos: 0,
                    remaining_repeats: repeats,
                }),
            }),
            ScriptedResponse::Error(msg) => Err(msg),
        }
    }
}

#[derive(Default)]
struct RecordingLauncher {
    launched: Mutex<Vec<PathBuf>>,
}

impl InstallerLauncher for RecordingLauncher {
    fn launch_verified(&self, installer: LockedVerifiedInstaller) -> Result<(), String> {
        // Prove the lock prevents concurrent writes/deletes at launch time.
        assert!(
            OpenOptions::new()
                .write(true)
                .open(&installer.path)
                .is_err(),
            "installer must remain locked against writes at launch"
        );
        self.launched.lock().unwrap().push(installer.path);
        Ok(())
    }
}

fn gen_keypair() -> (Ed25519KeyPair, [u8; 32]) {
    let rng = SystemRandom::new();
    let doc = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
    let pair = Ed25519KeyPair::from_pkcs8(doc.as_ref()).unwrap();
    let pubkey: [u8; 32] = pair.public_key().as_ref().try_into().unwrap();
    (pair, pubkey)
}

fn sign_installer_b64(pair: &Ed25519KeyPair, version: &str, installer: &[u8]) -> String {
    let sha = verify::sha256_hex_reader(installer).unwrap();
    let msg = verify::format_signed_message(SemVer::parse_tag(version).unwrap(), &sha);
    format!("{}\n", encode_base64(pair.sign(&msg).as_ref()))
}

fn release_json(version: &str, exe_size: u64, sig_size: u64, include_sig: bool) -> String {
    let exe_url = format!(
        "https://github.com/EphremTil17/synk/releases/download/v{version}/Synk-{version}-setup.exe"
    );
    let sig_url = format!(
        "https://github.com/EphremTil17/synk/releases/download/v{version}/Synk-{version}-setup.exe.sig"
    );
    let mut assets = vec![serde_json::json!({
        "name": format!("Synk-{version}-setup.exe"),
        "size": exe_size,
        "browser_download_url": exe_url,
    })];
    if include_sig {
        assets.push(serde_json::json!({
            "name": format!("Synk-{version}-setup.exe.sig"),
            "size": sig_size,
            "browser_download_url": sig_url,
        }));
    }
    serde_json::json!({
        "tag_name": format!("v{version}"),
        "draft": false,
        "prerelease": false,
        "body": "Bug fixes and sharp icons.",
        "assets": assets,
    })
    .to_string()
}

fn ok_response(bytes: Vec<u8>) -> ScriptedResponse {
    ScriptedResponse::Static {
        status: 200,
        location: None,
        content_length: Some(bytes.len() as u64),
        body: bytes,
    }
}

fn default_policy() -> UpdatePolicy {
    UpdatePolicy {
        check_on_open: true,
        last_checked_unix: 0,
        dismissed_version: None,
    }
}

fn make_manager(
    current: &str,
    pubkey: [u8; 32],
    transport: Arc<FakeTransport>,
    clock: Arc<FakeClock>,
    launcher: Arc<dyn InstallerLauncher>,
) -> UpdateManager {
    UpdateManager::with_deps(
        SemVer::parse_tag(current).unwrap(),
        pubkey,
        transport,
        clock,
        launcher,
    )
}

#[test]
fn refuses_tampered_exe() {
    let dir = TempDir::new("tampered");
    let (pair, pubkey) = gen_keypair();
    let genuine = b"MZ-genuine-installer-payload".to_vec();
    let sig_b64 = sign_installer_b64(&pair, "0.5.1", &genuine);
    let mut tampered = genuine;
    tampered[10] ^= 0x80;

    let transport = Arc::new(FakeTransport::default());
    transport.push(
        LATEST_RELEASE_URL,
        ok_response(
            release_json("0.5.1", tampered.len() as u64, sig_b64.len() as u64, true).into_bytes(),
        ),
    );
    transport.push(
        "https://github.com/EphremTil17/synk/releases/download/v0.5.1/Synk-0.5.1-setup.exe.sig",
        ok_response(sig_b64.into_bytes()),
    );
    transport.push(
        "https://github.com/EphremTil17/synk/releases/download/v0.5.1/Synk-0.5.1-setup.exe",
        ok_response(tampered),
    );

    let launcher = Arc::new(RecordingLauncher::default());
    let mgr = make_manager(
        "0.5.0",
        pubkey,
        Arc::clone(&transport),
        Arc::new(FakeClock(AtomicU64::new(1_700_000_000))),
        Arc::clone(&launcher) as Arc<dyn InstallerLauncher>,
    );

    assert!(mgr
        .check_on_open_if_due(&dir.0, &default_policy(), |_| {})
        .unwrap());
    let rel = mgr.begin_install().unwrap().unwrap();
    let err = mgr
        .run_install(&dir.0, &rel, || {}, || panic!("must not exit"))
        .unwrap_err();
    assert!(err.contains("signature"), "{err}");
    assert!(launcher.launched.lock().unwrap().is_empty());
    assert_eq!(mgr.snapshot_view().unwrap().state, UpdateStatus::Failed);
    assert_eq!(fs::read_dir(updates_dir(&dir.0)).unwrap().count(), 0);
}

#[test]
fn refuses_valid_signature_for_different_file() {
    let dir = TempDir::new("diff-file");
    let (pair, pubkey) = gen_keypair();
    let exe_bytes = b"MZ-installer-a".to_vec();
    let sig_for_other = sign_installer_b64(&pair, "0.5.1", b"MZ-completely-different-file");

    let transport = Arc::new(FakeTransport::default());
    transport.push(
        LATEST_RELEASE_URL,
        ok_response(
            release_json(
                "0.5.1",
                exe_bytes.len() as u64,
                sig_for_other.len() as u64,
                true,
            )
            .into_bytes(),
        ),
    );
    transport.push(
        "https://github.com/EphremTil17/synk/releases/download/v0.5.1/Synk-0.5.1-setup.exe.sig",
        ok_response(sig_for_other.into_bytes()),
    );
    transport.push(
        "https://github.com/EphremTil17/synk/releases/download/v0.5.1/Synk-0.5.1-setup.exe",
        ok_response(exe_bytes),
    );

    let launcher = Arc::new(RecordingLauncher::default());
    let mgr = make_manager(
        "0.5.0",
        pubkey,
        transport,
        Arc::new(FakeClock(AtomicU64::new(1_700_000_000))),
        Arc::clone(&launcher) as Arc<dyn InstallerLauncher>,
    );

    assert!(mgr
        .check_on_open_if_due(&dir.0, &default_policy(), |_| {})
        .unwrap());
    let rel = mgr.begin_install().unwrap().unwrap();
    assert!(mgr.run_install(&dir.0, &rel, || {}, || {}).is_err());
    assert!(launcher.launched.lock().unwrap().is_empty());
}

#[test]
fn refuses_signature_from_wrong_ed25519_key() {
    let dir = TempDir::new("wrong-key");
    let (_trusted_pair, trusted_pub) = gen_keypair();
    let (attacker_pair, _attacker_pub) = gen_keypair();
    let exe_bytes = b"MZ-attacker-installer".to_vec();
    let wrong_sig = sign_installer_b64(&attacker_pair, "0.5.1", &exe_bytes);

    let transport = Arc::new(FakeTransport::default());
    transport.push(
        LATEST_RELEASE_URL,
        ok_response(
            release_json(
                "0.5.1",
                exe_bytes.len() as u64,
                wrong_sig.len() as u64,
                true,
            )
            .into_bytes(),
        ),
    );
    transport.push(
        "https://github.com/EphremTil17/synk/releases/download/v0.5.1/Synk-0.5.1-setup.exe.sig",
        ok_response(wrong_sig.into_bytes()),
    );
    transport.push(
        "https://github.com/EphremTil17/synk/releases/download/v0.5.1/Synk-0.5.1-setup.exe",
        ok_response(exe_bytes),
    );

    let launcher = Arc::new(RecordingLauncher::default());
    let mgr = make_manager(
        "0.5.0",
        trusted_pub,
        transport,
        Arc::new(FakeClock(AtomicU64::new(1_700_000_000))),
        Arc::clone(&launcher) as Arc<dyn InstallerLauncher>,
    );
    assert!(mgr
        .check_on_open_if_due(&dir.0, &default_policy(), |_| {})
        .unwrap());
    let rel = mgr.begin_install().unwrap().unwrap();
    assert!(mgr.run_install(&dir.0, &rel, || {}, || {}).is_err());
    assert!(launcher.launched.lock().unwrap().is_empty());
}

#[test]
fn refuses_downgrade_and_same_version() {
    let dir = TempDir::new("downgrade");
    let (_pair, pubkey) = gen_keypair();
    for tag in ["0.4.9", "0.5.0"] {
        let transport = Arc::new(FakeTransport::default());
        transport.push(
            LATEST_RELEASE_URL,
            ok_response(release_json(tag, 1024, 90, true).into_bytes()),
        );
        let mgr = make_manager(
            "0.5.0",
            pubkey,
            transport,
            Arc::new(FakeClock(AtomicU64::new(1_700_000_000))),
            Arc::new(RecordingLauncher::default()),
        );
        assert!(
            !mgr.check_on_open_if_due(&dir.0, &default_policy(), |_| {})
                .unwrap(),
            "must refuse version {tag}"
        );
        assert!(mgr.snapshot_view().is_none());
    }
}

#[test]
fn refuses_redirect_to_non_github_host_and_http_downgrade() {
    let dir = TempDir::new("redirect");
    let (pair, pubkey) = gen_keypair();
    let exe_bytes = b"MZ-setup".to_vec();
    let sig_b64 = sign_installer_b64(&pair, "0.5.1", &exe_bytes);

    for bad_location in [
        "https://evil.example/Synk-0.5.1-setup.exe",
        "http://github.com/EphremTil17/synk/Synk-0.5.1-setup.exe",
        "https://objects.githubusercontent.com.evil.com/blob",
    ] {
        let transport = Arc::new(FakeTransport::default());
        transport.push(
            LATEST_RELEASE_URL,
            ok_response(
                release_json("0.5.1", exe_bytes.len() as u64, sig_b64.len() as u64, true)
                    .into_bytes(),
            ),
        );
        transport.push(
            "https://github.com/EphremTil17/synk/releases/download/v0.5.1/Synk-0.5.1-setup.exe.sig",
            ok_response(sig_b64.as_bytes().to_vec()),
        );
        transport.push(
            "https://github.com/EphremTil17/synk/releases/download/v0.5.1/Synk-0.5.1-setup.exe",
            ScriptedResponse::Static {
                status: 302,
                location: Some(bad_location.to_owned()),
                content_length: None,
                body: Vec::new(),
            },
        );
        let launcher = Arc::new(RecordingLauncher::default());
        let mgr = make_manager(
            "0.5.0",
            pubkey,
            Arc::clone(&transport),
            Arc::new(FakeClock(AtomicU64::new(1_700_000_000))),
            Arc::clone(&launcher) as Arc<dyn InstallerLauncher>,
        );
        assert!(mgr
            .check_on_open_if_due(&dir.0, &default_policy(), |_| {})
            .unwrap());
        let rel = mgr.begin_install().unwrap().unwrap();
        let err = mgr.run_install(&dir.0, &rel, || {}, || {}).unwrap_err();
        assert!(
            err.contains("refused") || err.contains("host") || err.contains("HTTPS"),
            "{bad_location}: {err}"
        );
        assert!(launcher.launched.lock().unwrap().is_empty());
        // Must NOT have contacted the evil host.
        assert!(transport
            .requests()
            .iter()
            .all(|r| !r.url.contains("evil.example") && !r.url.starts_with("http://")));
    }
}

#[test]
fn refuses_oversized_download_by_content_length_and_streaming() {
    let dir = TempDir::new("oversized");
    let (_pair, pubkey) = gen_keypair();
    let json_over = release_json("0.5.1", MAX_INSTALLER_BYTES + 1, 88, true);
    let t_json = Arc::new(FakeTransport::default());
    t_json.push(LATEST_RELEASE_URL, ok_response(json_over.into_bytes()));
    let mgr_json = make_manager(
        "0.5.0",
        pubkey,
        t_json,
        Arc::new(FakeClock(AtomicU64::new(1_700_000_000))),
        Arc::new(RecordingLauncher::default()),
    );
    assert!(mgr_json
        .check_on_open_if_due(&dir.0, &default_policy(), |_| {})
        .is_err());

    // Stream exceeding MAX_INSTALLER_BYTES even without Content-Length header is aborted mid-stream.
    let exe_url = PinnedHttpsUrl::parse(
        "https://github.com/EphremTil17/synk/releases/download/v0.5.1/Synk-0.5.1-setup.exe",
    )
    .unwrap();
    let t_stream = Arc::new(FakeTransport::default());
    t_stream.push(
        &exe_url.to_string(),
        ScriptedResponse::RepeatedChunk {
            content_length: None,
            chunk: vec![0xAA; 1024 * 1024],
            repeats: 105, // 105 MiB > 100 MiB cap
        },
    );
    let mut sink = io::sink();
    let err = download_to_writer(
        t_stream.as_ref(),
        &exe_url,
        "Synk/0.5.0",
        None,
        MAX_INSTALLER_BYTES,
        None,
        &mut sink,
        |_, _| {},
    )
    .unwrap_err();
    assert!(err.contains("limit"), "{err}");
}

#[test]
fn refuses_truncated_download_content_length_and_asset_size() {
    let dir = TempDir::new("truncated");
    let (pair, pubkey) = gen_keypair();
    let full = vec![0x5Au8; 1024];
    let sig_b64 = sign_installer_b64(&pair, "0.5.1", &full);

    // Content-Length declares 1024 bytes, stream stops at 512.
    let t = Arc::new(FakeTransport::default());
    t.push(
        LATEST_RELEASE_URL,
        ok_response(release_json("0.5.1", 1024, sig_b64.len() as u64, true).into_bytes()),
    );
    t.push(
        "https://github.com/EphremTil17/synk/releases/download/v0.5.1/Synk-0.5.1-setup.exe.sig",
        ok_response(sig_b64.clone().into_bytes()),
    );
    t.push(
        "https://github.com/EphremTil17/synk/releases/download/v0.5.1/Synk-0.5.1-setup.exe",
        ScriptedResponse::Static {
            status: 200,
            location: None,
            content_length: Some(1024),
            body: full[..512].to_vec(),
        },
    );
    let launcher = Arc::new(RecordingLauncher::default());
    let mgr = make_manager(
        "0.5.0",
        pubkey,
        t,
        Arc::new(FakeClock(AtomicU64::new(1_700_000_000))),
        Arc::clone(&launcher) as Arc<dyn InstallerLauncher>,
    );
    assert!(mgr
        .check_on_open_if_due(&dir.0, &default_policy(), |_| {})
        .unwrap());
    let rel = mgr.begin_install().unwrap().unwrap();
    let err = mgr.run_install(&dir.0, &rel, || {}, || {}).unwrap_err();
    assert!(err.contains("truncated"), "{err}");
    assert!(launcher.launched.lock().unwrap().is_empty());

    // Chunked transfer (Content-Length absent) truncated below JSON asset.size is also refused.
    let t2 = Arc::new(FakeTransport::default());
    t2.push(
        LATEST_RELEASE_URL,
        ok_response(release_json("0.5.1", 1024, sig_b64.len() as u64, true).into_bytes()),
    );
    t2.push(
        "https://github.com/EphremTil17/synk/releases/download/v0.5.1/Synk-0.5.1-setup.exe.sig",
        ok_response(sig_b64.into_bytes()),
    );
    t2.push(
        "https://github.com/EphremTil17/synk/releases/download/v0.5.1/Synk-0.5.1-setup.exe",
        ScriptedResponse::Static {
            status: 200,
            location: None,
            content_length: None,
            body: full[..512].to_vec(),
        },
    );
    let mgr2 = make_manager(
        "0.5.0",
        pubkey,
        t2,
        Arc::new(FakeClock(AtomicU64::new(1_700_000_000))),
        Arc::new(RecordingLauncher::default()),
    );
    assert!(mgr2
        .check_on_open_if_due(&dir.0, &default_policy(), |_| {})
        .unwrap());
    let rel2 = mgr2.begin_install().unwrap().unwrap();
    let err2 = mgr2.run_install(&dir.0, &rel2, || {}, || {}).unwrap_err();
    assert!(err2.contains("truncated"), "{err2}");
}

#[test]
fn refuses_release_without_signature_asset() {
    let dir = TempDir::new("missing-sig");
    let (_pair, pubkey) = gen_keypair();
    let transport = Arc::new(FakeTransport::default());
    transport.push(
        LATEST_RELEASE_URL,
        ok_response(release_json("0.5.1", 1024, 90, false).into_bytes()),
    );
    let mgr = make_manager(
        "0.5.0",
        pubkey,
        transport,
        Arc::new(FakeClock(AtomicU64::new(1_700_000_000))),
        Arc::new(RecordingLauncher::default()),
    );
    let err = mgr
        .check_on_open_if_due(&dir.0, &default_policy(), |_| {})
        .unwrap_err();
    assert!(err.contains("signature asset"), "{err}");
    assert!(mgr.snapshot_view().is_none());
}

#[test]
fn refuses_malformed_json_and_draft_prerelease() {
    let dir = TempDir::new("bad-json");
    let (_pair, pubkey) = gen_keypair();
    for bad in [
        "{not json".to_owned(),
        r#"{"tag_name": "v0.5.1", "draft": true, "assets": []}"#.to_owned(),
        r#"{"tag_name": "v0.5.1", "prerelease": true, "assets": []}"#.to_owned(),
        r#"{"wrong": 123}"#.to_owned(),
    ] {
        let transport = Arc::new(FakeTransport::default());
        transport.push(LATEST_RELEASE_URL, ok_response(bad.into_bytes()));
        let mgr = make_manager(
            "0.5.0",
            pubkey,
            transport,
            Arc::new(FakeClock(AtomicU64::new(1_700_000_000))),
            Arc::new(RecordingLauncher::default()),
        );
        let res = mgr.check_on_open_if_due(&dir.0, &default_policy(), |_| {});
        assert!(!matches!(res, Ok(true)));
        assert!(mgr.snapshot_view().is_none());
    }
}

#[test]
fn file_lock_blocks_swap_and_catches_pre_lock_swap_before_launch() {
    let dir = TempDir::new("toctou");
    let (pair, pubkey) = gen_keypair();
    let genuine = b"MZ-verified-binary".to_vec();
    let sig_b64 = sign_installer_b64(&pair, "0.5.1", &genuine);

    // 1. Swapping the file on disk right before `open_lock_and_verify` fails verification on the
    // exact handle that would be launched.
    let transport = Arc::new(FakeTransport::default());
    transport.push(
        LATEST_RELEASE_URL,
        ok_response(
            release_json("0.5.1", genuine.len() as u64, sig_b64.len() as u64, true).into_bytes(),
        ),
    );
    transport.push(
        "https://github.com/EphremTil17/synk/releases/download/v0.5.1/Synk-0.5.1-setup.exe.sig",
        ok_response(sig_b64.clone().into_bytes()),
    );
    transport.push(
        "https://github.com/EphremTil17/synk/releases/download/v0.5.1/Synk-0.5.1-setup.exe",
        ok_response(genuine.clone()),
    );
    let launcher = Arc::new(RecordingLauncher::default());
    let mgr = make_manager(
        "0.5.0",
        pubkey,
        transport,
        Arc::new(FakeClock(AtomicU64::new(1_700_000_000))),
        Arc::clone(&launcher) as Arc<dyn InstallerLauncher>,
    );
    assert!(mgr
        .check_on_open_if_due(&dir.0, &default_policy(), |_| {})
        .unwrap());
    let rel = mgr.begin_install().unwrap().unwrap();
    let err = mgr
        .run_install_with_hook(
            &dir.0,
            &rel,
            || {},
            || panic!("must not exit"),
            |path| {
                fs::write(path, b"MZ-swapped-payload").unwrap();
            },
        )
        .unwrap_err();
    assert!(err.contains("signature"), "{err}");
    assert!(launcher.launched.lock().unwrap().is_empty());

    // 2. While `open_lock_and_verify` holds the lock, neither writes nor deletes/renames succeed.
    let udir = ensure_private_updates_dir(&dir.0).unwrap();
    let verified_path = udir.join("Synk-0.5.1-locked.setup.exe");
    fs::write(&verified_path, &genuine).unwrap();
    let sig = parse_signature_bytes(sig_b64.as_bytes()).unwrap();
    let locked = open_lock_and_verify(
        &udir,
        &verified_path,
        SemVer::parse_tag("0.5.1").unwrap(),
        &sig,
        &pubkey,
    )
    .unwrap();
    assert!(OpenOptions::new().write(true).open(&locked.path).is_err());
    assert!(fs::remove_file(&locked.path).is_err());
    assert!(fs::rename(&locked.path, udir.join("renamed.exe")).is_err());
    drop(locked);
    fs::remove_file(&verified_path).unwrap();
}

#[test]
fn verifies_and_launches_real_exe_on_path_with_spaces_and_non_ascii() {
    let base = TempDir::new("unicode-launch");
    let data_dir = base.0.join("Zoë Ångström & Synk").join("Local Data");
    fs::create_dir_all(&data_dir).unwrap();

    // Sign a harmless system executable (`whoami.exe`) and launch it with no args to prove
    // `CreateProcessW` works with FILE_SHARE_READ held across spaces and non-ASCII characters.
    let sys_root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let whoami = PathBuf::from(sys_root).join("System32").join("whoami.exe");
    let exe_bytes = fs::read(&whoami).unwrap();
    let (pair, pubkey) = gen_keypair();
    let sig =
        parse_signature_bytes(sign_installer_b64(&pair, "0.5.1", &exe_bytes).as_bytes()).unwrap();

    let udir = ensure_private_updates_dir(&data_dir).unwrap();
    let staged = udir.join("Synk-0.5.1-test.setup.exe");
    fs::write(&staged, &exe_bytes).unwrap();
    let locked = open_lock_and_verify(
        &udir,
        &staged,
        SemVer::parse_tag("0.5.1").unwrap(),
        &sig,
        &pubkey,
    )
    .unwrap();
    assert!(locked.path.to_string_lossy().contains("Zoë Ångström"));
    let pid = spawn_locked_executable(locked, &[]).expect("CreateProcessW on non-ASCII path");
    assert!(pid > 0);
}

#[test]
fn makes_zero_requests_when_switch_off_or_window_never_opened() {
    let dir = TempDir::new("gating");
    let (_pair, pubkey) = gen_keypair();
    let transport = Arc::new(FakeTransport::default());
    let mgr = make_manager(
        "0.5.0",
        pubkey,
        Arc::clone(&transport),
        Arc::new(FakeClock(AtomicU64::new(1_700_000_000))),
        Arc::new(RecordingLauncher::default()),
    );

    // Switch off -> 0 requests even when window opens.
    let off = UpdatePolicy {
        check_on_open: false,
        last_checked_unix: 0,
        dismissed_version: None,
    };
    assert!(!mgr.check_on_open_if_due(&dir.0, &off, |_| {}).unwrap());
    assert!(transport.requests().is_empty());

    // Window never opened (DaemonState::with_dirs only, e.g. --minimized / tray-only) -> 0 requests.
    let state = crate::daemon::DaemonState::with_dirs(dir.0.join("d"), dir.0.join("s")).unwrap();
    assert!(state.snapshot().update.is_none());
    assert!(state.snapshot().config.updates.is_some());
    assert!(state.snapshot().config.updates.unwrap().check_on_open);
}

#[test]
fn makes_at_most_one_request_per_24_hours_with_injected_clock() {
    let dir = TempDir::new("throttle");
    let (_pair, pubkey) = gen_keypair();
    let transport = Arc::new(FakeTransport::default());
    transport.push(
        LATEST_RELEASE_URL,
        ok_response(release_json("0.5.1", 1024, 90, true).into_bytes()),
    );
    transport.push(
        LATEST_RELEASE_URL,
        ok_response(release_json("0.5.2", 1024, 90, true).into_bytes()),
    );

    let clock = Arc::new(FakeClock(AtomicU64::new(1_700_000_000)));
    let mgr = make_manager(
        "0.5.0",
        pubkey,
        Arc::clone(&transport),
        Arc::clone(&clock),
        Arc::new(RecordingLauncher::default()),
    );

    let mut policy = default_policy();
    let check_once = |mgr: &UpdateManager, policy: &mut UpdatePolicy| -> Result<bool, String> {
        let mut updated_ts = None;
        let snapshot = policy.clone();
        let changed = mgr.check_on_open_if_due(&dir.0, &snapshot, |ts| updated_ts = Some(ts))?;
        if let Some(ts) = updated_ts {
            policy.last_checked_unix = ts;
        }
        Ok(changed)
    };
    // 1st open -> 1 request.
    assert!(check_once(&mgr, &mut policy).unwrap());
    assert_eq!(transport.requests().len(), 1);

    // 12 hours later -> 0 new requests.
    clock.0.store(1_700_000_000 + 43_200, Ordering::Relaxed);
    assert!(!check_once(&mgr, &mut policy).unwrap());
    assert_eq!(transport.requests().len(), 1);

    // 23h59m59s later -> still 0 new requests.
    clock
        .0
        .store(1_700_000_000 + CHECK_INTERVAL_SECS - 1, Ordering::Relaxed);
    assert!(!check_once(&mgr, &mut policy).unwrap());
    assert_eq!(transport.requests().len(), 1);

    // Exactly 24h later -> 2nd request runs.
    clock
        .0
        .store(1_700_000_000 + CHECK_INTERVAL_SECS, Ordering::Relaxed);
    assert!(check_once(&mgr, &mut policy).unwrap());
    assert_eq!(transport.requests().len(), 2);
    assert_eq!(mgr.snapshot_view().unwrap().version, "0.5.2");
}

#[test]
fn sends_only_generic_user_agent_without_identifiers() {
    let dir = TempDir::new("user-agent");
    let (pair, pubkey) = gen_keypair();
    let exe_bytes = b"MZ-setup".to_vec();
    let sig_b64 = sign_installer_b64(&pair, "0.5.1", &exe_bytes);

    let transport = Arc::new(FakeTransport::default());
    transport.push(
        LATEST_RELEASE_URL,
        ok_response(
            release_json("0.5.1", exe_bytes.len() as u64, sig_b64.len() as u64, true).into_bytes(),
        ),
    );
    transport.push(
        "https://github.com/EphremTil17/synk/releases/download/v0.5.1/Synk-0.5.1-setup.exe.sig",
        ok_response(sig_b64.into_bytes()),
    );
    transport.push(
        "https://github.com/EphremTil17/synk/releases/download/v0.5.1/Synk-0.5.1-setup.exe",
        ok_response(exe_bytes),
    );

    let mgr = make_manager(
        "0.5.0",
        pubkey,
        Arc::clone(&transport),
        Arc::new(FakeClock(AtomicU64::new(1_700_000_000))),
        Arc::new(RecordingLauncher::default()),
    );
    assert!(mgr
        .check_on_open_if_due(&dir.0, &default_policy(), |_| {})
        .unwrap());
    let rel = mgr.begin_install().unwrap().unwrap();
    mgr.run_install(&dir.0, &rel, || {}, || {}).unwrap();

    let reqs = transport.requests();
    assert_eq!(reqs.len(), 3);
    assert_eq!(
        reqs[0].accept.as_deref(),
        Some("application/vnd.github+json")
    );
    for req in reqs {
        assert_eq!(req.user_agent, "Synk/0.5.0");
    }
}

#[test]
fn dismissed_version_stays_hidden_across_restarts_until_newer_version() {
    let dir = TempDir::new("dismiss-persist");
    let data = dir.0.join("data");
    let downloads = dir.0.join("downloads");
    let (_pair, pubkey) = gen_keypair();

    let state = crate::daemon::DaemonState::with_dirs(data.clone(), downloads.clone()).unwrap();
    let transport = Arc::new(FakeTransport::default());
    transport.push(
        LATEST_RELEASE_URL,
        ok_response(release_json("0.5.1", 1024, 90, true).into_bytes()),
    );
    transport.push(
        LATEST_RELEASE_URL,
        ok_response(release_json("0.5.1", 1024, 90, true).into_bytes()),
    );
    transport.push(
        LATEST_RELEASE_URL,
        ok_response(release_json("0.5.2", 1024, 90, true).into_bytes()),
    );

    let clock = Arc::new(FakeClock(AtomicU64::new(1_700_000_000)));
    let mgr = make_manager(
        "0.5.0",
        pubkey,
        Arc::clone(&transport),
        Arc::clone(&clock),
        Arc::new(RecordingLauncher::default()),
    );

    // Window opens -> finds 0.5.1 -> user clicks Later ("0.5.1").
    state.check_update_with(&mgr).expect("check succeeds");
    assert_eq!(mgr.snapshot_view().unwrap().version, "0.5.1");
    state.dismiss_update_with(&mgr, "0.5.1").unwrap();
    assert!(mgr.snapshot_view().is_none());

    // Restart next day -> same 0.5.1 stays hidden.
    drop(state);
    let restarted = crate::daemon::DaemonState::with_dirs(data, downloads).unwrap();
    clock
        .0
        .store(1_700_000_000 + CHECK_INTERVAL_SECS, Ordering::Relaxed);
    let mgr2 = make_manager(
        "0.5.0",
        pubkey,
        Arc::clone(&transport),
        Arc::clone(&clock),
        Arc::new(RecordingLauncher::default()),
    );
    restarted.check_update_with(&mgr2).unwrap();
    assert!(mgr2.snapshot_view().is_none(), "0.5.1 must stay dismissed");

    // Next day, 0.5.2 arrives -> banner surfaces again.
    clock
        .0
        .store(1_700_000_000 + CHECK_INTERVAL_SECS * 2, Ordering::Relaxed);
    restarted.check_update_with(&mgr2).unwrap();
    assert_eq!(mgr2.snapshot_view().unwrap().version, "0.5.2");
}

#[test]
fn committed_test_key_verifies_valid_upgrade_and_launches_via_seam() {
    // AC-1 / UPD-4: an installer signed with the committed test key for 0.5.1 verifies on an app
    // running 0.5.0 and proceeds through the launch seam.
    let dir = TempDir::new("ac1-valid");
    let pem = include_str!("../../tests/test-update-key.pem");
    let b64: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
    let pkcs8 = verify::decode_base64(&b64).unwrap();
    let pair = Ed25519KeyPair::from_pkcs8_maybe_unchecked(&pkcs8).unwrap();
    let test_pub: [u8; 32] = pair.public_key().as_ref().try_into().unwrap();
    let installer = b"MZ-valid-0.5.1-setup-bytes".to_vec();
    let sig_b64 = sign_installer_b64(&pair, "0.5.1", &installer);

    let transport = Arc::new(FakeTransport::default());
    transport.push(
        LATEST_RELEASE_URL,
        ok_response(
            release_json("0.5.1", installer.len() as u64, sig_b64.len() as u64, true).into_bytes(),
        ),
    );
    transport.push(
        "https://github.com/EphremTil17/synk/releases/download/v0.5.1/Synk-0.5.1-setup.exe.sig",
        ok_response(sig_b64.into_bytes()),
    );
    transport.push(
        "https://github.com/EphremTil17/synk/releases/download/v0.5.1/Synk-0.5.1-setup.exe",
        ok_response(installer),
    );

    let launcher = Arc::new(RecordingLauncher::default());
    let mgr = make_manager(
        "0.5.0",
        test_pub,
        transport,
        Arc::new(FakeClock(AtomicU64::new(1_700_000_000))),
        Arc::clone(&launcher) as Arc<dyn InstallerLauncher>,
    );
    assert!(mgr
        .check_on_open_if_due(&dir.0, &default_policy(), |_| {})
        .unwrap());
    let rel = mgr.begin_install().unwrap().unwrap();
    let exited = AtomicBool::new(false);
    mgr.run_install(
        &dir.0,
        &rel,
        || {},
        || exited.store(true, Ordering::Release),
    )
    .unwrap();
    assert_eq!(launcher.launched.lock().unwrap().len(), 1);
    assert!(exited.load(Ordering::Acquire));
}

#[test]
fn newer_check_result_preserves_install_started_during_lookup() {
    let dir = TempDir::new("install-during-check");
    for status in [UpdateStatus::Downloading, UpdateStatus::Ready] {
        let transport = Arc::new(FakeTransport::default());
        for version in ["0.5.1", "0.5.2"] {
            transport.push(
                LATEST_RELEASE_URL,
                ok_response(release_json(version, 1024, 90, true).into_bytes()),
            );
        }
        let mgr = make_manager(
            "0.5.0",
            [0; 32],
            transport,
            Arc::new(FakeClock(AtomicU64::new(1_700_000_000))),
            Arc::new(RecordingLauncher::default()),
        );
        assert!(mgr
            .check_on_open_if_due(&dir.0, &default_policy(), |_| {})
            .unwrap());

        // The user starts installing between fetching and applying the new release.
        let changed = mgr
            .check_on_open_if_due(&dir.0, &default_policy(), |_| {
                mgr.begin_install().unwrap().unwrap();
                if status == UpdateStatus::Ready {
                    lock(&mgr.state).as_mut().unwrap().status = UpdateStatus::Ready;
                }
            })
            .unwrap();
        assert!(!changed);
        let view = mgr.snapshot_view().unwrap();
        assert_eq!(view.version, "0.5.1");
        assert_eq!(view.state, status);
        assert!(mgr.begin_install().unwrap().is_none());
    }
}

#[test]
fn ready_update_cannot_be_restarted_or_dismissed_mid_handoff() {
    struct LateSlotLauncher {
        slot: Mutex<Option<Arc<UpdateManager>>>,
        verified: AtomicBool,
    }
    impl InstallerLauncher for LateSlotLauncher {
        fn launch_verified(&self, _installer: LockedVerifiedInstaller) -> Result<(), String> {
            let mgr = self.slot.lock().unwrap().as_ref().unwrap().clone();
            assert_eq!(mgr.snapshot_view().unwrap().state, UpdateStatus::Ready);
            assert!(
                mgr.begin_install().unwrap().is_none(),
                "Ready update must not restart a second install"
            );
            assert!(
                mgr.dismiss("0.5.1").is_err(),
                "Ready update must not be dismissed mid-handoff"
            );
            self.verified.store(true, Ordering::Release);
            Ok(())
        }
    }

    let dir = TempDir::new("ready-lock");
    let (pair, pubkey) = gen_keypair();
    let exe_bytes = b"MZ-ready".to_vec();
    let sig_b64 = sign_installer_b64(&pair, "0.5.1", &exe_bytes);
    let transport = Arc::new(FakeTransport::default());
    transport.push(
        LATEST_RELEASE_URL,
        ok_response(
            release_json("0.5.1", exe_bytes.len() as u64, sig_b64.len() as u64, true).into_bytes(),
        ),
    );
    transport.push(
        "https://github.com/EphremTil17/synk/releases/download/v0.5.1/Synk-0.5.1-setup.exe.sig",
        ok_response(sig_b64.into_bytes()),
    );
    transport.push(
        "https://github.com/EphremTil17/synk/releases/download/v0.5.1/Synk-0.5.1-setup.exe",
        ok_response(exe_bytes),
    );

    let slot_launcher = Arc::new(LateSlotLauncher {
        slot: Mutex::new(None),
        verified: AtomicBool::new(false),
    });
    let mgr = Arc::new(make_manager(
        "0.5.0",
        pubkey,
        transport,
        Arc::new(FakeClock(AtomicU64::new(1_700_000_000))),
        Arc::clone(&slot_launcher) as Arc<dyn InstallerLauncher>,
    ));
    *slot_launcher.slot.lock().unwrap() = Some(Arc::clone(&mgr));
    assert!(mgr
        .check_on_open_if_due(&dir.0, &default_policy(), |_| {})
        .unwrap());
    let rel = mgr.begin_install().unwrap().unwrap();
    mgr.run_install(&dir.0, &rel, || {}, || {}).unwrap();
    assert!(slot_launcher.verified.load(Ordering::Acquire));
}

#[test]
fn dismissing_lower_version_does_not_downgrade_persisted_dismissed_version() {
    let dir = TempDir::new("dismiss-monotonic");
    let data = dir.0.join("data");
    let downloads = dir.0.join("downloads");
    let (_pair, pubkey) = gen_keypair();

    let state = crate::daemon::DaemonState::with_dirs(data.clone(), downloads.clone()).unwrap();
    let transport = Arc::new(FakeTransport::default());
    transport.push(
        LATEST_RELEASE_URL,
        ok_response(release_json("0.6.0", 1024, 90, true).into_bytes()),
    );
    transport.push(
        LATEST_RELEASE_URL,
        ok_response(release_json("0.6.0", 1024, 90, true).into_bytes()),
    );
    let clock = Arc::new(FakeClock(AtomicU64::new(1_700_000_000)));
    let mgr = make_manager(
        "0.5.0",
        pubkey,
        Arc::clone(&transport),
        Arc::clone(&clock),
        Arc::new(RecordingLauncher::default()),
    );
    state.check_update_with(&mgr).unwrap();
    state.dismiss_update_with(&mgr, "0.6.0").unwrap();

    // A stale/lower dismissal must not overwrite `0.6.0` in windows.toml.
    state.dismiss_update_with(&mgr, "0.5.1").unwrap();
    drop(state);

    let reloaded = crate::daemon::DaemonState::with_dirs(data, downloads).unwrap();
    clock
        .0
        .store(1_700_000_000 + CHECK_INTERVAL_SECS, Ordering::Relaxed);
    let mgr2 = make_manager(
        "0.5.0",
        pubkey,
        transport,
        clock,
        Arc::new(RecordingLauncher::default()),
    );
    reloaded.check_update_with(&mgr2).unwrap();
    assert!(
        mgr2.snapshot_view().is_none(),
        "0.6.0 must remain dismissed after stale 0.5.1 dismiss"
    );
}

#[test]
fn sweep_updates_dir_cleans_stale_files() {
    let dir = TempDir::new("sweep");
    let udir = ensure_private_updates_dir(&dir.0).unwrap();
    let old = udir.join("Synk-0.5.0-deadbeef.setup.exe");
    fs::write(&old, b"stale").unwrap();
    assert!(old.exists());
    sweep_updates_dir(&udir);
    assert!(!old.exists());
}

#[test]
fn rollback_attack_repackaged_old_installer_under_newer_tag_is_refused() {
    // AC-2 / UPD-1: an attacker with release write access republishes 0.5.0's genuine installer
    // and its valid 0.5.0 signature under tag v0.5.1. Because the old verifier checked raw exe
    // bytes only (not the version), it accepted this; the v1 message format must refuse it.
    let dir = TempDir::new("rollback");
    let (pair, pubkey) = gen_keypair();
    let old_installer = b"MZ-genuine-0.5.0-installer-bytes".to_vec();
    let digest = ring::digest::digest(&ring::digest::SHA256, &old_installer);
    let sha_hex = hex_bytes(digest.as_ref());
    let old_msg = format!("synk-update-v1\n0.5.0\n{sha_hex}\n");
    let old_sig_v1 = format!(
        "{}\n",
        encode_base64(pair.sign(old_msg.as_bytes()).as_ref())
    );
    let old_sig_raw = format!("{}\n", encode_base64(pair.sign(&old_installer).as_ref()));

    // Both a legacy raw-bytes sig AND a valid v1 sig for 0.5.0 must be refused under tag v0.5.1.
    for (label, sig_b64) in [("v1-for-0.5.0", old_sig_v1), ("raw-bytes", old_sig_raw)] {
        let transport = Arc::new(FakeTransport::default());
        transport.push(
            LATEST_RELEASE_URL,
            ok_response(
                release_json(
                    "0.5.1",
                    old_installer.len() as u64,
                    sig_b64.len() as u64,
                    true,
                )
                .into_bytes(),
            ),
        );
        transport.push(
            "https://github.com/EphremTil17/synk/releases/download/v0.5.1/Synk-0.5.1-setup.exe.sig",
            ok_response(sig_b64.into_bytes()),
        );
        transport.push(
            "https://github.com/EphremTil17/synk/releases/download/v0.5.1/Synk-0.5.1-setup.exe",
            ok_response(old_installer.clone()),
        );

        let launcher = Arc::new(RecordingLauncher::default());
        let mgr = make_manager(
            "0.5.0",
            pubkey,
            transport,
            Arc::new(FakeClock(AtomicU64::new(1_700_000_000))),
            Arc::clone(&launcher) as Arc<dyn InstallerLauncher>,
        );
        assert!(mgr
            .check_on_open_if_due(&dir.0, &default_policy(), |_| {})
            .unwrap());
        let rel = mgr.begin_install().unwrap().unwrap();
        let err = mgr
            .run_install(&dir.0, &rel, || {}, || panic!("must not exit ({label})"))
            .expect_err(&format!("rollback attack ({label}) must be refused"));
        assert!(err.contains("signature"), "{label}: {err}");
        assert!(launcher.launched.lock().unwrap().is_empty(), "{label}");
        assert_eq!(mgr.snapshot_view().unwrap().state, UpdateStatus::Failed);
        assert_eq!(fs::read_dir(updates_dir(&dir.0)).unwrap().count(), 0);
    }
}

#[test]
fn rejects_trailing_space_and_malformed_version_tags_strictly() {
    // AC-4: strictly formatted SemVer only; spaces, prereleases, leading zeros are refused.
    for bad in ["0.5.0-rc1", "00.5.1", "0.5.1 ", " 0.5.1", "v0.5.1 "] {
        assert!(
            SemVer::parse_tag(bad).is_err(),
            "must refuse non-exact version {bad:?}"
        );
    }
}

#[test]
fn run_install_refuses_non_upgrade_or_unoffered_version_even_with_valid_signature() {
    // AC-4 / Decision UPD-1: run_install itself enforces strictly newer version and offered match.
    let dir = TempDir::new("version-guard");
    let (pair, pubkey) = gen_keypair();
    let exe_bytes = b"MZ-setup-bytes".to_vec();

    for (running, target) in [("0.5.0", "0.5.0"), ("0.5.0", "0.4.9"), ("0.5.0", "0.5.2")] {
        let sig_b64 = sign_installer_b64(&pair, target, &exe_bytes);
        let transport = Arc::new(FakeTransport::default());
        transport.push(
            LATEST_RELEASE_URL,
            ok_response(
                release_json("0.5.1", exe_bytes.len() as u64, sig_b64.len() as u64, true)
                    .into_bytes(),
            ),
        );
        let launcher = Arc::new(RecordingLauncher::default());
        let mgr = make_manager(
            running,
            pubkey,
            transport,
            Arc::new(FakeClock(AtomicU64::new(1_700_000_000))),
            Arc::clone(&launcher) as Arc<dyn InstallerLauncher>,
        );
        assert!(mgr
            .check_on_open_if_due(&dir.0, &default_policy(), |_| {})
            .unwrap());
        let mut fake_rel = mgr.begin_install().unwrap().unwrap();
        fake_rel.version = SemVer::parse_tag(target).unwrap();
        let err = mgr
            .run_install(&dir.0, &fake_rel, || {}, || panic!("must not exit"))
            .unwrap_err();
        assert!(err.contains("refused update"), "{target}: {err}");
        assert!(launcher.launched.lock().unwrap().is_empty());
    }
}

#[test]
fn parse_signature_rejects_raw_64_non_base64_and_bad_lengths() {
    // AC-3: .sig is strictly one-line padded base64 (never 64 raw non-base64 bytes).
    let raw_non_b64 = vec![b'!'; 64];
    assert!(
        parse_signature_bytes(&raw_non_b64).is_err(),
        "64 raw non-base64 bytes must be refused"
    );
    assert!(parse_signature_bytes(b"").is_err());
    assert!(parse_signature_bytes(b"short").is_err());
    assert!(parse_signature_bytes(format!("{}\n", "A".repeat(120)).as_bytes()).is_err());
}

#[test]
fn failed_handoff_and_restarted_synk_show_failed_update_state() {
    // AC-16 / UPD-5:
    // (a) When the launch seam reports failure, Synk stays open, deletes the installer, and shows `failed`.
    struct FailingLauncher;
    impl InstallerLauncher for FailingLauncher {
        fn launch_verified(&self, _installer: LockedVerifiedInstaller) -> Result<(), String> {
            Err("CreateProcessW failed: simulated installer failure".to_owned())
        }
    }

    let dir = TempDir::new("upd5-failed-handoff");
    let (pair, pubkey) = gen_keypair();
    let installer = b"MZ-valid-0.5.1-setup".to_vec();
    let sig_b64 = sign_installer_b64(&pair, "0.5.1", &installer);

    let transport = Arc::new(FakeTransport::default());
    transport.push(
        LATEST_RELEASE_URL,
        ok_response(
            release_json("0.5.1", installer.len() as u64, sig_b64.len() as u64, true).into_bytes(),
        ),
    );
    transport.push(
        "https://github.com/EphremTil17/synk/releases/download/v0.5.1/Synk-0.5.1-setup.exe.sig",
        ok_response(sig_b64.clone().into_bytes()),
    );
    transport.push(
        "https://github.com/EphremTil17/synk/releases/download/v0.5.1/Synk-0.5.1-setup.exe",
        ok_response(installer.clone()),
    );

    let mgr = make_manager(
        "0.5.0",
        pubkey,
        transport,
        Arc::new(FakeClock(AtomicU64::new(1_700_000_000))),
        Arc::new(FailingLauncher),
    );
    assert!(mgr
        .check_on_open_if_due(&dir.0, &default_policy(), |_| {})
        .unwrap());
    let rel = mgr.begin_install().unwrap().unwrap();
    let exited = AtomicBool::new(false);
    let err = mgr
        .run_install(
            &dir.0,
            &rel,
            || {},
            || exited.store(true, Ordering::Release),
        )
        .unwrap_err();
    assert!(err.contains("simulated installer failure"), "{err}");
    assert!(
        !exited.load(Ordering::Acquire),
        "must not exit when launch fails"
    );
    assert_eq!(mgr.snapshot_view().unwrap().state, UpdateStatus::Failed);
    assert_eq!(fs::read_dir(updates_dir(&dir.0)).unwrap().count(), 0);

    // (b) When the launch seam succeeded (Synk exited), and the silent installer later fails and
    // restarts the previous Synk with `--update-failed=0.5.1`, the restarted Synk restores `failed`.
    let t2 = Arc::new(FakeTransport::default());
    t2.push(
        LATEST_RELEASE_URL,
        ok_response(
            release_json("0.5.1", installer.len() as u64, sig_b64.len() as u64, true).into_bytes(),
        ),
    );
    t2.push(
        "https://github.com/EphremTil17/synk/releases/download/v0.5.1/Synk-0.5.1-setup.exe.sig",
        ok_response(sig_b64.into_bytes()),
    );
    t2.push(
        "https://github.com/EphremTil17/synk/releases/download/v0.5.1/Synk-0.5.1-setup.exe",
        ok_response(installer),
    );
    let mgr_before = make_manager(
        "0.5.0",
        pubkey,
        t2,
        Arc::new(FakeClock(AtomicU64::new(1_700_000_000))),
        Arc::new(RecordingLauncher::default()),
    );
    assert!(mgr_before
        .check_on_open_if_due(&dir.0, &default_policy(), |_| {})
        .unwrap());
    let rel2 = mgr_before.begin_install().unwrap().unwrap();
    mgr_before.run_install(&dir.0, &rel2, || {}, || {}).unwrap();

    // Simulate previous Synk restarting with `--update-failed=0.5.1`.
    let mgr_restarted = make_manager(
        "0.5.0",
        pubkey,
        Arc::new(FakeTransport::default()),
        Arc::new(FakeClock(AtomicU64::new(1_700_000_010))),
        Arc::new(RecordingLauncher::default()),
    );
    mgr_restarted.restore_failed_handoff(&dir.0, Some("0.5.1"));
    let view = mgr_restarted
        .snapshot_view()
        .expect("restarted Synk must show failed update banner");
    assert_eq!(view.version, "0.5.1");
    assert_eq!(view.state, UpdateStatus::Failed);
    assert!(
        mgr_restarted.begin_install().unwrap().is_some(),
        "Try again must be able to re-attempt the failed release"
    );

    // Non-upgrade failed version (e.g. equal to running version) must be ignored.
    let mgr_same = make_manager(
        "0.5.1",
        pubkey,
        Arc::new(FakeTransport::default()),
        Arc::new(FakeClock(AtomicU64::new(1_700_000_020))),
        Arc::new(RecordingLauncher::default()),
    );
    mgr_same.restore_failed_handoff(&dir.0, Some("0.5.1"));
    assert!(mgr_same.snapshot_view().is_none());
}

#[test]
fn download_verify_launch_refuses_not_newer_even_when_offered_state_matches() {
    // AC-25 (M3): pre-seed offered state with version == current_version so offered_matches is
    // true and ONLY the `release.version <= self.current_version` guard stops the launch.
    let dir = TempDir::new("ac25-m3");
    let (pair, pubkey) = gen_keypair();
    let exe_bytes = b"MZ-same-version-installer".to_vec();
    let sig_b64 = sign_installer_b64(&pair, "0.5.0", &exe_bytes);

    let transport = Arc::new(FakeTransport::default());
    transport.push(
        "https://github.com/EphremTil17/synk/releases/download/v0.5.0/Synk-0.5.0-setup.exe.sig",
        ok_response(sig_b64.clone().into_bytes()),
    );
    transport.push(
        "https://github.com/EphremTil17/synk/releases/download/v0.5.0/Synk-0.5.0-setup.exe",
        ok_response(exe_bytes.clone()),
    );

    let launcher = Arc::new(RecordingLauncher::default());
    let mgr = make_manager(
        "0.5.0",
        pubkey,
        transport,
        Arc::new(FakeClock(AtomicU64::new(1_700_000_000))),
        Arc::clone(&launcher) as Arc<dyn InstallerLauncher>,
    );
    let same_rel = VerifiedRelease {
        version: SemVer::parse_tag("0.5.0").unwrap(),
        notes: String::new(),
        installer_url: PinnedHttpsUrl::parse(
            "https://github.com/EphremTil17/synk/releases/download/v0.5.0/Synk-0.5.0-setup.exe",
        )
        .unwrap(),
        installer_size: exe_bytes.len() as u64,
        signature_url: PinnedHttpsUrl::parse(
            "https://github.com/EphremTil17/synk/releases/download/v0.5.0/Synk-0.5.0-setup.exe.sig",
        )
        .unwrap(),
        signature_size: sig_b64.len() as u64,
    };
    *lock(&mgr.state) = Some(ActiveUpdate {
        version: same_rel.version,
        notes: String::new(),
        release: Some(same_rel.clone()),
        status: UpdateStatus::Downloading,
        progress: 0.0,
    });

    let err = mgr
        .run_install(&dir.0, &same_rel, || {}, || panic!("must not exit"))
        .expect_err("not-newer guard must refuse equal version even when offered state matches");
    assert!(err.contains("not newer"), "{err}");
    assert!(launcher.launched.lock().unwrap().is_empty());
}

#[test]
fn restore_failed_handoff_ignores_non_upgrade_even_with_valid_pending_file() {
    // AC-25 (M11): write a fresh, valid pending-install.json for 0.5.1 so ONLY the
    // `release.version > self.current_version` guard prevents restoring it on a 0.5.1 app.
    let dir = TempDir::new("ac25-m11");
    let (_pair, pubkey) = gen_keypair();
    let udir = ensure_private_updates_dir(&dir.0).unwrap();
    let pending = PendingInstall {
        version: "0.5.1".to_owned(),
        notes: "release notes".to_owned(),
        installer_url:
            "https://github.com/EphremTil17/synk/releases/download/v0.5.1/Synk-0.5.1-setup.exe"
                .to_owned(),
        installer_size: 1024,
        signature_url:
            "https://github.com/EphremTil17/synk/releases/download/v0.5.1/Synk-0.5.1-setup.exe.sig"
                .to_owned(),
        signature_size: 89,
    };
    let pending_path = udir.join(PENDING_INSTALL_FILE);
    fs::write(&pending_path, serde_json::to_vec(&pending).unwrap()).unwrap();

    let mgr_same = make_manager(
        "0.5.1",
        pubkey,
        Arc::new(FakeTransport::default()),
        Arc::new(FakeClock(AtomicU64::new(1_700_000_020))),
        Arc::new(RecordingLauncher::default()),
    );
    mgr_same.restore_failed_handoff(&dir.0, Some("0.5.1"));
    assert!(
        mgr_same.snapshot_view().is_none(),
        "must not restore failed handoff when pending version equals running version"
    );
    assert!(!pending_path.exists(), "stale pending file must be deleted");
}

#[test]
fn startup_sweeps_leftover_installer_sig_and_pending_even_when_checks_are_off() {
    // AC-29 (LOW-5): after a successful hand-off, leftover files in updates/ are deleted at next
    // start even if check_on_open is false (no check ever runs).
    let dir = TempDir::new("ac29-sweep");
    let udir = ensure_private_updates_dir(&dir.0).unwrap();
    let exe = udir.join("Synk-0.5.1-deadbeef.setup.exe");
    let sig = udir.join("Synk-0.5.1-deadbeef.setup.exe.sig");
    let pending = udir.join(PENDING_INSTALL_FILE);
    fs::write(&exe, b"MZ-leftover").unwrap();
    fs::write(&sig, b"AAAA").unwrap();
    fs::write(&pending, b"{}").unwrap();

    let _mgr = UpdateManager::production(&dir.0, None);
    assert!(!exe.exists(), "leftover installer must be swept at startup");
    assert!(!sig.exists(), "leftover signature must be swept at startup");
    assert!(
        !pending.exists(),
        "leftover pending-install.json must be swept at startup"
    );
}

#[test]
fn production_wires_failed_handoff_restore_and_sweeps_leftovers() {
    // AC-25 (M10): production() itself restores `--update-failed` from pending-install.json and
    // sweeps leftover downloaded files.
    let dir = TempDir::new("ac25-m10");
    let udir = ensure_private_updates_dir(&dir.0).unwrap();
    let pending = PendingInstall {
        version: "99.0.0".to_owned(),
        notes: "newer release".to_owned(),
        installer_url:
            "https://github.com/EphremTil17/synk/releases/download/v99.0.0/Synk-99.0.0-setup.exe"
                .to_owned(),
        installer_size: 1024,
        signature_url:
            "https://github.com/EphremTil17/synk/releases/download/v99.0.0/Synk-99.0.0-setup.exe.sig"
                .to_owned(),
        signature_size: 89,
    };
    fs::write(
        udir.join(PENDING_INSTALL_FILE),
        serde_json::to_vec(&pending).unwrap(),
    )
    .unwrap();
    let leftover = udir.join("Synk-99.0.0-abcd1234.setup.exe");
    fs::write(&leftover, b"MZ-leftover").unwrap();

    let mgr = UpdateManager::production(&dir.0, Some("99.0.0"));
    let view = mgr
        .snapshot_view()
        .expect("production() must wire --update-failed into restore_failed_handoff");
    assert_eq!(view.version, "99.0.0");
    assert_eq!(view.state, UpdateStatus::Failed);
    assert!(mgr.begin_install().unwrap().is_some());
    assert!(!leftover.exists(), "leftover installer must be swept");
}

#[test]
fn failed_check_does_not_spend_the_day_and_retries_at_most_every_15_minutes() {
    // AC-33 (ENVIRONMENT-2): no network, captive portal HTML, and TLS errors must not record
    // last_checked_unix; retries are allowed only after 15 min (injected clock); a subsequent
    // success records `now` and engages the 24 h cooldown.
    let dir = TempDir::new("ac33-retry");
    let (_pair, pubkey) = gen_keypair();
    let transport = Arc::new(FakeTransport::default());
    transport.push(
        LATEST_RELEASE_URL,
        ScriptedResponse::Error("no network after wake: resolve failed".to_owned()),
    );
    transport.push(
        LATEST_RELEASE_URL,
        ok_response(b"<html><body>Captive portal login</body></html>".to_vec()),
    );
    transport.push(
        LATEST_RELEASE_URL,
        ScriptedResponse::Error("TLS handshake failed: certificate not yet valid".to_owned()),
    );
    transport.push(
        LATEST_RELEASE_URL,
        ok_response(release_json("0.5.1", 1024, 90, true).into_bytes()),
    );

    let t0 = 1_700_000_000u64;
    let clock = Arc::new(FakeClock(AtomicU64::new(t0)));
    let mgr = make_manager(
        "0.5.0",
        pubkey,
        Arc::clone(&transport),
        Arc::clone(&clock),
        Arc::new(RecordingLauncher::default()),
    );
    let mut policy = default_policy();
    let check_once = |policy: &mut UpdatePolicy| -> Result<bool, String> {
        let mut recorded = None;
        let res = mgr.check_on_open_if_due(&dir.0, policy, |t| recorded = Some(t));
        if let Some(t) = recorded {
            policy.last_checked_unix = t;
        }
        res
    };

    // 1. Offline after wake -> fails, must NOT record last_checked_unix.
    assert!(check_once(&mut policy).is_err());
    assert_eq!(
        policy.last_checked_unix, 0,
        "failed check (offline) must not be recorded as done"
    );
    assert_eq!(transport.requests().len(), 1);

    // 2. Re-opening before 15 minutes (14m59s) must NOT retry.
    clock.0.store(t0 + 15 * 60 - 1, Ordering::Relaxed);
    assert!(!mgr.should_check_on_open(policy.check_on_open, policy.last_checked_unix));
    assert_eq!(check_once(&mut policy), Ok(false));
    assert_eq!(transport.requests().len(), 1);

    // 3. At 15 minutes, captive portal returns HTML -> fails, must NOT record last_checked_unix.
    let t1 = t0 + 15 * 60;
    clock.0.store(t1, Ordering::Relaxed);
    assert!(mgr.should_check_on_open(policy.check_on_open, policy.last_checked_unix));
    assert!(check_once(&mut policy).is_err());
    assert_eq!(
        policy.last_checked_unix, 0,
        "failed check (captive portal HTML) must not be recorded as done"
    );
    assert_eq!(transport.requests().len(), 2);

    // 4. Before next 15 min window -> suppressed; at t1 + 15m -> TLS error, still not recorded.
    clock.0.store(t1 + 60, Ordering::Relaxed);
    assert_eq!(check_once(&mut policy), Ok(false));
    assert_eq!(transport.requests().len(), 2);

    let t2 = t1 + 15 * 60;
    clock.0.store(t2, Ordering::Relaxed);
    assert!(check_once(&mut policy).is_err());
    assert_eq!(
        policy.last_checked_unix, 0,
        "failed check (TLS error) must not be recorded as done"
    );
    assert_eq!(transport.requests().len(), 3);

    // 5. At t2 + 15m, network is back -> succeeds and records `t3`.
    let t3 = t2 + 15 * 60;
    clock.0.store(t3, Ordering::Relaxed);
    assert_eq!(check_once(&mut policy), Ok(true));
    assert_eq!(policy.last_checked_unix, t3);
    assert_eq!(mgr.snapshot_view().unwrap().version, "0.5.1");
    assert_eq!(transport.requests().len(), 4);

    // 6. Within 24 h of the successful check, another open does NOT call transport.
    clock.0.store(t3 + 15 * 60, Ordering::Relaxed);
    assert!(!mgr.should_check_on_open(policy.check_on_open, policy.last_checked_unix));
    assert_eq!(check_once(&mut policy), Ok(false));
    assert_eq!(transport.requests().len(), 4);
}

#[test]
fn daemon_state_forwards_update_failed_to_the_updater() {
    // AC-40 (M10b): main passes `--update-failed` to `DaemonState::with_dirs_and_failed_update`;
    // the daemon must hand it to the updater so the restarted Synk shows the update as failed.
    let dir = TempDir::new("ac40-daemon");
    let data = dir.0.join("data");
    let udir = ensure_private_updates_dir(&data).unwrap();
    let pending = PendingInstall {
        version: "99.0.0".to_owned(),
        notes: "newer release".to_owned(),
        installer_url:
            "https://github.com/EphremTil17/synk/releases/download/v99.0.0/Synk-99.0.0-setup.exe"
                .to_owned(),
        installer_size: 1024,
        signature_url:
            "https://github.com/EphremTil17/synk/releases/download/v99.0.0/Synk-99.0.0-setup.exe.sig"
                .to_owned(),
        signature_size: 89,
    };
    fs::write(
        udir.join(PENDING_INSTALL_FILE),
        serde_json::to_vec(&pending).unwrap(),
    )
    .unwrap();

    let state = crate::daemon::DaemonState::with_dirs_and_failed_update(
        data,
        dir.0.join("downloads"),
        Some("99.0.0"),
    )
    .unwrap();
    let view = state
        .snapshot()
        .update
        .expect("DaemonState must forward --update-failed to the updater");
    assert_eq!(view.version, "99.0.0");
    assert_eq!(view.state, UpdateStatus::Failed);
}

/// VERIFY E4: a failed update restored without its cached details (`pending-install.json` was
/// never written) is checked again on the next window open instead of after 24 h, so Try again
/// can install it.
#[test]
fn a_failed_update_without_cached_details_is_checked_again_at_once() {
    let dir = TempDir::new("failed-no-details");
    let now = 1_700_000_000;
    let transport = Arc::new(FakeTransport::default());
    transport.push(
        LATEST_RELEASE_URL,
        ok_response(release_json("0.5.1", 1024, 90, true).into_bytes()),
    );
    let mgr = make_manager(
        "0.5.0",
        [0; 32],
        transport,
        Arc::new(FakeClock(AtomicU64::new(now))),
        Arc::new(RecordingLauncher::default()),
    );
    mgr.restore_failed_handoff(&dir.0, Some("0.5.1"));
    let checked_today = UpdatePolicy {
        last_checked_unix: now - 60,
        ..default_policy()
    };
    assert!(mgr.should_check_on_open(true, checked_today.last_checked_unix));
    mgr.check_on_open_if_due(&dir.0, &checked_today, |_| {})
        .unwrap();
    assert_eq!(mgr.snapshot_view().unwrap().state, UpdateStatus::Failed);
    assert!(mgr.begin_install().unwrap().is_some());
}

/// The daemon's own start: when it gets no thread for the install, the window shows the update as
/// failed, Try again works, and Synk does not exit.
#[test]
fn an_update_the_daemon_cannot_start_is_shown_as_failed() {
    let dir = TempDir::new("daemon-cannot-start");
    let data = dir.0.join("data");
    let version = "99.0.0";
    let url = format!(
        "https://github.com/EphremTil17/synk/releases/download/v{version}/Synk-{version}-setup.exe"
    );
    let pending = PendingInstall {
        version: version.to_owned(),
        notes: String::new(),
        installer_url: url.clone(),
        installer_size: 1024,
        signature_url: format!("{url}.sig"),
        signature_size: 89,
    };
    fs::write(
        ensure_private_updates_dir(&data)
            .unwrap()
            .join(PENDING_INSTALL_FILE),
        serde_json::to_vec(&pending).unwrap(),
    )
    .unwrap();
    let state = crate::daemon::DaemonState::with_dirs_and_failed_update(
        data,
        dir.0.join("downloads"),
        Some(version),
    )
    .unwrap();
    // The other half of "an update waits for the administrator step": setup, which runs at the end
    // of the download, could not replace a `synk-helper.exe` that a step has running.
    let fake = crate::helper::link::tests::Fake::new();
    let exe = dir.0.join("synk-helper.exe");
    fs::write(&exe, "").unwrap();
    state.start_helper(crate::helper::HelperSystem {
        shipped_exe: exe,
        ..fake.system()
    });
    for _ in 0..2 {
        let started = state.start_update_install_with(
            || panic!("must not exit"),
            |_install| {
                let step = state.set_admin_helper(true, |_, _| panic!("a prompt"));
                assert_eq!(
                    step.unwrap_err(),
                    "Synk is being updated. Try again when that is done."
                );
                Err(io::Error::other("no thread"))
            },
        );
        assert!(started.unwrap_err().contains("no thread"));
        let shown = state.snapshot().update.unwrap();
        assert_eq!(shown.state, UpdateStatus::Failed);
    }
    let step = state.set_admin_helper(true, |_, _| crate::firewall::Elevated::Exited(0));
    assert!(step.is_ok(), "the failed update is over");
}

/// GitHub no longer offers the failed release: the early check finds nothing newer, the failed
/// update goes away, and later window opens wait for the 24 h gate again.
#[test]
fn a_failed_update_whose_release_was_withdrawn_is_checked_once_and_cleared() {
    let dir = TempDir::new("failed-withdrawn");
    let now = 1_700_000_000;
    let transport = Arc::new(FakeTransport::default());
    transport.push(
        LATEST_RELEASE_URL,
        ok_response(release_json("0.5.0", 1024, 90, true).into_bytes()),
    );
    let mgr = make_manager(
        "0.5.0",
        [0; 32],
        Arc::clone(&transport),
        Arc::new(FakeClock(AtomicU64::new(now))),
        Arc::new(RecordingLauncher::default()),
    );
    mgr.restore_failed_handoff(&dir.0, Some("0.5.1"));
    let mut checked = now - 60;
    let policy = UpdatePolicy {
        last_checked_unix: checked,
        ..default_policy()
    };
    let changed = mgr.check_on_open_if_due(&dir.0, &policy, |at| checked = at);
    assert_eq!(checked, now, "the early check ran");
    assert!(!mgr.should_check_on_open(true, checked), "the 24 h gate");
    assert_eq!(mgr.snapshot_view(), None);
    assert_eq!(changed, Ok(true), "the window must drop the banner");
    assert_eq!(transport.requests().len(), 1);
}

/// A failed update whose details are cached keeps its Try again when a check offers nothing newer.
#[test]
fn a_failed_update_with_its_details_stays_when_nothing_newer_is_offered() {
    let dir = TempDir::new("failed-kept");
    let transport = Arc::new(FakeTransport::default());
    for version in ["0.5.1", "0.5.0"] {
        transport.push(
            LATEST_RELEASE_URL,
            ok_response(release_json(version, 1024, 90, true).into_bytes()),
        );
    }
    let clock = Arc::new(FakeClock(AtomicU64::new(1_700_000_000)));
    let mgr = make_manager(
        "0.5.0",
        [0; 32],
        transport,
        Arc::clone(&clock),
        Arc::new(RecordingLauncher::default()),
    );
    mgr.restore_failed_handoff(&dir.0, Some("0.5.1"));
    for _ in 0..2 {
        assert_eq!(
            mgr.check_on_open_if_due(&dir.0, &default_policy(), |_| {}),
            Ok(false)
        );
        clock.0.fetch_add(25 * 3600, Ordering::Relaxed);
    }
    assert_eq!(mgr.snapshot_view().unwrap().state, UpdateStatus::Failed);
    assert!(mgr.begin_install().unwrap().is_some());
}

/// The check that skips the 24 h gate for a failed update without details waits 15 min after it
/// failed itself, like any other; once one succeeds the gate holds again.
#[test]
fn an_early_check_that_fails_is_retried_after_the_backoff_until_one_succeeds() {
    let dir = TempDir::new("failed-early-retry");
    let now = 1_700_000_000;
    let transport = Arc::new(FakeTransport::default());
    let clock = Arc::new(FakeClock(AtomicU64::new(now)));
    let mgr = make_manager(
        "0.5.0",
        [0; 32],
        Arc::clone(&transport),
        Arc::clone(&clock),
        Arc::new(RecordingLauncher::default()),
    );
    mgr.restore_failed_handoff(&dir.0, Some("0.5.1"));
    let checked_today = UpdatePolicy {
        last_checked_unix: now - 60,
        ..default_policy()
    };
    let check = || mgr.check_on_open_if_due(&dir.0, &checked_today, |_| {});
    assert!(check().is_err(), "no response is scripted");
    assert_eq!(check(), Ok(false), "inside the backoff");
    clock.0.fetch_add(16 * 60, Ordering::Relaxed);
    transport.push(
        LATEST_RELEASE_URL,
        ok_response(release_json("0.5.1", 1024, 90, true).into_bytes()),
    );
    assert!(check().is_ok());
    assert!(mgr.begin_install().unwrap().is_some(), "Try again works");
    assert!(!mgr.should_check_on_open(true, checked_today.last_checked_unix));
    assert_eq!(transport.requests().len(), 2);
}

/// VERIFY E5: Later clicked while a check is fetching stays: the check does not bring the
/// dismissed version back.
#[test]
fn later_during_a_running_check_is_not_undone() {
    let dir = TempDir::new("later-during-check");
    let transport = Arc::new(FakeTransport::default());
    for _ in 0..2 {
        transport.push(
            LATEST_RELEASE_URL,
            ok_response(release_json("0.5.1", 1024, 90, true).into_bytes()),
        );
    }
    let clock = Arc::new(FakeClock(AtomicU64::new(1_700_000_000)));
    let mgr = make_manager(
        "0.5.0",
        [0; 32],
        transport,
        Arc::clone(&clock),
        Arc::new(RecordingLauncher::default()),
    );
    assert!(mgr
        .check_on_open_if_due(&dir.0, &default_policy(), |_| {})
        .unwrap());
    // A day later the window opens again and the user clicks Later while the check fetches.
    clock.0.fetch_add(25 * 3600, Ordering::Relaxed);
    let changed = mgr
        .check_on_open_if_due(&dir.0, &default_policy(), |_| {
            assert!(mgr.dismiss("0.5.1").unwrap());
        })
        .unwrap();
    assert!(!changed);
    assert!(mgr.snapshot_view().is_none());
}

/// VERIFY E3: an install that cannot start (its thread failed to spawn) leaves the banner at
/// Failed, where Try again works, not stuck at Downloading.
#[test]
fn an_install_that_cannot_start_is_failed_not_downloading() {
    let dir = TempDir::new("install-cannot-start");
    let transport = Arc::new(FakeTransport::default());
    transport.push(
        LATEST_RELEASE_URL,
        ok_response(release_json("0.5.1", 1024, 90, true).into_bytes()),
    );
    let mgr = make_manager(
        "0.5.0",
        [0; 32],
        transport,
        Arc::new(FakeClock(AtomicU64::new(1_700_000_000))),
        Arc::new(RecordingLauncher::default()),
    );
    mgr.check_on_open_if_due(&dir.0, &default_policy(), |_| {})
        .unwrap();
    let release = mgr.begin_install().unwrap().unwrap();
    mgr.fail_install(&release);
    assert_eq!(mgr.snapshot_view().unwrap().state, UpdateStatus::Failed);
    assert!(mgr.begin_install().unwrap().is_some());
}
