//! Background daemon state, filesystem layout, pairing coordination, and telemetry.

mod blocked;
pub(crate) mod foreground;
pub(crate) mod hub;
pub(crate) mod input;
mod net;
pub(crate) mod network;
mod notepad_notice;
pub(crate) mod pairing;
mod received;
pub(crate) mod server;
pub(crate) mod sessions;
mod transfers;
pub(crate) mod trust_store;
pub(crate) mod typing;
mod wifi;

use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::io;
use std::net::IpAddr;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{
    mpsc, Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard,
};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use synk_core::config::{
    store, ClipboardConfig, DeviceConfig, InputConfig, LogConfig, NetworkConfig, SynkConfig,
};
use synk_core::crypto::{build_server_config, random_bytes, DeviceIdentity, PeerTrustMode};
use synk_core::error::{SynkError, SynkResult};
use synk_core::fsutil::write_atomic;
use synk_core::host_input::InputSink;
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::watch;
use tracing::{info, warn};
use windows_sys::core::GUID;
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::UI::Shell::{
    FOLDERID_Downloads, FOLDERID_LocalAppData, FOLDERID_RoamingAppData, FOLDERID_SendTo,
    SHGetKnownFolderPath,
};

use crate::clipboard::WindowsClipboard;
use crate::crash::{self, AppIdentity};
use crate::files::{current_root, sweep_partials, SaveRoot, PARTIAL_MAX_AGE};
use crate::helper::{HelperLink, HelperSystem, LinkState, LinkView, Row};
use crate::notify::{Notifier, Silent};
use crate::shell;
use hub::{Book, Launch, TransferRow, TRANSFERS_FILE};
use input::InputHub;
use network::{network_view_for, NetworkFacts, NetworkView};
use pairing::{Pairing, PendingPairingView, PAIRING_MODE_WINDOW, PROMPT_WINDOW};
use sessions::SessionRegistry;
use trust_store::{TrustStore, TrustedPeer};

const MAX_RECENT_EVENTS: usize = 20;

/// Maximum time `DaemonState::shutdown` waits for TLS `close_notify` on a user quit / `--quit`.
const ORDERLY_SHUTDOWN_WAIT: Duration = Duration::from_millis(1500);

/// A kind of report about unauthenticated or refused peers is shown (activity entry and warn line)
/// at most once per this long, so such a peer cannot flood the log or the activity list.
const NOTICE_EVERY: Duration = Duration::from_secs(10);

/// What a rate-limited report is about; each kind has its own clock.
#[derive(Debug, Clone, Copy)]
enum Notice {
    PairingFailed,
    IncompatibleVersion,
    HandshakeCapacity,
    PairingBusy,
}

const NOTICE_KINDS: usize = 4;

/// A device the TLS verifier refused (not paired, and pairing mode off) is reported at most once
/// per this long per source address: a phone retries quietly every 2 s for up to 2 minutes.
const REFUSAL_EVERY: Duration = Duration::from_secs(120);

/// How many refusing addresses are remembered at once; beyond that, new ones go unreported until
/// old ones age out.
const MAX_REFUSING_SOURCES: usize = 64;

/// When each refused source address was last reported.
#[derive(Default)]
pub(crate) struct RefusalNotices {
    last: HashMap<IpAddr, Instant>,
}

impl RefusalNotices {
    /// Whether a refusal from `ip` at `now` deserves an activity entry.
    pub(crate) fn due(&mut self, ip: IpAddr, now: Instant) -> bool {
        let ip = ip.to_canonical();
        self.last
            .retain(|_, at| now.saturating_duration_since(*at) < REFUSAL_EVERY);
        if self.last.contains_key(&ip) || self.last.len() >= MAX_REFUSING_SOURCES {
            return false;
        }
        self.last.insert(ip, now);
        true
    }
}

/// Locks here never leave data half-updated across a panic, so a poisoned lock is still usable.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn read_lock<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn write_lock<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ActivityItem {
    pub kind: String,
    pub summary: String,
    pub timestamp_unix: u64,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ConnectedPeerView {
    pub device_id: String,
    pub device_name: String,
    pub ip: String,
    pub udp_packets_received: u64,
    pub udp_packets_lost: u64,
    pub last_rtt_us: u64,
    /// Half of the smallest of the last 8 round trips, in milliseconds (one decimal); absent
    /// before the first RTT sample.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delay_ms: Option<f64>,
    /// The phone's app version.
    pub app_version: String,
}

/// Half of `rtt_min_us` in milliseconds, rounded to one decimal place; `None` before the first
/// round-trip sample (`0`).
pub(crate) fn delay_ms_from_rtt_min_us(rtt_min_us: u64) -> Option<f64> {
    if rtt_min_us == 0 {
        return None;
    }
    #[expect(
        clippy::cast_precision_loss,
        reason = "RTT in microseconds is far below 2^53"
    )]
    let half_ms = (rtt_min_us as f64) / 2000.0;
    Some((half_ms * 10.0).round() / 10.0)
}

/// A paired device, and whether its session is the live one.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct PeerView {
    #[serde(flatten)]
    pub peer: TrustedPeer,
    pub active: bool,
}

/// The files settings as the UI sees them (files contract `snapshot.config.files`).
#[derive(Debug, Clone, Serialize)]
pub(crate) struct FilesView {
    pub receive_enabled: bool,
    /// Where received files go during this run.
    pub save_dir: String,
    /// True while `save_dir` is the default `Downloads\Synk`.
    pub save_dir_default: bool,
    /// Explorer's Send to menu lists Synk.
    pub send_to_menu: bool,
}

/// Updater setting as the UI sees it (`snapshot.config.updates`). Omitted in Store builds.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct UpdatesView {
    pub check_on_open: bool,
}

pub(crate) type SnapshotUpdate = crate::update::UpdateView;

/// The settings as the UI sees them: the stored config, with the files section widened by what
/// only this PC knows.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ConfigView {
    pub device: DeviceConfig,
    pub network: NetworkConfig,
    pub clipboard: ClipboardConfig,
    pub input: InputConfig,
    pub files: FilesView,
    pub logging: LogConfig,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updates: Option<UpdatesView>,
}

/// Complete read-only UI state snapshot returned to the minimal frontend via Tauri IPC.
#[derive(Debug, Clone, Serialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent facts, each a field of the window's JSON"
)]
pub(crate) struct DaemonSnapshot {
    /// Set when the control or input socket could not be bound; the message names the port.
    pub listen_error: Option<String>,
    pub pairing_mode: bool,
    pub pairing_mode_expires_in_secs: Option<u32>,
    pub autostart_enabled: bool,
    pub connected_peer: Option<ConnectedPeerView>,
    pub pending_pairing: Option<PendingPairingView>,
    pub trusted_peers: Vec<PeerView>,
    pub recent_activity: Vec<ActivityItem>,
    pub config: ConfigView,
    /// Newest first, at most `hub::MAX_ROWS`.
    pub transfers: Vec<TransferRow>,
    /// When the user last looked at the transfers (unix seconds): a row received since is new.
    pub transfers_viewed_at: u64,
    pub app: AppIdentity,
    /// What stands between a phone and this PC on the network (`network.rs`).
    pub network: NetworkView,
    /// Why the current session's input does not reach Windows (0 flows, 1 an administrator
    /// window is in front, 2 a UAC prompt is up, 3 the PC is locked, 4 remote input is off); 0
    /// without a session.
    pub input_block: u8,
    /// The admin helper's Settings row: `off`, `on`, `failed`, `outdated`, or `working` while an
    /// administrator step runs. Left out where there is no helper (Store builds).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admin_helper: Option<&'static str>,
    /// While `admin_helper` is `working`: whether the step turns the helper on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admin_helper_turning_on: Option<bool>,
    /// An available, downloading, ready, or failed Windows update; always `None` in Store builds.
    pub update: Option<SnapshotUpdate>,
    /// A panic was logged during the previous run and the notice has not been dismissed.
    pub crashed_last_run: bool,
    /// Text was typed into the new Notepad at full speed and the notice was not answered.
    pub notepad_notice: bool,
}

