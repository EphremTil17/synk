//! Check-on-open, Ed25519-verified Windows updater (`#[cfg(not(feature = "store"))]`).
//!
//! Security boundaries:
//! - Check runs only when the main window opens, at most once per 24 hours, when
//!   `updates.check_on_open` is `true` (no background timers or tray-only checks).
//! - Every HTTPS request and redirect is pinned to GitHub's exact release hosts (`api.github.com`,
//!   `github.com`, `objects.githubusercontent.com`, `release-assets.githubusercontent.com`).
//! - Only a generic `Synk/<version>` `User-Agent` is sent; cookies and Windows auth are disabled.
//! - Downloaded installers land in `%LOCALAPPDATA%\Synk\updates` with `CREATE_NEW` random names,
//!   are verified over an open read-only share lock (`FILE_SHARE_READ` only, no write/delete),
//!   and are launched with `CreateProcessW` while that lock is held until the installer loader
//!   image is mapped. Inno Setup's loader later re-opens the setup file by path to unpack its
//!   payload; another process of the same Windows user is out of scope here, because it can
//!   already overwrite `synk-windows.exe` in the per-user install folder.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Seek, SeekFrom};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::ptr::null;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use synk_core::crypto::random_bytes;
use tracing::{debug, info, warn};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::Storage::FileSystem::{
    GetFinalPathNameByHandleW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_NAME_NORMALIZED, FILE_SHARE_READ,
};
use windows_sys::Win32::System::Threading::{
    CreateProcessW, ResumeThread, TerminateProcess, CREATE_SUSPENDED, PROCESS_INFORMATION,
    STARTUPINFOW,
};

use super::http::{
    download_to_writer, fetch_text_limited, generic_user_agent, HttpTransport, WinHttpTransport,
};
use super::url::{
    parse_release_response, PinnedHttpsUrl, SemVer, LATEST_RELEASE_URL, MAX_INSTALLER_BYTES,
    MAX_RELEASE_JSON_BYTES, MAX_SIGNATURE_BYTES,
};
use super::verify::{parse_signature_bytes, verify_reader_ed25519, UPDATE_PUBLIC_KEY};
use crate::daemon::lock;

/// Whether the built-in desktop updater is compiled into this build (`false` in Store builds).
pub(crate) const UPDATER_ENABLED: bool = true;

/// Minimum seconds between automatic check-on-open requests (24 hours).
pub(crate) const CHECK_INTERVAL_SECS: u64 = 86_400;

/// Minimum seconds before retrying after a failed automatic release check (15 minutes, in-memory).
pub(crate) const FAILED_RETRY_INTERVAL_SECS: u64 = 15 * 60;

const UPDATES_SUBDIR: &str = "updates";
const PENDING_INSTALL_FILE: &str = "pending-install.json";
const MAX_PENDING_INSTALL_BYTES: u64 = 64 * 1024;
const INNO_SILENT_ARGS: &[&str] = &[
    "/VERYSILENT",
    "/SUPPRESSMSGBOXES",
    "/NORESTART",
    "/CLOSEAPPLICATIONS",
    "/SYNKRELAUNCH=1",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum UpdateStatus {
    Available,
    Downloading,
    Ready,
    Failed,
}

/// Snapshot view of the pending update shown in the Home banner (`contract-050.md` §4).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct UpdateView {
    pub version: String,
    pub notes: String,
    pub state: UpdateStatus,
    pub progress: f32,
}

/// Wall-clock source seam for 24-hour check throttling.
pub(crate) trait Clock: Send + Sync {
    fn now_unix(&self) -> u64;
}

pub(crate) struct SystemClock;

impl Clock for SystemClock {
    fn now_unix(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    }
}

/// Persisted updater preferences from `windows.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UpdatePolicy {
    pub check_on_open: bool,
    pub last_checked_unix: u64,
    pub dismissed_version: Option<String>,
}

