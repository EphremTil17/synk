//! `synk-bench`: empirical input-pipeline benchmark for Synk.
//!
//! Sweeps synthetic encrypted UDP pointer packets from 60 Hz up to 1000 Hz
//! through ChaCha20-Poly1305 + ReplayWindow + Win32 `SendInput` to determine
//! the real host latency envelope before tuning Android touch transmission.

mod clock;
mod report;
mod runner;
mod win_inject;

use synk_core::config::LogConfig;
use synk_core::logging::init_logging;
use tracing::info;

const POLLING_RATES_HZ: &[u16] = &[60, 120, 240, 500, 1000];
const STEP_DURATION_MS: u64 = 600;

#[tokio::main]
async fn main() {
    init_logging(&LogConfig {
        level: "info".to_string(),
        color: true,
        show_targets: false,
    });

    let no_inject = std::env::args().any(|arg| arg == "--no-inject");
    let exercise_send_input = !no_inject;

    info!(
        send_input = exercise_send_input,
        "starting Synk polling-rate sweep ({:?} Hz)", POLLING_RATES_HZ
    );

    let mut results = Vec::with_capacity(POLLING_RATES_HZ.len());
    for &hz in POLLING_RATES_HZ {
        match runner::run_sweep(hz, STEP_DURATION_MS, exercise_send_input).await {
            Ok(metrics) => results.push(metrics),
            Err(err) => {
                eprintln!("benchmark sweep failed at {hz} Hz: {err}");
                std::process::exit(1);
            }
        }
    }

    report::print_report(&results, exercise_send_input);
}