/// Persisted Windows update preferences in `windows.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct UpdatePrefs {
    pub check_on_open: bool,
    pub last_checked_unix: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dismissed_version: Option<String>,
}

impl Default for UpdatePrefs {
    fn default() -> Self {
        Self {
            check_on_open: true,
            last_checked_unix: 0,
            dismissed_version: None,
        }
    }
}

/// The notice about text garbled in Notepad (`notepad_notice.rs`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum NotepadNotice {
    #[default]
    Unseen,
    Open,
    /// Answered, or not needed: it never comes back.
    Ended,
}

/// Settings only this PC has, kept next to the shared config.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Prefs {
    pub send_to_menu: bool,
    pub notepad_notice: NotepadNotice,
    pub updates: UpdatePrefs,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            send_to_menu: true,
            notepad_notice: NotepadNotice::default(),
            updates: UpdatePrefs::default(),
        }
    }
}

const PREFS_FILE: &str = "windows.toml";
const BAD_PREFS_FILE: &str = "windows.toml.bad";

/// Read `windows.toml`. A missing file starts with defaults; an unreadable or unparseable file is
/// renamed to `windows.toml.bad`, starts with update checks OFF (and all other settings at their
/// defaults), and returns an activity summary for the user.
fn load_prefs(path: &Path) -> (Prefs, Option<String>) {
    let reason = match fs::read_to_string(path) {
        Ok(text) => match toml::from_str::<Prefs>(&text) {
            Ok(prefs) => return (prefs, None),
            Err(err) => err.to_string(),
        },
        Err(err) if err.kind() == io::ErrorKind::NotFound => return (Prefs::default(), None),
        Err(err) => err.to_string(),
    };
    let bad = path.with_file_name(BAD_PREFS_FILE);
    match fs::rename(path, &bad) {
        Ok(()) => warn!(
            path = %path.display(),
            aside = %bad.display(),
            error = %reason,
            "windows.toml could not be read; moved aside and turned update checks off"
        ),
        Err(rename_err) => warn!(
            path = %path.display(),
            error = %reason,
            rename_error = %rename_err,
            "windows.toml could not be read or moved aside; turned update checks off"
        ),
    }
    let prefs = Prefs {
        updates: UpdatePrefs {
            check_on_open: false,
            ..UpdatePrefs::default()
        },
        ..Prefs::default()
    };
    (
        prefs,
        Some("Windows settings could not be read; moved to windows.toml.bad and update checks turned off".into()),
    )
}

/// Subset of Windows updater settings pushed from the Settings UI (`patch.updates`).
#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct UpdatesPatch {
    pub check_on_open: Option<bool>,
}

/// Subset of user-editable settings pushed from the Settings UI.
#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct SettingsPatch {
    pub receive_enabled: Option<bool>,
    pub send_enabled: Option<bool>,
    pub allow_images: Option<bool>,
    pub otp_auto_clear_secs: Option<u32>,
    pub remote_input_enabled: Option<bool>,
    pub pointer_sensitivity: Option<f32>,
    pub type_slower: Option<bool>,
    pub files_receive_enabled: Option<bool>,
    pub send_to_menu: Option<bool>,
    pub log_level: Option<String>,
    pub updates: Option<UpdatesPatch>,
}

/// Reads the network facts (`network::read_system`, or fakes in tests).
pub(crate) type NetworkReader = Arc<dyn Fn() -> NetworkFacts + Send + Sync>;

/// Why the network reader thread was woken.
enum NetworkRefresh {
    /// Explicit open, user fix, or visible periodic poll.
    Explicit,
    /// OS interface-change notification: skip when the window is not visible and mark stale.
    AdapterChange,
}

struct NetworkSource {
    read: NetworkReader,
    /// Wakes the thread that reads the facts.
    refresh: mpsc::Sender<NetworkRefresh>,
}

const LOG_LEVELS: [&str; 5] = ["trace", "debug", "info", "warn", "error"];

struct CachedServerConfig {
    pairing_open: bool,
    trust_revision: u64,
    config: Arc<rustls::ServerConfig>,
}

/// Shared application state owned by the background Rust daemon.
pub(crate) struct DaemonState {
    pub data_dir: PathBuf,
    pub config_path: PathBuf,
    /// Where received files go when nothing else was chosen: `Downloads\Synk`.
    pub default_save_root: PathBuf,
    /// Where received files go during this run.
    pub save_root: SaveRoot,
    pub identity: DeviceIdentity,
    pub clipboard: WindowsClipboard,
    pub config: RwLock<SynkConfig>,
    pub trust_store: RwLock<TrustStore>,
    /// Serializes trust-store disk writes without holding `trust_store` across I/O.
    trust_write_gate: Mutex<()>,
    pub pairing: Pairing,
    pub input: Arc<InputHub>,
    pub sessions: SessionRegistry,
    pub files_receive_enabled: Arc<AtomicBool>,
    pub autostart_enabled: AtomicBool,
    /// Serializes settings edits so two concurrent patches cannot overwrite each other.
    settings_gate: Mutex<()>,
    server_config: Mutex<Option<CachedServerConfig>>,
    recent_activity: Mutex<VecDeque<ActivityItem>>,
    ui_handle: RwLock<Option<AppHandle>>,
    /// The window is to open on Activity > Transfers; it takes this when it starts and when told.
    transfers_asked: AtomicBool,
    next_transfer_id: AtomicU64,
    listen_error: Mutex<Option<String>>,
    /// When each kind of rate-limited report was last shown.
    notices: Mutex<[Option<Instant>; NOTICE_KINDS]>,
    /// When each refused source address was last reported.
    refusals: Mutex<RefusalNotices>,
    /// The transfer list and its send jobs.
    transfers: Mutex<Book>,
    /// Held while the list is written.
    saving: Mutex<()>,
    /// Held while a delete runs, so a repeat waits and finds its rows gone.
    deleting: Mutex<()>,
    /// Where sends go to start, in order (`hub::Launch`); started with the first one.
    launcher: OnceLock<mpsc::Sender<Launch>>,
    /// The device of the last session, which queued sends wait for.
    last_peer: Mutex<Option<String>>,
    /// Where notifications go; set when the daemon's loops start.
    notifier: RwLock<Arc<dyn Notifier>>,
    prefs: Mutex<Prefs>,
    /// Whether `prefs` holds an open Notepad notice; each session tells its phone.
    notepad_open: watch::Sender<bool>,
    /// A Windows notification spoke of the open Notepad notice during this run.
    notepad_told: AtomicBool,
    /// Explorer's per-user Send to folder, once `main` has looked it up (tests: a temp folder).
    send_to_dir: OnceLock<PathBuf>,
    /// The marker a panic leaves next to the log (`crash::install`).
    crash_marker: PathBuf,
    crashed_last_run: AtomicBool,
    /// The current session's `input_block` value.
    input_block: AtomicU8,
    /// The raw network facts last read; `snapshot()` computes `NetworkView` for the live session.
    network_facts: Mutex<NetworkFacts>,
    /// True until network facts are read after startup or after an interface change while hidden.
    network_stale: AtomicBool,
    /// The link to the admin helper; set when the daemon's loops start, never in a Store build.
    helper: OnceLock<Arc<HelperLink>>,
    /// Where the network facts come from and how to ask for a fresh read; set when the daemon's
    /// loops start.
    network_source: OnceLock<NetworkSource>,
    /// True when exiting for an update hand-over so the phone auto-reconnects after restart.
    abrupt_shutdown: AtomicBool,
    /// Set as Synk starts to shut down: the hand-off pipe then leaves a later launch's request to
    /// the next Synk (`single_instance::serve`).
    pub exiting: Arc<AtomicBool>,
    /// Check-on-open Ed25519-verified Windows updater (no-op stub in Store builds).
    updater: crate::update::UpdateManager,
    /// How many times the UI was asked to refresh, window or not.
    #[cfg(test)]
    ui_refreshes: AtomicU64,
    /// Every row event and when it went out, window or not.
    #[cfg(test)]
    pub emitted: Mutex<Vec<(Instant, TransferRow)>>,
    /// Test-only window visibility override: 0 = real check, 1 = created/hidden, 2 = visible.
    #[cfg(test)]
    pub(super) test_window_visible: AtomicU8,
}