/// Verified installer handle held open with `FILE_SHARE_READ` only (no write, no delete)
/// from before Ed25519 verification until after `CreateProcessW` maps the installer loader image.
///
/// Threat model: another process of the same Windows user is out of scope because it can already
/// overwrite `synk-windows.exe` in the per-user install folder.
pub(crate) struct LockedVerifiedInstaller {
    pub path: PathBuf,
    pub _lock: File,
}

/// Process launch seam (`Win32InstallerLauncher` in production; mocks in unit tests).
pub(crate) trait InstallerLauncher: Send + Sync {
    fn launch_verified(&self, installer: LockedVerifiedInstaller) -> Result<(), String>;
}

pub(crate) struct Win32InstallerLauncher;

impl InstallerLauncher for Win32InstallerLauncher {
    fn launch_verified(&self, installer: LockedVerifiedInstaller) -> Result<(), String> {
        spawn_locked_executable(installer, INNO_SILENT_ARGS).map(drop)
    }
}

/// Spawn `installer.path` with `args` while holding `installer._lock` (`FILE_SHARE_READ` only)
/// across `CreateProcessW(CREATE_SUSPENDED)` -> `ResumeThread` so the loader image is mapped
/// before the handle is closed. Same-user processes are out of scope (they can already replace
/// `synk-windows.exe` in the per-user install folder).
pub(crate) fn spawn_locked_executable(
    installer: LockedVerifiedInstaller,
    args: &[&str],
) -> Result<u32, String> {
    let exe_str = installer
        .path
        .to_str()
        .ok_or_else(|| "installer path is not valid UTF-8".to_owned())?;
    if exe_str.contains('"') {
        return Err("installer path contains quotes".to_owned());
    }
    let mut cmd = format!("\"{exe_str}\"");
    for arg in args {
        cmd.push(' ');
        cmd.push_str(arg);
    }
    let wide_app = to_wide_null(exe_str);
    let mut wide_cmd = to_wide_null(&cmd);
    let si = STARTUPINFOW {
        cb: u32::try_from(size_of::<STARTUPINFOW>()).unwrap_or(0),
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();

    // SAFETY: `wide_app` and `wide_cmd` are NUL-terminated UTF-16 strings that outlive the call;
    // `si` and `pi` are valid stack structs; `installer._lock` remains open preventing writes or
    // deletes until `CreateProcessW` has mapped the verified PE image.
    let created = unsafe {
        CreateProcessW(
            wide_app.as_ptr(),
            wide_cmd.as_mut_ptr(),
            null(),
            null(),
            0,
            CREATE_SUSPENDED,
            null(),
            null(),
            &raw const si,
            &raw mut pi,
        )
    };
    if created == 0 {
        return Err(format!(
            "CreateProcessW failed: {}",
            io::Error::last_os_error()
        ));
    }
    // SAFETY: `pi.hThread` is a valid suspended thread handle from `CreateProcessW`.
    let resumed = unsafe { ResumeThread(pi.hThread) };
    let resume_err = if resumed == u32::MAX {
        let err = io::Error::last_os_error();
        // SAFETY: `pi.hProcess` is a valid handle to the suspended child; terminate it so it
        // cannot linger holding the installer lock open if `ResumeThread` failed.
        unsafe {
            TerminateProcess(pi.hProcess, 1);
        }
        Some(err)
    } else {
        None
    };
    let pid = pi.dwProcessId;
    // SAFETY: both process and thread handles came from `CreateProcessW`.
    unsafe {
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
    }
    drop(installer);
    if let Some(err) = resume_err {
        return Err(format!("ResumeThread failed: {err}"));
    }
    Ok(pid)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingInstall {
    version: String,
    notes: String,
    installer_url: String,
    installer_size: u64,
    signature_url: String,
    signature_size: u64,
}

impl PendingInstall {
    fn from_release(release: &VerifiedRelease) -> Self {
        Self {
            version: release.version.to_string(),
            notes: release.notes.clone(),
            installer_url: release.installer_url.to_string(),
            installer_size: release.installer_size,
            signature_url: release.signature_url.to_string(),
            signature_size: release.signature_size,
        }
    }

    fn into_release(self) -> Option<VerifiedRelease> {
        let version = SemVer::parse_tag(&self.version).ok()?;
        let installer_url = PinnedHttpsUrl::parse(&self.installer_url).ok()?;
        let signature_url = PinnedHttpsUrl::parse(&self.signature_url).ok()?;
        if self.installer_size == 0 || self.installer_size > MAX_INSTALLER_BYTES {
            return None;
        }
        if self.signature_size == 0 || self.signature_size > MAX_SIGNATURE_BYTES {
            return None;
        }
        Some(VerifiedRelease {
            version,
            notes: self.notes,
            installer_url,
            installer_size: self.installer_size,
            signature_url,
            signature_size: self.signature_size,
        })
    }
}

#[derive(Debug, Clone)]
struct ActiveUpdate {
    version: SemVer,
    notes: String,
    release: Option<VerifiedRelease>,
    status: UpdateStatus,
    progress: f32,
}

impl ActiveUpdate {
    const fn is_installing(&self) -> bool {
        matches!(self.status, UpdateStatus::Downloading | UpdateStatus::Ready)
    }

    fn view(&self) -> UpdateView {
        UpdateView {
            version: self.version.to_string(),
            notes: self.notes.clone(),
            state: self.status,
            progress: self.progress,
        }
    }
}

const CURRENT_VERSION: SemVer = SemVer::parse_const(synk_core::APP_VERSION);

pub(crate) use super::url::VerifiedRelease;

/// Validate `new_version` and return the canonical version string to persist if it is at least as
/// new as `current`, or `None` when `current` is already newer.
pub(crate) fn merge_dismissed_version(
    current: Option<&str>,
    new_version: &str,
) -> Result<Option<String>, String> {
    let parsed = SemVer::parse_tag(new_version)?;
    let existing = current.and_then(|v| SemVer::parse_tag(v).ok());
    if existing.is_none_or(|cur| parsed >= cur) {
        Ok(Some(parsed.to_string()))
    } else {
        Ok(None)
    }
}

/// Dependencies and state for checking, downloading, verifying, and launching Windows updates.
pub(crate) struct UpdateManager {
    current_version: SemVer,
    user_agent: String,
    public_key: [u8; 32],
    transport: Arc<dyn HttpTransport>,
    clock: Arc<dyn Clock>,
    launcher: Arc<dyn InstallerLauncher>,
    state: Mutex<Option<ActiveUpdate>>,
    /// The highest version dismissed while Synk runs, so a check already fetching cannot offer it
    /// again. Locked only while `state` is.
    dismissed: Mutex<Option<SemVer>>,
    last_failed_check_unix: Mutex<Option<u64>>,
    check_in_flight: AtomicBool,
}

impl UpdateManager {
    /// Production updater configured with `synk_core::APP_VERSION`, the committed Ed25519 key,
    /// `WinHTTP`, system clock, and Win32 `CreateProcessW`.
    ///
    /// Restores any failed silent-update hand-off (`--update-failed[=<version>]`) and sweeps
    /// leftover installer, signature, and marker files from `updates/` on every startup.
    pub(crate) fn production(data_dir: &Path, failed_handoff: Option<&str>) -> Self {
        let mgr = Self::with_deps(
            CURRENT_VERSION,
            UPDATE_PUBLIC_KEY,
            Arc::new(WinHttpTransport),
            Arc::new(SystemClock),
            Arc::new(Win32InstallerLauncher),
        );
        if let Some(failed_ver) = failed_handoff {
            let ver = (!failed_ver.is_empty()).then_some(failed_ver);
            mgr.restore_failed_handoff(data_dir, ver);
        }
        sweep_updates_dir(&updates_dir(data_dir));
        mgr
    }

    /// Restore `UpdateStatus::Failed` after a silent installer fails and restarts the previous
    /// Synk (`--update-failed[=<version>]`). Consumes any staged `pending-install.json` marker.
    pub(crate) fn restore_failed_handoff(&self, data_dir: &Path, failed_version: Option<&str>) {
        let pending_path = updates_dir(data_dir).join(PENDING_INSTALL_FILE);
        let pending_release = read_pending_install(&pending_path);
        let _ = fs::remove_file(&pending_path);

        let arg_ver = failed_version.and_then(|v| SemVer::parse_tag(v).ok());
        if let Some(release) = pending_release {
            if release.version > self.current_version
                && arg_ver.is_none_or(|v| v == release.version)
            {
                let version = release.version;
                let notes = release.notes.clone();
                *lock(&self.state) = Some(ActiveUpdate {
                    version,
                    notes,
                    release: Some(release),
                    status: UpdateStatus::Failed,
                    progress: 0.0,
                });
                return;
            }
        }
        if let Some(version) = arg_ver {
            if version > self.current_version {
                *lock(&self.state) = Some(ActiveUpdate {
                    version,
                    notes: String::new(),
                    release: None,
                    status: UpdateStatus::Failed,
                    progress: 0.0,
                });
            }
        }
    }

    pub(crate) fn with_deps(
        current_version: SemVer,
        public_key: [u8; 32],
        transport: Arc<dyn HttpTransport>,
        clock: Arc<dyn Clock>,
        launcher: Arc<dyn InstallerLauncher>,
    ) -> Self {
        Self {
            current_version,
            user_agent: generic_user_agent(&current_version.to_string()),
            public_key,
            transport,
            clock,
            launcher,
            state: Mutex::new(None),
            dismissed: Mutex::new(None),
            last_failed_check_unix: Mutex::new(None),
            check_in_flight: AtomicBool::new(false),
        }
    }

    pub(crate) fn snapshot_view(&self) -> Option<UpdateView> {
        lock(&self.state).as_ref().map(ActiveUpdate::view)
    }

    /// Whether an update is being downloaded or installed.
    pub(crate) fn is_installing(&self) -> bool {
        lock(&self.state).as_ref().is_some_and(|update| {
            matches!(
                update.status,
                UpdateStatus::Downloading | UpdateStatus::Ready
            )
        })
    }

    pub(crate) fn offered_version(&self) -> Option<String> {
        lock(&self.state).as_ref().map(|u| u.version.to_string())
    }

    /// Cheap pre-check before spawning a background release lookup on window open.
    pub(crate) fn should_check_on_open(&self, check_on_open: bool, last_checked_unix: u64) -> bool {
        let now = self.clock.now_unix();
        check_on_open
            && (is_check_due(now, last_checked_unix) || self.details_missing())
            && is_retry_allowed(now, *lock(&self.last_failed_check_unix))
    }

    /// The offered update has no cached release to install (a failed update restored without
    /// `pending-install.json`): the next check must not wait for the 24 h gate. One that succeeds
    /// ends this, whether it finds the release or not.
    fn details_missing(&self) -> bool {
        lock(&self.state)
            .as_ref()
            .is_some_and(|active| active.release.is_none())
    }

    /// Check GitHub once if `policy.check_on_open` is on, >= 24 h elapsed since
    /// `policy.last_checked_unix` (or the offered update's details are missing), no retry backoff
    /// is active (15 min after a failure), and no check is already running.
    ///
    /// Records `now` via `record_checked` only after a successful fetch and parse. A failed update
    /// without details goes away when that offers nothing newer. Returns `Ok(true)` if
    /// `snapshot_view()` changed.
    pub(crate) fn check_on_open_if_due(
        &self,
        data_dir: &Path,
        policy: &UpdatePolicy,
        record_checked: impl FnOnce(u64),
    ) -> Result<bool, String> {
        if !policy.check_on_open {
            return Ok(false);
        }
        let now = self.clock.now_unix();
        if !is_check_due(now, policy.last_checked_unix) && !self.details_missing() {
            return Ok(false);
        }
        if !is_retry_allowed(now, *lock(&self.last_failed_check_unix)) {
            return Ok(false);
        }
        if self
            .check_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Ok(false);
        }
        let _guard = InFlightReset(&self.check_in_flight);

        if lock(&self.state)
            .as_ref()
            .is_some_and(ActiveUpdate::is_installing)
        {
            return Ok(false);
        }

        sweep_updates_dir(&updates_dir(data_dir));

        let release_res = (|| -> Result<Option<VerifiedRelease>, String> {
            let url = PinnedHttpsUrl::parse(LATEST_RELEASE_URL)?;
            let json = fetch_text_limited(
                self.transport.as_ref(),
                &url,
                &self.user_agent,
                Some("application/vnd.github+json"),
                MAX_RELEASE_JSON_BYTES,
            )?;
            let dismissed = policy
                .dismissed_version
                .as_deref()
                .and_then(|v| SemVer::parse_tag(v).ok());
            parse_release_response(&json, self.current_version, dismissed)
        })();

        let release = match release_res {
            Ok(opt) => {
                *lock(&self.last_failed_check_unix) = None;
                record_checked(now);
                opt
            }
            Err(err) => {
                *lock(&self.last_failed_check_unix) = Some(now);
                return Err(err);
            }
        };

        let Some(release) = release else {
            let withdrawn = lock(&self.state).take_if(|active| active.release.is_none());
            return Ok(withdrawn.is_some());
        };

        let mut current = lock(&self.state);
        // Later may have been clicked while the release request was in flight.
        if lock(&self.dismissed).is_some_and(|version| release.version <= version) {
            return Ok(false);
        }
        if let Some(existing) = current.as_mut() {
            // An install may have started while the release request was in flight.
            if existing.is_installing() {
                return Ok(false);
            }
            if existing.version == release.version {
                if existing.release.is_none() {
                    existing.notes.clone_from(&release.notes);
                    existing.release = Some(release);
                }
                return Ok(false);
            }
        }
        *current = Some(ActiveUpdate {
            version: release.version,
            notes: release.notes.clone(),
            release: Some(release),
            status: UpdateStatus::Available,
            progress: 0.0,
        });
        drop(current);
        Ok(true)
    }

    /// Dismiss `version` (when not mid-download), returning `true` if the active banner cleared.
    pub(crate) fn dismiss(&self, version: &str) -> Result<bool, String> {
        let parsed = SemVer::parse_tag(version)?;
        let mut guard = lock(&self.state);
        let Some(active) = guard.as_ref() else {
            return Ok(false);
        };
        if active.is_installing() {
            return Err("cannot dismiss an update while it is installing".to_owned());
        }
        let mut dismissed = lock(&self.dismissed);
        *dismissed = (*dismissed).max(Some(parsed));
        drop(dismissed);
        let cleared = if active.version <= parsed {
            *guard = None;
            true
        } else {
            false
        };
        drop(guard);
        Ok(cleared)
    }

    /// Transition an `Available` or `Failed` update into `Downloading` and return the release to
    /// install, or `None` if a download is already in progress.
    pub(crate) fn begin_install(&self) -> Result<Option<VerifiedRelease>, String> {
        let mut guard = lock(&self.state);
        let active = guard
            .as_mut()
            .ok_or_else(|| "No update is available.".to_owned())?;
        let next = match active.status {
            UpdateStatus::Downloading | UpdateStatus::Ready => None,
            UpdateStatus::Available | UpdateStatus::Failed => {
                let release = active.release.clone().ok_or_else(|| {
                    "Update details are not cached. Download the release from GitHub or try again after the next update check.".to_owned()
                })?;
                active.status = UpdateStatus::Downloading;
                active.progress = 0.0;
                Some(release)
            }
        };
        drop(guard);
        Ok(next)
    }

    /// Show the install of `release` as failed, so Try again can start it again.
    pub(crate) fn fail_install(&self, release: &VerifiedRelease) {
        let mut guard = lock(&self.state);
        if let Some(active) = guard.as_mut() {
            if active.version == release.version {
                active.status = UpdateStatus::Failed;
                active.progress = 0.0;
            }
        }
    }

    /// Execute the download, Ed25519 verification, and verified hand-off synchronously.
    /// Intended to be invoked on a blocking worker thread after [`Self::begin_install`].
    pub(crate) fn run_install(
        &self,
        data_dir: &Path,
        release: &VerifiedRelease,
        notify: impl Fn() + Send + Sync,
        exit_app: impl FnOnce() + Send,
    ) -> Result<(), String> {
        self.run_install_with_hook(data_dir, release, notify, exit_app, |_| {})
    }

    /// Testable install core allowing a hook right before opening the verified read-only lock.
    pub(crate) fn run_install_with_hook(
        &self,
        data_dir: &Path,
        release: &VerifiedRelease,
        notify: impl Fn(),
        exit_app: impl FnOnce(),
        before_lock: impl FnOnce(&Path),
    ) -> Result<(), String> {
        let result = self.download_verify_launch(data_dir, release, &notify, before_lock);
        if let Err(err) = &result {
            warn!(version = %release.version, error = %err, "update install failed");
            self.fail_install(release);
            notify();
        } else {
            exit_app();
        }
        result
    }

    fn download_verify_launch(
        &self,
        data_dir: &Path,
        release: &VerifiedRelease,
        notify: &dyn Fn(),
        before_lock: impl FnOnce(&Path),
    ) -> Result<(), String> {
        // Defense in depth: require strictly newer version matching the release offered to the user.
        if release.version <= self.current_version {
            return Err(format!(
                "refused update {}: not newer than running version {}",
                release.version, self.current_version
            ));
        }
        let offered_matches = lock(&self.state)
            .as_ref()
            .is_some_and(|u| u.version == release.version);
        if !offered_matches {
            return Err(format!(
                "refused update {}: does not match the version offered to the user",
                release.version
            ));
        }

        // 1. Fetch and parse the Ed25519 signature file first.
        let sig_text = fetch_text_limited(
            self.transport.as_ref(),
            &release.signature_url,
            &self.user_agent,
            None,
            MAX_SIGNATURE_BYTES.min(release.signature_size.max(64) * 2),
        )?;
        let signature = parse_signature_bytes(sig_text.as_bytes())?;

        // 2. Prepare private per-user update folder and fresh random filename.
        let dir = ensure_private_updates_dir(data_dir)?;
        sweep_updates_dir(&dir);
        let rand_tag = hex_bytes(&random_bytes::<8>());
        let installer_path = dir.join(format!("Synk-{}-{rand_tag}.setup.exe", release.version));

        // 3. Download into a newly created file held exclusively (`share_mode(0)`).
        let download_res = (|| -> Result<(), String> {
            let mut writer = OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .share_mode(0)
                .open(&installer_path)
                .map_err(|err| format!("could not create temporary installer file: {err}"))?;

            let mut last_progress = 0.0f32;
            let mut last_emit = Instant::now();
            download_to_writer(
                self.transport.as_ref(),
                &release.installer_url,
                &self.user_agent,
                None,
                MAX_INSTALLER_BYTES,
                Some(release.installer_size),
                &mut writer,
                |written, total| {
                    let frac = total.map_or(0.0, |t| {
                        if t == 0 {
                            0.0
                        } else {
                            #[expect(
                                clippy::cast_precision_loss,
                                clippy::cast_possible_truncation,
                                reason = "progress fraction is a UI display ratio in 0.0..=1.0"
                            )]
                            {
                                (written as f64 / t as f64).clamp(0.0, 1.0) as f32
                            }
                        }
                    });
                    if (frac - last_progress).abs() >= 0.02
                        || last_emit.elapsed() >= Duration::from_millis(120)
                        || Some(written) == total
                    {
                        last_progress = frac;
                        last_emit = Instant::now();
                        {
                            let mut guard = lock(&self.state);
                            if let Some(active) = guard.as_mut() {
                                if active.version == release.version {
                                    active.progress = frac;
                                }
                            }
                        }
                        notify();
                    }
                },
            )?;
            writer
                .sync_all()
                .map_err(|err| format!("could not flush downloaded installer: {err}"))?;
            Ok(())
        })();

        if let Err(err) = download_res {
            let _ = fs::remove_file(&installer_path);
            return Err(err);
        }

        // Hook for adversarial TOCTOU tests (e.g. swapping the file before the read-only lock).
        before_lock(&installer_path);

        // 4. Open with FILE_SHARE_READ only (no write/delete), verify canonical path and Ed25519
        // signature over `synk-update-v1\n<version>\n<sha256>\n` on the exact locked handle, then
        // launch while the lock is held.
        let locked = match open_lock_and_verify(
            &dir,
            &installer_path,
            release.version,
            &signature,
            &self.public_key,
        ) {
            Ok(locked) => locked,
            Err(err) => {
                let _ = fs::remove_file(&installer_path);
                return Err(err);
            }
        };

        {
            let mut guard = lock(&self.state);
            if let Some(active) = guard.as_mut() {
                if active.version == release.version {
                    active.status = UpdateStatus::Ready;
                    active.progress = 1.0;
                }
            }
        }
        notify();

        let pending_path = dir.join(PENDING_INSTALL_FILE);
        if let Ok(json) = serde_json::to_vec(&PendingInstall::from_release(release)) {
            if let Err(err) = fs::write(&pending_path, json) {
                warn!(error = %err, "could not record pending update marker");
            }
        }

        info!(version = %release.version, "launching verified Synk installer");
        self.launcher.launch_verified(locked).inspect_err(|_| {
            let _ = fs::remove_file(&installer_path);
            let _ = fs::remove_file(&pending_path);
        })
    }
}

