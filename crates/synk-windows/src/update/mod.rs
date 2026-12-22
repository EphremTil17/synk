//! Windows updater entry point.
//!
//! Store builds (`feature = "store"`) compile only the no-op stub below — `http`, `url`, `verify`,
//! and `desktop` (including all `WinHTTP` and process-launch code) are excluded from the crate.

#[cfg(not(feature = "store"))]
mod desktop;
#[cfg(not(feature = "store"))]
pub(crate) mod http;
#[cfg(not(feature = "store"))]
pub(crate) mod url;
#[cfg(not(feature = "store"))]
pub(crate) mod verify;

#[cfg(not(feature = "store"))]
pub(crate) use desktop::*;

#[cfg(feature = "store")]
mod store {
    use std::path::Path;

    use serde::Serialize;

    /// Whether the built-in desktop updater is compiled into this build (`false` in Store builds).
    pub(crate) const UPDATER_ENABLED: bool = false;

    /// Snapshot view placeholder (`Option<UpdateView>` is always `None` in Store builds).
    #[derive(Debug, Clone, PartialEq, Eq, Serialize)]
    pub(crate) struct UpdateView;

    /// Release handle placeholder (never produced in Store builds).
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct VerifiedRelease;

    /// Persisted updater preferences (ignored in Store builds).
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct UpdatePolicy {
        pub check_on_open: bool,
        pub last_checked_unix: u64,
        pub dismissed_version: Option<String>,
    }

    /// No-op updater for Store builds: contains no network transport, no verification, and no
    /// process-launch code paths.
    pub(crate) struct UpdateManager;

    impl UpdateManager {
        pub(crate) const fn production(_data_dir: &Path, _failed_handoff: Option<&str>) -> Self {
            Self
        }

        pub(crate) const fn snapshot_view(&self) -> Option<UpdateView> {
            let _ = self;
            None
        }

        #[expect(
            clippy::missing_const_for_fn,
            reason = "matches non-const desktop UpdateManager::offered_version"
        )]
        pub(crate) fn offered_version(&self) -> Option<String> {
            let _ = self;
            None
        }

        pub(crate) const fn should_check_on_open(
            &self,
            _check_on_open: bool,
            _last_checked_unix: u64,
        ) -> bool {
            let _ = self;
            false
        }

        #[expect(
            clippy::unnecessary_wraps,
            reason = "matches desktop UpdateManager signature"
        )]
        pub(crate) fn check_on_open_if_due(
            &self,
            _data_dir: &Path,
            policy: &UpdatePolicy,
            _record_checked: impl FnOnce(u64),
        ) -> Result<bool, String> {
            let _ = (
                self,
                policy.check_on_open,
                policy.last_checked_unix,
                &policy.dismissed_version,
            );
            Ok(false)
        }

        #[expect(
            clippy::unnecessary_wraps,
            reason = "matches desktop UpdateManager signature"
        )]
        pub(crate) const fn dismiss(&self, _version: &str) -> Result<bool, String> {
            let _ = self;
            Ok(false)
        }

        pub(crate) const fn is_installing(&self) -> bool {
            let _ = self;
            false
        }

        pub(crate) fn begin_install(&self) -> Result<Option<VerifiedRelease>, String> {
            let _ = self;
            Err("No update is available.".to_owned())
        }

        pub(crate) const fn fail_install(&self, _release: &VerifiedRelease) {
            let _ = self;
        }

        pub(crate) fn run_install(
            &self,
            _data_dir: &Path,
            _release: &VerifiedRelease,
            _notify: impl Fn() + Send + Sync,
            _exit_app: impl FnOnce() + Send,
        ) -> Result<(), String> {
            let _ = self;
            Err("No update is available.".to_owned())
        }
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "matches desktop merge_dismissed_version signature"
    )]
    pub(crate) const fn merge_dismissed_version(
        _current: Option<&str>,
        _new_version: &str,
    ) -> Result<Option<String>, String> {
        Ok(None)
    }

    #[cfg(test)]
    mod tests {
        use std::sync::atomic::{AtomicBool, Ordering};

        use super::*;

        #[test]
        fn store_stub_is_a_complete_noop_with_no_network_calls() {
            const { assert!(!UPDATER_ENABLED) };
            let mgr = UpdateManager::production(Path::new("."), None);
            assert!(mgr.snapshot_view().is_none());
            assert!(mgr.offered_version().is_none());
            assert!(!mgr.should_check_on_open(true, 0));

            let recorded = AtomicBool::new(false);
            let policy = UpdatePolicy {
                check_on_open: true,
                last_checked_unix: 0,
                dismissed_version: None,
            };
            assert_eq!(
                mgr.check_on_open_if_due(Path::new("."), &policy, |_| {
                    recorded.store(true, Ordering::Relaxed);
                }),
                Ok(false)
            );
            assert!(!recorded.load(Ordering::Relaxed));
            assert_eq!(mgr.dismiss("0.5.1"), Ok(false));
            assert_eq!(merge_dismissed_version(None, "0.5.1"), Ok(None));
            assert_eq!(
                mgr.begin_install(),
                Err("No update is available.".to_owned())
            );
            assert_eq!(
                mgr.run_install(Path::new("."), &VerifiedRelease, || {}, || {}),
                Err("No update is available.".to_owned())
            );
        }
    }
}

#[cfg(feature = "store")]
pub(crate) use store::*;