/// Where the daemon keeps its files.
pub(crate) struct Dirs {
    /// Identity, config, trust store and logs.
    pub data: PathBuf,
    /// Where versions before 0.2.0 kept their data.
    pub legacy_data: Option<PathBuf>,
    /// Where received files go by default: `Downloads\\Synk`.
    pub save_root: PathBuf,
    /// Explorer's per-user Send to folder, when Windows names it.
    pub send_to: Option<PathBuf>,
}

impl Dirs {
    /// The folders Windows assigns to this user. Fails, rather than falling back to the working
    /// directory, when Windows does not name one of them.
    pub(crate) fn resolve() -> SynkResult<Self> {
        let data = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .or_else(|| known_folder(&FOLDERID_LocalAppData))
            .ok_or_else(|| {
                SynkError::Config("Windows did not name the local application data folder".into())
            })?
            .join("Synk");
        let legacy_data = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .or_else(|| known_folder(&FOLDERID_RoamingAppData))
            .map(|dir| dir.join("Synk"));
        let save_root = downloads_dir(
            known_folder(&FOLDERID_Downloads),
            std::env::var_os("USERPROFILE"),
        )?;
        Ok(Self {
            data,
            legacy_data,
            save_root,
            send_to: known_folder(&FOLDERID_SendTo),
        })
    }

    /// Move the old Roaming data folder over, if there is one. Call before the logger starts (the
    /// move needs the new folder to be absent) and `log` the result once it runs.
    pub(crate) fn migrate_legacy(&self) -> LegacyMove {
        let Some(old) = &self.legacy_data else {
            return LegacyMove::Nothing;
        };
        migrate_legacy_dir(old, &self.data).unwrap_or_else(LegacyMove::Failed)
    }

    /// The log folder, which the startup error message points the user to.
    pub(crate) fn log_dir(&self) -> PathBuf {
        self.data.join("logs")
    }

    pub(crate) fn log_file(&self) -> PathBuf {
        log_file_in(&self.data)
    }
}

/// `synk.log` under the data folder `data`.
fn log_file_in(data: &Path) -> PathBuf {
    data.join("logs").join("synk.log")
}

impl DaemonState {
    /// State rooted in the given folders. The autostart flag starts false and the registry is not
    /// read (`main` fills the flag in), so tests that call this never touch real system state.
    #[cfg(test)]
    pub(crate) fn with_dirs(data_dir: PathBuf, save_root: PathBuf) -> SynkResult<Arc<Self>> {
        Self::with_dirs_and_failed_update(data_dir, save_root, None)
    }

    /// Same as [`Self::with_dirs`], forwarding an optional `--update-failed[=<version>]` restart
    /// marker directly to the updater.
    pub(crate) fn with_dirs_and_failed_update(
        data_dir: PathBuf,
        save_root: PathBuf,
        failed_update: Option<&str>,
    ) -> SynkResult<Arc<Self>> {
        let config_path = data_dir.join("config.toml");
        let crash_marker = crash::marker_for(&log_file_in(&data_dir));
        let trust_path = data_dir.join("trusted_peers.toml");

        let config = store::load_or_create(&config_path)?;
        let identity =
            DeviceIdentity::load_or_create(&data_dir.join("identity"), &config.device.id)?;
        let trust_store = TrustStore::load_or_create(trust_path)?;
        let input = Arc::new(InputHub::new(
            config.input.remote_input_enabled,
            config.input.pointer_sensitivity,
        ));
        input.set_types_slower(config.input.type_slower);
        let files_receive_enabled = Arc::new(AtomicBool::new(config.files.receive_enabled));
        let transfers = Book::load(&data_dir.join(TRANSFERS_FILE));
        let (prefs, prefs_note) = load_prefs(&data_dir.join(PREFS_FILE));

        let updater = crate::update::UpdateManager::production(&data_dir, failed_update);

        let state = Arc::new(Self {
            data_dir,
            config_path,
            save_root: Arc::new(RwLock::new(save_root.clone())),
            default_save_root: save_root,
            identity,
            clipboard: WindowsClipboard::new(),
            config: RwLock::new(config),
            trust_store: RwLock::new(trust_store),
            trust_write_gate: Mutex::new(()),
            pairing: Pairing::new(PAIRING_MODE_WINDOW, PROMPT_WINDOW),
            input,
            sessions: SessionRegistry::default(),
            files_receive_enabled,
            autostart_enabled: AtomicBool::new(false),
            settings_gate: Mutex::new(()),
            server_config: Mutex::new(None),
            recent_activity: Mutex::new(VecDeque::with_capacity(MAX_RECENT_EVENTS)),
            ui_handle: RwLock::new(None),
            transfers_asked: AtomicBool::new(false),
            next_transfer_id: AtomicU64::new(first_transfer_id()),
            listen_error: Mutex::new(None),
            notices: Mutex::new([None; NOTICE_KINDS]),
            refusals: Mutex::new(RefusalNotices::default()),
            transfers: Mutex::new(transfers),
            saving: Mutex::new(()),
            deleting: Mutex::new(()),
            launcher: OnceLock::new(),
            last_peer: Mutex::new(None),
            notifier: RwLock::new(Arc::new(Silent)),
            notepad_open: watch::Sender::new(prefs.notepad_notice == NotepadNotice::Open),
            prefs: Mutex::new(prefs),
            notepad_told: AtomicBool::new(false),
            send_to_dir: OnceLock::new(),
            crashed_last_run: AtomicBool::new(crash::crashed_last_run(&crash_marker)),
            crash_marker,
            input_block: AtomicU8::new(0),
            network_facts: Mutex::new(NetworkFacts::default()),
            network_stale: AtomicBool::new(true),
            helper: OnceLock::new(),
            network_source: OnceLock::new(),
            abrupt_shutdown: AtomicBool::new(false),
            exiting: Arc::new(AtomicBool::new(false)),
            updater,
            #[cfg(test)]
            ui_refreshes: AtomicU64::new(0),
            #[cfg(test)]
            emitted: Mutex::new(Vec::new()),
            #[cfg(test)]
            test_window_visible: AtomicU8::new(0),
        });
        if let Some(note) = prefs_note {
            state.push_activity("error", note);
        }
        Ok(state)
    }