struct InFlightReset<'a>(&'a AtomicBool);
impl Drop for InFlightReset<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Whether a check at `now_unix` is due given `last_checked_unix`.
pub(crate) const fn is_check_due(now_unix: u64, last_checked_unix: u64) -> bool {
    if last_checked_unix == 0 {
        return true;
    }
    if now_unix < last_checked_unix {
        // Clock jumped backwards by more than one day: allow re-sync, otherwise stay quiet.
        return last_checked_unix - now_unix >= CHECK_INTERVAL_SECS;
    }
    now_unix - last_checked_unix >= CHECK_INTERVAL_SECS
}

/// Whether enough time has passed since a failed automatic check to retry (15 minutes).
const fn is_retry_allowed(now_unix: u64, last_failed_unix: Option<u64>) -> bool {
    match last_failed_unix {
        None => true,
        Some(prev) => now_unix.abs_diff(prev) >= FAILED_RETRY_INTERVAL_SECS,
    }
}

/// Folder under `data_dir` where verified update installers are staged.
pub(crate) fn updates_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(UPDATES_SUBDIR)
}

fn read_pending_install(path: &Path) -> Option<VerifiedRelease> {
    let file = File::open(path).ok()?;
    let mut raw = Vec::new();
    file.take(MAX_PENDING_INSTALL_BYTES + 1)
        .read_to_end(&mut raw)
        .ok()?;
    if raw.is_empty() || raw.len() as u64 > MAX_PENDING_INSTALL_BYTES {
        return None;
    }
    let pending: PendingInstall = serde_json::from_slice(&raw).ok()?;
    pending.into_release()
}

