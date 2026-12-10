//! Unified configurable logging & bug-report branch shared across Windows and Android.
//!
//! Features:
//! - Live runtime log-level switching (`set_runtime_level`) via `tracing_subscriber::reload`
//! - Bounded rotating log file (`synk.log` -> `synk.log.prev` at 2 MiB, zero disk bloat)
//! - Console output only in debug builds or when stdout is a terminal
//! - Diagnostic bug-report builder that masks IP addresses and long hex strings (fingerprints)

pub mod file_sink;
pub mod report;

use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::OnceLock;

use tracing_subscriber::filter::Targets;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::reload;
use tracing_subscriber::util::SubscriberInitExt;

use crate::config::LogConfig;
use file_sink::RotatingFileWriter;

type ReloadHandle = reload::Handle<Targets, tracing_subscriber::Registry>;

static RELOAD_HANDLE: OnceLock<ReloadHandle> = OnceLock::new();
static LOG_FILE_PATH: OnceLock<PathBuf> = OnceLock::new();

/// Initialize the global Synk logger (terminal when one exists, plus an optional bounded rotating
/// file log at `log_path`).
///
/// Safe to call more than once (subsequent calls become no-ops).
pub fn init_logging_with_file(config: &LogConfig, log_path: Option<PathBuf>) {
    if RELOAD_HANDLE.get().is_some() {
        return;
    }

    let filter = build_env_filter(&config.level);
    let (filter_layer, handle) = reload::Layer::new(filter);

    let stdout_is_terminal = std::io::stdout().is_terminal();
    let console_layer = (cfg!(debug_assertions) || stdout_is_terminal).then(|| {
        tracing_subscriber::fmt::layer()
            .with_ansi(config.color && stdout_is_terminal)
            .with_target(config.show_targets)
            .with_file(config.show_targets)
            .with_line_number(config.show_targets)
            .compact()
    });

    let file_layer = log_path.map(|path| {
        let _ = LOG_FILE_PATH.set(path.clone());
        let writer = RotatingFileWriter::new(path);
        tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_target(true)
            .with_file(true)
            .with_line_number(true)
            .with_writer(writer)
    });

    let init_ok = tracing_subscriber::registry()
        .with(filter_layer)
        .with(console_layer)
        .with(file_layer)
        .try_init()
        .is_ok();

    if init_ok {
        let _ = RELOAD_HANDLE.set(handle);
    }
}

/// Register a custom reload handle + log path (used by `synk-ffi` when attaching `tracing-android`).
pub fn register_external_logger(handle: ReloadHandle, log_path: PathBuf) {
    let _ = RELOAD_HANDLE.set(handle);
    let _ = LOG_FILE_PATH.set(log_path);
}

/// Dynamically change log verbosity at runtime without restarting the application.
pub fn set_runtime_level(level: &str) -> bool {
    let directive = make_directive(level);
    let Ok(new_filter) = directive.parse::<Targets>() else {
        return false;
    };
    if let Some(handle) = RELOAD_HANDLE.get() {
        return handle.reload(new_filter).is_ok();
    }
    false
}

/// Return the active persistent log file path if file logging was initialized.
pub fn current_log_file() -> Option<PathBuf> {
    LOG_FILE_PATH.get().cloned()
}

/// Build the level filter: `RUST_LOG` when it holds valid `target=level` directives, else
/// `config_level`.
///
/// Noisy third-party JNI/TLS trace spam is suppressed unless explicitly requested. The result is a
/// `Targets` filter, not an `EnvFilter`.
pub fn build_env_filter(config_level: &str) -> Targets {
    if let Ok(env_value) = std::env::var("RUST_LOG") {
        let env_value = env_value.trim();
        if !env_value.is_empty() {
            if let Ok(parsed) = env_value.parse() {
                return parsed;
            }
        }
    }

    make_directive(config_level)
        .parse()
        .unwrap_or_else(|_| Targets::new().with_default(tracing::Level::INFO))
}

fn make_directive(level: &str) -> String {
    let clean = level.trim().to_ascii_lowercase();
    match clean.as_str() {
        "trace" => "trace,jni=warn".to_string(),
        "debug" => "debug,jni=warn,rustls=info".to_string(),
        "warn" => "warn".to_string(),
        "error" => "error".to_string(),
        _ => "info,jni=warn,rustls=warn".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initializes_and_reloads_level_safely() {
        let cfg = LogConfig {
            level: "info".to_string(),
            color: true,
            show_targets: true,
        };
        init_logging_with_file(&cfg, None);
        init_logging_with_file(&cfg, None);
        assert!(set_runtime_level("info"));
        assert!(!tracing::enabled!(tracing::Level::DEBUG));
        assert!(tracing::enabled!(tracing::Level::INFO));
        assert!(set_runtime_level("debug"));
        assert!(tracing::enabled!(tracing::Level::DEBUG));
        assert!(set_runtime_level("error"));
        assert!(!tracing::enabled!(tracing::Level::INFO));
        assert!(set_runtime_level("info"));
    }
}