    /// Attach the Tauri `AppHandle` once at startup so backend state transitions push directly to the UI.
    pub(crate) fn attach_app_handle(&self, handle: AppHandle) {
        *write_lock(&self.ui_handle) = Some(handle);
    }

    /// Push a fresh state snapshot to the UI window. Does nothing, and builds nothing, while the
    /// window is closed to the tray.
    pub(crate) fn notify_ui(&self) {
        #[cfg(test)]
        self.ui_refreshes.fetch_add(1, Ordering::Relaxed);
        let Some(app) = read_lock(&self.ui_handle).clone() else {
            return;
        };
        if app.get_webview_window("main").is_some() {
            let _ = app.emit("synk://state", self.snapshot());
        }
    }

    /// Show one transfer row that changed (`synk://transfer`), while the window is open.
    pub(crate) fn emit_transfer(&self, row: &TransferRow) {
        #[cfg(test)]
        lock(&self.emitted).push((Instant::now(), row.clone()));
        let Some(app) = read_lock(&self.ui_handle).clone() else {
            return;
        };
        if app.get_webview_window("main").is_some() {
            let _ = app.emit("synk://transfer", row);
        }
    }

    pub(crate) fn notifier(&self) -> Arc<dyn Notifier> {
        Arc::clone(&read_lock(&self.notifier))
    }

    pub(crate) fn set_notifier(&self, notifier: Arc<dyn Notifier>) {
        *write_lock(&self.notifier) = notifier;
    }

    /// Where received files go now.
    pub(crate) fn current_save_root(&self) -> PathBuf {
        current_root(&self.save_root)
    }

    /// Receive into `dir` until Synk restarts (or the default comes back), and clear stale
    /// partials there.
    pub(crate) fn set_save_root(&self, dir: PathBuf) {
        sweep_partials(&dir, PARTIAL_MAX_AGE);
        *write_lock(&self.save_root) = dir;
        self.notify_ui();
    }

    /// Remember Explorer's Send to folder (once), so the Send to switch can add and remove the
    /// entry there.
    pub(crate) fn set_send_to_dir(&self, dir: PathBuf) {
        let _ = self.send_to_dir.set(dir);
    }

    /// Make Explorer's Send to entry match the switch: present and pointing at this exe, or gone.
    /// Does nothing until the folder is known.
    pub(crate) fn sync_send_to_menu(&self) -> io::Result<()> {
        let on = lock(&self.prefs).send_to_menu;
        self.set_send_to_entry(on)
    }

    /// Add Explorer's Send to entry (`on`) or remove it; nothing until the folder is known.
    fn set_send_to_entry(&self, on: bool) -> io::Result<()> {
        let Some(dir) = self.send_to_dir.get() else {
            return Ok(());
        };
        if on {
            shell::ensure(dir, &std::env::current_exe()?)?;
        } else {
            shell::remove(dir)?;
        }
        Ok(())
    }

    /// Create or focus the main window (a pairing request needs the user's eyes).
    pub(crate) fn show_main_window(&self) {
        let Some(app) = read_lock(&self.ui_handle).clone() else {
            return;
        };
        let handle = app.clone();
        let _ = app.run_on_main_thread(move || crate::tray::show_main_window(&handle));
    }

    /// Create or focus the main window on Activity > Transfers.
    pub(crate) fn show_transfers(&self) {
        self.transfers_asked.store(true, Ordering::Release);
        let Some(app) = read_lock(&self.ui_handle).clone() else {
            return;
        };
        let handle = app.clone();
        let _ = app.run_on_main_thread(move || {
            crate::tray::show_main_window(&handle);
            let _ = handle.emit("synk://show-transfers", ());
        });
    }

    /// Whether the window is to go to Activity > Transfers; true once per `show_transfers`.
    pub(crate) fn take_transfers_asked(&self) -> bool {
        self.transfers_asked.swap(false, Ordering::AcqRel)
    }

    pub(crate) fn config_snapshot(&self) -> SynkConfig {
        read_lock(&self.config).clone()
    }

    /// The clipboard settings alone: a copy of a few numbers instead of the whole config.
    pub(crate) fn clipboard_config(&self) -> ClipboardConfig {
        read_lock(&self.config).clipboard.clone()
    }

    /// Remember that a socket could not be bound, and tell the user once.
    pub(crate) fn set_listen_error(&self, message: String) {
        *lock(&self.listen_error) = Some(message.clone());
        self.push_activity("error", message);
    }

    pub(crate) fn snapshot(&self) -> DaemonSnapshot {
        let cfg = self.config_snapshot();
        let session = self.sessions.current();
        let trusted = read_lock(&self.trust_store)
            .list()
            .into_iter()
            .map(|peer| PeerView {
                active: session
                    .as_ref()
                    .is_some_and(|s| peer.fingerprint() == Some(s.peer_fp)),
                peer,
            })
            .collect();
        let recent: Vec<ActivityItem> = lock(&self.recent_activity).iter().cloned().collect();
        let save_dir = self.current_save_root();
        let prefs = lock(&self.prefs).clone();
        let config = ConfigView {
            files: FilesView {
                receive_enabled: cfg.files.receive_enabled,
                save_dir_default: save_dir == self.default_save_root,
                save_dir: save_dir.to_string_lossy().into_owned(),
                send_to_menu: prefs.send_to_menu,
            },
            device: cfg.device,
            network: cfg.network,
            clipboard: cfg.clipboard,
            input: cfg.input,
            logging: cfg.logging,
            updates: crate::update::UPDATER_ENABLED.then_some(UpdatesView {
                check_on_open: prefs.updates.check_on_open,
            }),
        };
        let connected_peer = session.as_ref().map(|s| ConnectedPeerView {
            device_id: s.device_id.clone(),
            device_name: s.device_name.clone(),
            ip: s.ip.to_string(),
            udp_packets_received: self.input.packets(),
            udp_packets_lost: self.input.lost(),
            last_rtt_us: s.rtt_us.load(Ordering::Relaxed),
            delay_ms: delay_ms_from_rtt_min_us(s.rtt_min_us.load(Ordering::Relaxed)),
            app_version: s.app_version.clone(),
        });

        let network = network_view_for(
            &lock(&self.network_facts),
            session.as_ref().and_then(|s| s.local_ip),
        );
        let helper = self.helper.get().map(|helper| helper.row());

        DaemonSnapshot {
            listen_error: lock(&self.listen_error).clone(),
            pairing_mode: self.pairing.mode_open(),
            pairing_mode_expires_in_secs: self.pairing.mode_remaining_secs(),
            autostart_enabled: self.autostart_enabled.load(Ordering::Relaxed),
            connected_peer,
            pending_pairing: self.pairing.pending_view(),
            trusted_peers: trusted,
            recent_activity: recent,
            config,
            transfers: self.transfer_rows(),
            transfers_viewed_at: self.transfers_viewed_at(),
            app: crash::app_identity(),
            input_block: self.input_block.load(Ordering::Relaxed),
            network,
            admin_helper: helper.map(Row::name),
            admin_helper_turning_on: helper.and_then(Row::turning_on),
            update: self.updater.snapshot_view(),
            crashed_last_run: self.crashed_last_run.load(Ordering::Relaxed),
            notepad_notice: prefs.notepad_notice == NotepadNotice::Open,
        }
    }