/// Create `data_dir/updates` and ensure `updates` is a regular directory (not a reparse point).
fn ensure_private_updates_dir(data_dir: &Path) -> Result<PathBuf, String> {
    let dir = updates_dir(data_dir);
    fs::create_dir_all(&dir).map_err(|err| format!("could not create updates folder: {err}"))?;
    let meta = fs::symlink_metadata(&dir)
        .map_err(|err| format!("could not inspect updates folder: {err}"))?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err("updates folder is not a regular directory".to_owned());
    }
    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY == 0
    {
        return Err("updates folder must not be a reparse point".to_owned());
    }
    Ok(dir)
}

/// Remove any leftover installer files in `dir`, ignoring entries currently in use.
pub(crate) fn sweep_updates_dir(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            if let Err(err) = fs::remove_file(&path) {
                debug!(path = %path.display(), error = %err, "skipped stale update file cleanup");
            }
        }
    }
}

/// Open `path` with `FILE_SHARE_READ` ONLY (forbidding writes and deletes), confirm the final
/// volume path lies inside canonical `dir`, and verify `signature` over
/// `synk-update-v1\n<version>\n<sha256>\n` hashed from the exact open handle.
pub(crate) fn open_lock_and_verify(
    dir: &Path,
    path: &Path,
    version: SemVer,
    signature: &[u8; 64],
    public_key: &[u8; 32],
) -> Result<LockedVerifiedInstaller, String> {
    let mut file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)
        .map_err(|err| format!("could not lock downloaded installer for verification: {err}"))?;

    let canonical_dir = fs::canonicalize(dir)
        .map_err(|err| format!("could not canonicalize updates folder: {err}"))?;
    let canonical_file = final_path_of_handle(file.as_raw_handle() as HANDLE)?;
    let canonical_parent = canonical_file
        .parent()
        .ok_or_else(|| "installer handle has no parent directory".to_owned())?;
    if !paths_equal_ci(canonical_parent, &canonical_dir) {
        return Err("installer resolved outside the private updates folder".to_owned());
    }

    let meta = file
        .metadata()
        .map_err(|err| format!("could not stat locked installer: {err}"))?;
    if meta.len() == 0 || meta.len() > MAX_INSTALLER_BYTES {
        return Err(format!(
            "installer size {} is outside 1..={MAX_INSTALLER_BYTES}",
            meta.len()
        ));
    }

    file.seek(SeekFrom::Start(0))
        .map_err(|err| format!("could not seek locked installer: {err}"))?;
    verify_reader_ed25519(&mut file, version, signature, public_key)?;

    Ok(LockedVerifiedInstaller {
        path: strip_verbatim_prefix(&canonical_file),
        _lock: file,
    })
}

fn final_path_of_handle(handle: HANDLE) -> Result<PathBuf, String> {
    let mut buf = vec![0u16; 32_768];
    let cap = u32::try_from(buf.len()).unwrap_or(u32::MAX);
    // SAFETY: `handle` is an open file handle and `buf` has `cap` wide characters.
    let len =
        unsafe { GetFinalPathNameByHandleW(handle, buf.as_mut_ptr(), cap, FILE_NAME_NORMALIZED) };
    if len == 0 || len as usize >= buf.len() {
        return Err(format!(
            "GetFinalPathNameByHandleW failed: {}",
            io::Error::last_os_error()
        ));
    }
    Ok(PathBuf::from(OsString::from_wide(&buf[..len as usize])))
}

fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        if rest.as_bytes().get(1) == Some(&b':') {
            return PathBuf::from(rest);
        }
    }
    path.to_owned()
}

fn paths_equal_ci(a: &Path, b: &Path) -> bool {
    a.to_string_lossy()
        .eq_ignore_ascii_case(&b.to_string_lossy())
}

fn hex_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn to_wide_null(s: &str) -> Vec<u16> {
    OsString::from(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
