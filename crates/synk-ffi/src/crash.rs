//! The engine's panic report: every panic, caught at the JNI boundary or not, is written to the
//! engine's log with the app version and build commit, where it happened, and a backtrace that can
//! be read without symbols. The shipped `libsynk_ffi.so` is stripped, so each frame is recorded as
//! its library and the offset of its return address from that library's load base; frames in
//! `libsynk_ffi.so` resolve offline with `llvm-addr2line -fipe <unstripped libsynk_ffi.so>
//! <offset - 1>` (the frame before the return address is the call).

use std::fmt::Write;

/// One stack frame: a return address and the object it lies in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Frame {
    pub ip: usize,
    /// Load base and file name of the library holding `ip`; `None` when the loader does not know.
    pub library: Option<(usize, String)>,
}

/// The report for a panic with `message` at `location` on `thread`, over `frames`.
pub(crate) fn report(message: &str, location: &str, thread: &str, frames: &[Frame]) -> String {
    let mut out = format!(
        "panic: {message}\n  at {location} on thread {thread}\n  Synk {} commit {}\n",
        synk_core::APP_VERSION,
        if synk_core::BUILD_COMMIT.is_empty() {
            "unknown"
        } else {
            synk_core::BUILD_COMMIT
        },
    );
    if frames.is_empty() {
        out.push_str("  backtrace: unavailable on this platform\n");
        return out;
    }
    out.push_str("  backtrace (library+offset of each return address):\n");
    for (index, frame) in frames.iter().enumerate() {
        let _ = match &frame.library {
            Some((base, path)) => {
                let name = path.rsplit('/').next().unwrap_or(path);
                writeln!(
                    out,
                    "    #{index:02} {name}+{:#x}",
                    frame.ip.wrapping_sub(*base)
                )
            }
            None => writeln!(out, "    #{index:02} {:#x} (no library)", frame.ip),
        };
    }
    out
}

/// Log every panic of this process with `report`. The first call installs the hook; later calls
/// do nothing.
#[cfg(target_os = "android")]
pub(crate) fn install() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        std::panic::set_hook(Box::new(|info| {
            let message = info.payload_as_str().unwrap_or("(no message)");
            let location = info
                .location()
                .map_or_else(|| "(unknown)".to_owned(), ToString::to_string);
            let thread = std::thread::current();
            let report = report(
                message,
                &location,
                thread.name().unwrap_or("(unnamed)"),
                &unwind::capture(),
            );
            tracing::error!(target: "synk::panic", "{report}");
        }));
    });
}

#[cfg(target_os = "android")]
mod unwind {
    use std::ffi::{c_int, c_void, CStr};

    use super::Frame;

    /// Frames recorded per panic, from the panic machinery inwards.
    const MAX_FRAMES: usize = 64;

    /// `_URC_NO_REASON`: keep unwinding. `_URC_END_OF_STACK`: stop.
    const KEEP_GOING: c_int = 0;
    const STOP: c_int = 5;

    extern "C" {
        fn _Unwind_Backtrace(
            trace: extern "C" fn(*mut c_void, *mut c_void) -> c_int,
            data: *mut c_void,
        ) -> c_int;
        fn _Unwind_GetIP(context: *mut c_void) -> usize;
    }

    extern "C" fn collect(context: *mut c_void, data: *mut c_void) -> c_int {
        // SAFETY: `data` is the `Vec<usize>` `capture` passes, alive for the whole walk.
        let ips = unsafe { &mut *data.cast::<Vec<usize>>() };
        // SAFETY: `context` is the unwinder's context for the frame being visited.
        let ip = unsafe { _Unwind_GetIP(context) };
        if ip != 0 {
            ips.push(ip);
        }
        if ips.len() < MAX_FRAMES {
            KEEP_GOING
        } else {
            STOP
        }
    }

    /// The current thread's frames, each with the library the loader maps it to.
    pub(super) fn capture() -> Vec<Frame> {
        let mut ips: Vec<usize> = Vec::with_capacity(MAX_FRAMES);
        // SAFETY: `collect` only touches `ips` through the pointer passed here.
        unsafe { _Unwind_Backtrace(collect, (&raw mut ips).cast()) };
        ips.into_iter()
            .map(|ip| {
                // SAFETY: zeroed `Dl_info` is valid; `dladdr` only reads the address.
                let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
                // SAFETY: `info` is a valid out pointer.
                let found = unsafe { libc::dladdr(ip as *const c_void, &raw mut info) } != 0;
                let library = (found && !info.dli_fname.is_null()).then(|| {
                    // SAFETY: the loader returns a NUL-terminated path that lives as long as the
                    // library stays loaded.
                    let path = unsafe { CStr::from_ptr(info.dli_fname) };
                    (info.dli_fbase as usize, path.to_string_lossy().into_owned())
                });
                Frame { ip, library }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_report_carries_version_commit_location_and_library_offsets() {
        let frames = [
            Frame {
                ip: 0x7a00_1234,
                library: Some((0x7a00_0000, "/data/app/~~x/lib/arm64/libsynk_ffi.so".into())),
            },
            Frame {
                ip: 0x7b00_0010,
                library: Some((
                    0x7b00_0000,
                    "/apex/com.android.runtime/lib64/bionic/libc.so".into(),
                )),
            },
            Frame {
                ip: 0xdead,
                library: None,
            },
        ];
        let text = report(
            "index out of bounds",
            "crates/synk-ffi/src/engine.rs:42:7",
            "synk-engine",
            &frames,
        );
        let commit = if synk_core::BUILD_COMMIT.is_empty() {
            "unknown"
        } else {
            synk_core::BUILD_COMMIT
        };
        assert_eq!(
            text,
            format!(
                "panic: index out of bounds\n  at crates/synk-ffi/src/engine.rs:42:7 on thread \
                 synk-engine\n  Synk {} commit {commit}\n  backtrace (library+offset of each \
                 return address):\n    #00 libsynk_ffi.so+0x1234\n    #01 libc.so+0x10\n    \
                 #02 0xdead (no library)\n",
                synk_core::APP_VERSION
            )
        );
    }

    #[test]
    fn without_frames_the_report_says_so() {
        assert!(report("m", "f.rs:1:1", "t", &[])
            .ends_with("backtrace: unavailable on this platform\n"));
    }
}