    /// Read the network facts with `read` on a thread of its own: whenever `refresh_network`
    /// asks, and whenever `watch_adapters` reports a changed network interface while the window
    /// is visible. While the window is closed or hidden, interface changes only mark the facts
    /// stale so they are read once when it opens.
    pub(crate) fn start_network_watch(
        self: &Arc<Self>,
        read: NetworkReader,
        watch_adapters: Option<network::AdapterWatch>,
    ) {
        let (refresh, asked) = mpsc::channel::<NetworkRefresh>();
        if self
            .network_source
            .set(NetworkSource { read, refresh })
            .is_err()
        {
            return;
        }
        let state = Arc::downgrade(self);
        let spawned = std::thread::Builder::new()
            .name("synk-network".into())
            .spawn(move || {
                while let Ok(first) = asked.recv() {
                    let mut explicit = matches!(first, NetworkRefresh::Explicit);
                    while let Ok(next) = asked.try_recv() {
                        explicit |= matches!(next, NetworkRefresh::Explicit);
                    }
                    let Some(state) = state.upgrade() else {
                        return;
                    };
                    if !explicit && !state.window_visible() {
                        state.network_stale.store(true, Ordering::Release);
                        continue;
                    }
                    state.reload_network();
                }
            });
        if let Err(err) = spawned {
            warn!(error = %err, "could not start the network thread; network facts stay unknown");
            return;
        }
        if let Some(watch) = watch_adapters {
            let state = Arc::downgrade(self);
            let watching = watch(Box::new(move || {
                let Some(state) = state.upgrade() else {
                    return;
                };
                state.on_network_interface_change();
            }));
            if !watching {
                warn!("Windows would not report network changes");
            }
        }
        if self.window_open() {
            self.refresh_network();
        }
    }

    fn on_network_interface_change(&self) {
        self.network_stale.store(true, Ordering::Release);
        if !self.window_open() {
            return;
        }
        if let Some(source) = self.network_source.get() {
            let _ = source.refresh.send(NetworkRefresh::AdapterChange);
        }
    }

    /// True when the facts have not been read yet or an interface changed while the window was
    /// not visible.
    pub(crate) fn is_network_stale(&self) -> bool {
        self.network_stale.load(Ordering::Acquire)
    }

    /// Ask for a fresh read of the network facts; the window hears of a change.
    pub(crate) fn refresh_network(&self) {
        if let Some(source) = self.network_source.get() {
            let _ = source.refresh.send(NetworkRefresh::Explicit);
        }
    }

    /// Read the network facts now, on this thread; the window hears of a change.
    pub(crate) fn reload_network(&self) {
        let Some(source) = self.network_source.get() else {
            return;
        };
        self.network_stale.store(false, Ordering::Release);
        let facts = (source.read)();
        let local_ip = self.sessions.current().and_then(|s| s.local_ip);
        let changed = {
            let mut current = lock(&self.network_facts);
            let old_view = network_view_for(&current, local_ip);
            let new_view = network_view_for(&facts, local_ip);
            *current = facts;
            drop(current);
            old_view != new_view
        };
        if changed {
            self.notify_ui();
        }
    }

    /// Make Synk allowed through `elevate` on the one Private or Domain profile that needs it
    /// (`network::fix_target`, else the current category), refusing Public networks and
    /// block-all mode before any elevation runs, then re-read network facts and return the fresh
    /// snapshot.
    pub(crate) fn fix_firewall(
        &self,
        exe: &Path,
        elevate: impl FnOnce(&Path, &str) -> crate::firewall::Elevated,
    ) -> Result<DaemonSnapshot, String> {
        self.reload_network();
        let local_ip = self.sessions.current().and_then(|s| s.local_ip);
        let (target, view) = {
            let facts = lock(&self.network_facts);
            (
                network::fix_target(&facts, local_ip),
                network_view_for(&facts, local_ip),
            )
        };
        let target = match target {
            Some(target) => target,
            None => crate::firewall::target_for_network(view.category, view.block_all)?,
        };
        crate::firewall::fix_rule(exe, target, elevate)?;
        self.reload_network();
        Ok(self.snapshot())
    }

    /// Whether the main window currently exists in Tauri (not destroyed to tray).
    pub(crate) fn window_open(&self) -> bool {
        #[cfg(test)]
        if self.test_window_visible.load(Ordering::Relaxed) != 0 {
            return true;
        }
        read_lock(&self.ui_handle)
            .as_ref()
            .is_some_and(|app| app.get_webview_window("main").is_some())
    }

    /// Whether the main window exists, is visible, and is not minimized. Calls into Tauri's
    /// window message loop (`is_visible`, `is_minimized`), so never hold daemon locks or run on
    /// an async worker thread.
    pub(crate) fn window_visible(&self) -> bool {
        #[cfg(test)]
        match self.test_window_visible.load(Ordering::Relaxed) {
            1 => return false,
            2 => return true,
            _ => {}
        }
        let Some(app) = read_lock(&self.ui_handle).clone() else {
            return false;
        };
        let Some(window) = app.get_webview_window("main") else {
            return false;
        };
        is_window_shown(&window.is_visible(), &window.is_minimized())
    }

    /// How the link to the admin helper stands.
    pub(crate) fn helper_link(&self) -> LinkView {
        self.helper
            .get()
            .map_or_else(LinkView::default, |helper| helper.view())
    }

    /// Start keeping the link to the admin helper that `system` describes.
    pub(crate) fn start_helper(self: &Arc<Self>, system: HelperSystem) {
        let state = Arc::downgrade(self);
        let started = HelperLink::start(system, move || {
            if let Some(state) = state.upgrade() {
                state.notify_ui();
            }
        });
        match started {
            Ok(helper) => {
                let _ = self.helper.set(helper);
                self.notify_ui();
            }
            Err(err) => warn!(error = %err, "could not start the admin helper's link"),
        }
    }

    /// Where a new session's input goes: through the admin helper while its link is up, else to
    /// `local`.
    pub(crate) fn input_sink(&self, local: Box<dyn InputSink>) -> Box<dyn InputSink> {
        match self.helper.get() {
            Some(helper) => helper.sink(local),
            None => local,
        }
    }

