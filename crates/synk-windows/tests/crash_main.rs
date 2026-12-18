//! P7: Synk's panic hook in processes of their own. libtest runs every test on a thread of its
//! own, so this test has no harness: run as the parent it starts itself as children that install
//! the hook and panic on the main thread, panic on a named thread, or end cleanly, and then checks
//! what each child left behind.

#[path = "../src/crash.rs"]
mod crash;

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::{env, fs, thread};

const CHILD_DIR: &str = "SYNK_CRASH_TEST_DIR";
const CHILD_MODE: &str = "SYNK_CRASH_TEST_MODE";

fn main() -> ExitCode {
    if let Some(dir) = env::var_os(CHILD_DIR) {
        child(&PathBuf::from(dir));
        return ExitCode::SUCCESS;
    }
    let mut problems = String::new();
    for (mode, check) in [
        ("main", check_main as fn(&Path) -> Result<(), String>),
        ("thread", check_thread),
        ("clean", check_clean),
    ] {
        let dir = env::temp_dir().join(format!("synk-crash-{mode}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let checked = fs::create_dir_all(&dir)
            .map_err(|err| err.to_string())
            .and_then(|()| check(&dir));
        let _ = fs::remove_dir_all(&dir);
        if let Err(problem) = checked {
            problems.push_str(mode);
            problems.push_str(": ");
            problems.push_str(&problem);
            problems.push('\n');
        }
    }
    if problems.is_empty() {
        return ExitCode::SUCCESS;
    }
    let _ = std::io::Write::write_all(&mut std::io::stderr(), problems.as_bytes());
    ExitCode::FAILURE
}

/// What a child does, by `CHILD_MODE`.
fn child(dir: &Path) {
    crash::install(dir.join("synk.log"));
    match env::var(CHILD_MODE).as_deref() {
        Ok("main") => {
            assert_eq!(thread::current().name(), Some("main"));
            panic!("boom on the main thread");
        }
        Ok("thread") => {
            let joined = thread::Builder::new()
                .name("synk-input".into())
                .spawn(|| panic!("boom on the input thread"))
                .map(thread::JoinHandle::join);
            assert!(matches!(joined, Ok(Err(_))));
            std::process::exit(3);
        }
        _ => {}
    }
}

fn run_child(dir: &Path, mode: &str) -> Result<Option<i32>, String> {
    let exe = env::current_exe().map_err(|err| err.to_string())?;
    Command::new(exe)
        .env(CHILD_DIR, dir)
        .env(CHILD_MODE, mode)
        .output()
        .map(|out| out.status.code())
        .map_err(|err| err.to_string())
}

/// The log and the marker both hold the message, the location, the thread and a symbolised
/// backtrace; the marker is seen until it is dismissed.
fn check_logged(dir: &Path, message: &str, thread: &str, frame: &str) -> Result<(), String> {
    let log_file = dir.join("synk.log");
    let marker = crash::marker_for(&log_file);
    for path in [&log_file, &marker] {
        let text = fs::read_to_string(path).map_err(|err| format!("{}: {err}", path.display()))?;
        let backtrace = text.split("Backtrace:\n").nth(1).unwrap_or("");
        let found = text.contains(&format!("Panic: {message}"))
            && text.contains("Location: ")
            && text.contains("crash_main.rs:")
            && text.contains(&format!("Thread: {thread}"))
            && text.contains("crash_main-")
            && text.contains(".exe+0x")
            && backtrace.contains(frame);
        if !found {
            return Err(format!("{} is incomplete:\n{text}", path.display()));
        }
    }
    if !crash::crashed_last_run(&marker) {
        return Err("the marker is not seen".into());
    }
    crash::dismiss(&marker).map_err(|err| err.to_string())?;
    if crash::crashed_last_run(&marker) {
        return Err("the marker survived its dismissal".into());
    }
    Ok(())
}

fn check_main(dir: &Path) -> Result<(), String> {
    match run_child(dir, "main")? {
        Some(101) => check_logged(dir, "boom on the main thread", "main", "crash_main::child"),
        other => Err(format!("the child ended with {other:?}, not a panic")),
    }
}

fn check_thread(dir: &Path) -> Result<(), String> {
    match run_child(dir, "thread")? {
        Some(3) => check_logged(
            dir,
            "boom on the input thread",
            "synk-input",
            "crash_main::child",
        ),
        other => Err(format!("the child ended with {other:?}")),
    }
}

fn check_clean(dir: &Path) -> Result<(), String> {
    match run_child(dir, "clean")? {
        Some(0) if !crash::crashed_last_run(&crash::marker_for(&dir.join("synk.log"))) => {
            if crash::app_identity().version.is_empty() {
                return Err("no version".into());
            }
            Ok(())
        }
        other => Err(format!("ended with {other:?} or left a marker")),
    }
}
