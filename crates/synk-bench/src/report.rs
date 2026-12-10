//! The sweep table.

use crate::sweep::Step;

pub(crate) fn print_sweep(steps: &[Step], inject: bool) {
    println!();
    println!("host-side processing cost on loopback: UDP + AEAD + replay + HostInputProcessor + SendInput");
    println!(
        "SendInput: {}. Latency = send instant -> end of the inject call for that packet's burst.",
        if inject {
            "real (alternating +8/-8 motion units, +-2 px per packet; pointer acceleration may leave the cursor a few px from where it started)"
        } else {
            "skipped (counting sink)"
        }
    );
    println!("{}", "-".repeat(121));
    println!(
        "{:>7} | {:>6} | {:>6} | {:>5} | {:>5} | {:>9} | {:>9} | {:>9} | {:>9} | {:>11} | {:>6} | note",
        "rate", "sent", "recv", "lost", "reord", "p50 us", "p99 us", "p99.9 us", "max us", "pace p99 us", "fails"
    );
    println!("{}", "-".repeat(121));
    for s in steps {
        let row = format!(
            "{:>4} Hz | {:>6} | {:>6} | {:>5} | {:>5} | {:>9} | {:>9} | {:>9} | {:>9} | {:>11} | {:>6} | {}",
            s.hz,
            s.sent,
            s.received,
            s.lost,
            s.reordered,
            us(s.p50_ns),
            us(s.p99_ns),
            s.p999_ns.map_or_else(|| "-".to_string(), us),
            us(s.max_ns),
            us(s.pacing_p99_ns),
            s.inject_failures,
            if s.pacing_limited { "pacing-limited" } else { "" },
        );
        println!("{}", row.trim_end());
    }
    println!("{}", "-".repeat(121));
    println!("Loopback numbers say nothing about Wi-Fi latency. Real phone-to-cursor latency needs a camera or photodiode.");
    println!();
}

/// Nanoseconds as microseconds with one decimal.
#[expect(
    clippy::cast_precision_loss,
    reason = "nanosecond counts stay far below 2^52 (about 52 days)"
)]
pub(crate) fn us(ns: u64) -> String {
    format!("{:.1}", ns as f64 / 1000.0)
}