    /// Tell the link whether a phone is connected and remote input is on.
    pub(crate) fn note_helper_session(&self) {
        if let Some(helper) = self.helper.get() {
            let session = self.sessions.current().map(|s| s.generation);
            helper.note_session(session, self.input.enabled());
        }
    }

    /// Look again whether the admin helper is installed.
    pub(crate) fn reread_helper(&self) {
        if let Some(helper) = self.helper.get() {
            helper.reread();
        }
    }

    /// Install, update or repair the admin helper, or remove it, through one administrator prompt
    /// that `elevate` raises. Waits until that is over.
    pub(crate) fn set_admin_helper(
        &self,
        enabled: bool,
        elevate: impl FnOnce(&Path, &str) -> crate::firewall::Elevated,
    ) -> Result<DaemonSnapshot, String> {
        let helper = self
            .helper
            .get()
            .ok_or("This version of Synk has no admin helper.")?;
        // Setup runs when the download ends, and could not replace a `synk-helper.exe` that is
        // running.
        if self.updater.is_installing() {
            return Err("Synk is being updated. Try again when that is done.".into());
        }
        helper.run_step(enabled, elevate)?;
        Ok(self.snapshot())
    }

    /// Record the current session's blocked-input value: the phone is told (`HostNotice`, sent
    /// only when it or whether the admin helper's link is up changed) and the window hears of a
    /// change.
    pub(crate) fn set_input_block(&self, session: Option<&sessions::ActiveSession>, value: u8) {
        if let Some(session) = session {
            let helper_on = self.helper_link().state == LinkState::Up;
            session.notify_host(value, helper_on);
        }
        if self.input_block.swap(value, Ordering::Relaxed) != value {
            self.notify_ui();
        }
    }

    /// Clear `input_block` when the active session tears down, before notifying the UI.
    pub(super) fn clear_input_block(&self) {
        self.input_block.store(blocked::FLOWS, Ordering::Relaxed);
    }

    /// Forget the last run's crash: the notice goes away and its marker is removed.
    pub(crate) fn dismiss_crash_notice(&self) -> io::Result<()> {
        crash::dismiss(&self.crash_marker)?;
        self.crashed_last_run.store(false, Ordering::Relaxed);
        self.notify_ui();
        Ok(())
    }

    /// Path of the crash marker next to `synk.log`.
    pub(crate) fn crash_marker(&self) -> &Path {
        &self.crash_marker
    }

    pub(crate) fn push_activity(&self, kind: &str, summary: impl Into<String>) {
        {
            let mut list = lock(&self.recent_activity);
            if list.len() >= MAX_RECENT_EVENTS {
                list.pop_back();
            }
            list.push_front(ActivityItem {
                kind: kind.to_string(),
                summary: summary.into(),
                timestamp_unix: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs()),
            });
        }
        self.notify_ui();
    }

    /// Empty "Other activity"; nothing else changes.
    pub(crate) fn clear_activity(&self) {
        lock(&self.recent_activity).clear();
        self.notify_ui();
    }

    /// Whether a TLS refusal of `ip` deserves an activity entry now (once per address per
    /// `REFUSAL_EVERY`).
    pub(crate) fn refusal_due(&self, ip: IpAddr) -> bool {
        lock(&self.refusals).due(ip, Instant::now())
    }

    /// Turn pairing mode on (it closes itself after two minutes) or off. Turning it off also turns
    /// down a pairing request that is on screen.
    pub(crate) fn set_pairing_mode(self: &Arc<Self>, enabled: bool) {
        if enabled {
            self.pairing.open_mode();
            let state = Arc::clone(self);
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(PAIRING_MODE_WINDOW + Duration::from_millis(200)).await;
                state.notify_ui();
            });
        } else {
            self.pairing.close_mode();
            self.pairing.cancel_pending();
        }
        self.notify_ui();
    }

    /// The TLS server config for the current trust set and pairing mode, rebuilt only when either
    /// has changed since it was last built.
    pub(crate) fn server_config(&self) -> SynkResult<Arc<rustls::ServerConfig>> {
        let pairing_open = self.pairing.mode_open();
        let trust = read_lock(&self.trust_store);
        let mut cached = lock(&self.server_config);
        if let Some(hit) = cached
            .as_ref()
            .filter(|c| c.pairing_open == pairing_open && c.trust_revision == trust.revision())
        {
            return Ok(Arc::clone(&hit.config));
        }
        let mode = if pairing_open {
            PeerTrustMode::PairingOnly
        } else {
            PeerTrustMode::Pinned(trust.fingerprints().clone())
        };
        let config = build_server_config(&self.identity, mode)?;
        *cached = Some(CachedServerConfig {
            pairing_open,
            trust_revision: trust.revision(),
            config: Arc::clone(&config),
        });
        drop(cached);
        drop(trust);
        Ok(config)
    }

    /// Pin the peer a handshake just paired with, and close pairing mode. Never holds
    /// `trust_store` across disk I/O.
    pub(crate) fn pin_peer(
        &self,
        device_id: String,
        device_name: String,
        fp: [u8; 32],
    ) -> SynkResult<()> {
        let activity = format!("Paired with {device_name}");
        let gate = lock(&self.trust_write_gate);
        let (write, previous) =
            write_lock(&self.trust_store).prepare_pin(device_id, device_name, fp)?;
        if let Err(err) = write.persist() {
            write_lock(&self.trust_store).restore_peers(previous);
            return Err(err);
        }
        drop(gate);
        self.pairing.close_mode();
        self.push_activity("pair", activity);
        Ok(())
    }

    /// Record when the phone pinned with `fp` established a session. Never holds `trust_store`
    /// across disk I/O.
    pub(crate) fn note_peer_connected(&self, fp: &[u8; 32]) -> SynkResult<()> {
        let _gate = lock(&self.trust_write_gate);
        let Some((write, fp_hex, before)) =
            write_lock(&self.trust_store).prepare_note_connected(fp)?
        else {
            return Ok(());
        };
        if let Err(err) = write.persist() {
            write_lock(&self.trust_store).restore_last_connected(&fp_hex, before);
            return Err(err);
        }
        Ok(())
    }

    /// Forget a paired device and end its live session, if any. Never holds `trust_store` across
    /// disk I/O.
    pub(crate) fn remove_peer(&self, device_id: &str) -> SynkResult<()> {
        let gate = lock(&self.trust_write_gate);
        let removed = write_lock(&self.trust_store).prepare_remove_by_id(device_id)?;
        let Some((peer, write, previous)) = removed else {
            return Ok(());
        };
        if let Err(err) = write.persist() {
            write_lock(&self.trust_store).restore_peers(previous);
            return Err(err);
        }
        drop(gate);
        if let Some(fp) = peer.fingerprint() {
            self.sessions.close_peer(&fp);
        }
        self.push_activity("forget", format!("Removed {}", peer.device_name));
        Ok(())
    }

    /// Ask `shutdown` to drop any live session abruptly (used by the updater hand-over so the
    /// phone reconnects once the updated PC starts again).
    pub(crate) fn mark_abrupt_shutdown(&self) {
        self.abrupt_shutdown.store(true, Ordering::Release);
    }

    /// Exit Synk with `exit`. From here on a launch is told to wait and start Synk again, and the
    /// PC no longer announces itself to phones.
    pub(crate) fn exit_with(&self, exit: impl FnOnce()) {
        self.exiting.store(true, Ordering::Release);
        exit();
    }

    /// Called as the app exits: stop taking hand-off requests, end the live session, let go of
    /// any input it holds down and stop the input thread. User quits (tray Quit and `--quit`) close the session orderly and wait
    /// boundedly so TLS `close_notify` reaches the phone (`Disconnected.code = "host_closed"`);
    /// updater exits keep the abrupt close so the phone reconnects automatically.
    pub(crate) fn shutdown(&self) {
        self.exiting.store(true, Ordering::Release);
        if let Err(err) = self.save_transfers() {
            warn!(error = %err, "could not save the transfer list");
        }
        self.input.stop();
        if let Some(session) = self.sessions.current() {
            lock(&session.processor).release_all();
            if self.abrupt_shutdown.load(Ordering::Acquire) {
                session.closed.close();
            } else {
                session.closed.close_orderly();
                let mut closed = session.closed.clone();
                let wait = async move {
                    let _ = tokio::time::timeout(ORDERLY_SHUTDOWN_WAIT, closed.wait()).await;
                };
                match tokio::runtime::Handle::try_current() {
                    Ok(handle)
                        if handle.runtime_flavor()
                            == tokio::runtime::RuntimeFlavor::MultiThread =>
                    {
                        tokio::task::block_in_place(|| handle.block_on(wait));
                    }
                    Ok(_) => {
                        let deadline = Instant::now() + ORDERLY_SHUTDOWN_WAIT;
                        while !session.closed.is_closed() && Instant::now() < deadline {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                    }
                    Err(_) => tauri::async_runtime::block_on(wait),
                }
            }
        }
    }

    pub(crate) fn next_transfer_id(&self) -> u64 {
        self.next_transfer_id.fetch_add(1, Ordering::Relaxed)
    }

    /// True at most once per `NOTICE_EVERY` for each kind: whether a report about a refused or
    /// failed peer deserves an activity entry and a warn line now.
    fn notice_due(&self, kind: Notice) -> bool {
        let now = Instant::now();
        let mut notices = lock(&self.notices);
        let last = &mut notices[kind as usize];
        let due = last.is_none_or(|at| now.saturating_duration_since(at) >= NOTICE_EVERY);
        if due {
            *last = Some(now);
        }
        drop(notices);
        due
    }

    /// Apply a settings change from the UI or the tray. The new config is built and validated on a
    /// copy and written to disk without holding the config lock; readers only wait for the swap.
    pub(crate) fn apply_settings_patch(&self, patch: &SettingsPatch) -> SynkResult<SynkConfig> {
        if let Some(level) = &patch.log_level {
            if !LOG_LEVELS.contains(&level.as_str()) {
                return Err(SynkError::Config(format!("unknown log level {level:?}")));
            }
        }
        let _one_at_a_time = lock(&self.settings_gate);
        if let Some(on) = patch.send_to_menu {
            // The entry first: a switch that could not be turned on is not saved as on.
            self.set_send_to_entry(on)?;
            self.write_prefs_locked(|prefs| prefs.send_to_menu = on)?;
        }
        if crate::update::UPDATER_ENABLED {
            if let Some(check_on_open) = patch.updates.as_ref().and_then(|u| u.check_on_open) {
                self.write_prefs_locked(|prefs| prefs.updates.check_on_open = check_on_open)?;
            }
        }
        let current = self.config_snapshot();
        let next = store::update(&self.config_path, &current, |cfg| {
            if let Some(v) = patch.receive_enabled {
                cfg.clipboard.receive_enabled = v;
            }
            if let Some(v) = patch.send_enabled {
                cfg.clipboard.send_enabled = v;
            }
            if let Some(v) = patch.allow_images {
                cfg.clipboard.allow_images = v;
            }
            if let Some(v) = patch.otp_auto_clear_secs {
                cfg.clipboard.otp_auto_clear_secs = v;
            }
            if let Some(v) = patch.remote_input_enabled {
                cfg.input.remote_input_enabled = v;
            }
            if let Some(v) = patch.pointer_sensitivity {
                cfg.input.pointer_sensitivity = v;
            }
            if let Some(v) = patch.type_slower {
                cfg.input.type_slower = v;
            }
            if let Some(v) = patch.files_receive_enabled {
                cfg.files.receive_enabled = v;
            }
            if let Some(v) = &patch.log_level {
                cfg.logging.level.clone_from(v);
            }
        })?;

        *write_lock(&self.config) = next.clone();
        self.input.set_enabled(next.input.remote_input_enabled);
        self.note_helper_session();
        if patch.remote_input_enabled.is_some() {
            if let Some(session) = self.sessions.current() {
                if !next.input.remote_input_enabled {
                    self.set_input_block(Some(&session), blocked::REMOTE_INPUT_OFF);
                } else if self.input_block.load(Ordering::Relaxed) == blocked::REMOTE_INPUT_OFF {
                    self.set_input_block(Some(&session), blocked::FLOWS);
                }
            }
        }
        self.input.set_sensitivity(next.input.pointer_sensitivity);
        self.input.set_types_slower(next.input.type_slower);
        self.files_receive_enabled
            .store(next.files.receive_enabled, Ordering::Relaxed);
        if patch.log_level.is_some() {
            synk_core::logging::set_runtime_level(&next.logging.level);
        }
        if patch.type_slower == Some(true) {
            self.write_prefs_locked(|prefs| prefs.notepad_notice = NotepadNotice::Ended)?;
        }
        Ok(next)
    }

    /// Persist `windows.toml` atomically while the caller holds `settings_gate`.
    fn write_prefs_locked(&self, mutate: impl FnOnce(&mut Prefs)) -> SynkResult<()> {
        let mut guard = lock(&self.prefs);
        let mut next = guard.clone();
        mutate(&mut next);
        let text = toml::to_string(&next).map_err(|err| SynkError::Config(err.to_string()))?;
        write_atomic(&self.data_dir.join(PREFS_FILE), text.as_bytes())?;
        let open = next.notepad_notice == NotepadNotice::Open;
        self.notepad_open
            .send_if_modified(|was| std::mem::replace(was, open) != open);
        *guard = next;
        drop(guard);
        Ok(())
    }

    /// Offered update version for `open_link("release_notes")`, if any.
    pub(crate) fn update_version(&self) -> Option<String> {
        self.updater.offered_version()
    }

    /// Run a check-on-open release lookup in the background when enabled and due.
    pub(crate) fn maybe_check_update_on_open(self: &Arc<Self>) {
        {
            let prefs = lock(&self.prefs);
            if !self
                .updater
                .should_check_on_open(prefs.updates.check_on_open, prefs.updates.last_checked_unix)
            {
                return;
            }
        }
        let state = Arc::clone(self);
        if let Err(err) = std::thread::Builder::new()
            .name("synk-update-check".into())
            .spawn(move || {
                if let Err(err) = state.check_update_with(&state.updater) {
                    tracing::debug!(error = %err, "automatic update check did not complete");
                }
            })
        {
            warn!(error = %err, "could not start update check thread");
        }
    }

    pub(crate) fn check_update_with(
        &self,
        mgr: &crate::update::UpdateManager,
    ) -> Result<bool, String> {
        let policy = {
            let prefs = lock(&self.prefs);
            crate::update::UpdatePolicy {
                check_on_open: prefs.updates.check_on_open,
                last_checked_unix: prefs.updates.last_checked_unix,
                dismissed_version: prefs.updates.dismissed_version.clone(),
            }
        };
        let changed = mgr.check_on_open_if_due(&self.data_dir, &policy, |now_unix| {
            let _one_at_a_time = lock(&self.settings_gate);
            if let Err(err) = self.write_prefs_locked(|p| p.updates.last_checked_unix = now_unix) {
                warn!(error = %err, "could not save update check timestamp");
            }
        })?;
        if changed {
            self.notify_ui();
        }
        Ok(changed)
    }

    pub(crate) fn dismiss_update(&self, version: &str) -> Result<(), String> {
        self.dismiss_update_with(&self.updater, version)
    }

    pub(crate) fn dismiss_update_with(
        &self,
        mgr: &crate::update::UpdateManager,
        version: &str,
    ) -> Result<(), String> {
        let cleared = mgr.dismiss(version)?;
        {
            let _one_at_a_time = lock(&self.settings_gate);
            let next_dismissed = {
                let prefs = lock(&self.prefs);
                crate::update::merge_dismissed_version(
                    prefs.updates.dismissed_version.as_deref(),
                    version,
                )?
            };
            if let Some(next_version) = next_dismissed {
                self.write_prefs_locked(|p| p.updates.dismissed_version = Some(next_version))
                    .map_err(|err| err.to_string())?;
            }
        }
        if cleared {
            self.notify_ui();
        }
        Ok(())
    }

    pub(crate) fn start_update_install(self: &Arc<Self>, app: AppHandle) -> Result<(), String> {
        self.start_update_install_with(
            move || app.exit(0),
            |install| {
                std::thread::Builder::new()
                    .name("synk-update-install".into())
                    .spawn(install)
                    .map(drop)
            },
        )
    }

    /// Start installing the offered update on the thread `spawn` makes; `exit` ends Synk once the
    /// installer runs. When there is no thread the update is shown as failed.
    pub(crate) fn start_update_install_with(
        self: &Arc<Self>,
        exit: impl FnOnce() + Send + 'static,
        spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> io::Result<()>,
    ) -> Result<(), String> {
        // Setup could not replace a `synk-helper.exe` that is running.
        if (self.helper.get()).is_some_and(|helper| helper.row().turning_on().is_some()) {
            return Err("Finish the administrator prompt first.".into());
        }
        let Some(release) = self.updater.begin_install()? else {
            return Ok(());
        };
        self.notify_ui();
        let failed = release.clone();
        let state = Arc::clone(self);
        let worker_notify = Arc::clone(self);
        let exit_state = Arc::clone(self);
        spawn(Box::new(move || {
            let _ = state.updater.run_install(
                &state.data_dir,
                &release,
                move || worker_notify.notify_ui(),
                move || {
                    exit_state.mark_abrupt_shutdown();
                    exit_state.exit_with(exit);
                },
            );
        }))
        .map_err(|err| {
            self.updater.fail_install(&failed);
            self.notify_ui();
            format!("could not start update download thread: {err}")
        })
    }
}

/// Where this host's outbound transfer ids start: random and never 0, so a cancel for the phone's
/// transfer never hits ours (the phone picks its own random start the same way).
fn first_transfer_id() -> u64 {
    u64::from_be_bytes(random_bytes::<8>()).max(1)
}

/// The user's Downloads folder (wherever it was relocated to, else under the profile) plus `\Synk`.
fn downloads_dir(known: Option<PathBuf>, profile: Option<OsString>) -> SynkResult<PathBuf> {
    known
        .or_else(|| profile.map(|p| PathBuf::from(p).join("Downloads")))
        .map(|dir| dir.join("Synk"))
        .ok_or_else(|| SynkError::Config("Windows did not name the Downloads folder".into()))
}

fn known_folder(id: &GUID) -> Option<PathBuf> {
    let mut raw: *mut u16 = std::ptr::null_mut();
    // SAFETY: on success `raw` points to a NUL-terminated wide string that is freed below.
    unsafe {
        let hr = SHGetKnownFolderPath(id, 0, std::ptr::null_mut(), &raw mut raw);
        let path = (hr >= 0 && !raw.is_null()).then(|| {
            let mut len = 0;
            while *raw.add(len) != 0 {
                len += 1;
            }
            PathBuf::from(OsString::from_wide(std::slice::from_raw_parts(raw, len)))
        });
        CoTaskMemFree(raw.cast());
        path
    }
}

/// What the one-time move of the old data folder did. It happens before the logger starts, so it
/// is logged afterwards with `log`.
#[derive(Debug)]
pub(crate) enum LegacyMove {
    Nothing,
    Moved {
        from: PathBuf,
        to: PathBuf,
    },
    Copied {
        from: PathBuf,
        to: PathBuf,
        old_removed: bool,
    },
    Failed(io::Error),
}

impl LegacyMove {
    pub(crate) fn log(&self) {
        match self {
            Self::Nothing => {}
            Self::Moved { from, to } => {
                info!(from = %from.display(), to = %to.display(), "moved the Synk data folder");
            }
            Self::Copied {
                from,
                to,
                old_removed,
            } => {
                info!(from = %from.display(), to = %to.display(), "copied the Synk data folder");
                if !old_removed {
                    warn!(path = %from.display(), "could not remove the old Synk data folder");
                }
            }
            Self::Failed(err) => {
                warn!(error = %err, "could not move the old Synk data folder; starting fresh");
            }
        }
    }
}

/// One-time move of an existing data folder from `old` (Roaming) to `new` (Local). Does nothing
/// unless `old` exists and `new` does not; `old` is left in place if only a copy was possible.
#[expect(
    clippy::suspicious_operation_groupings,
    reason = "the comparison `old == new` is the intent: the move is skipped when both paths are the same"
)]
fn migrate_legacy_dir(old: &Path, new: &Path) -> io::Result<LegacyMove> {
    if !old.is_dir() || new.exists() || old == new {
        return Ok(LegacyMove::Nothing);
    }
    if let Some(parent) = new.parent() {
        fs::create_dir_all(parent)?;
    }
    if fs::rename(old, new).is_ok() {
        return Ok(LegacyMove::Moved {
            from: old.to_owned(),
            to: new.to_owned(),
        });
    }
    copy_dir(old, new).inspect_err(|_| {
        let _ = fs::remove_dir_all(new);
    })?;
    Ok(LegacyMove::Copied {
        from: old.to_owned(),
        to: new.to_owned(),
        old_removed: fs::remove_dir_all(old).is_ok(),
    })
}

fn copy_dir(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

/// Whether a window is actually shown to the user (visible and not minimized). Any Tauri query
/// failure (such as a window closing concurrently) counts as not shown.
pub(crate) const fn is_window_shown(
    visible: &tauri::Result<bool>,
    minimized: &tauri::Result<bool>,
) -> bool {
    matches!(visible, Ok(true)) && matches!(minimized, Ok(false))
}

#[cfg(test)]
mod tests;
