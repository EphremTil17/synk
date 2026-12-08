use crate::runner::SweepMetrics;

/// Render a clean ASCII table and recommend the safest high-rate polling target.
pub fn print_report(results: &[SweepMetrics], send_input_enabled: bool) {
    println!();
    println!("Synk Input Pipeline Benchmark (ChaCha20-Poly1305 UDP + Binary Codec)");
    println!(
        "Win32 SendInput kernel path: {}",
        if send_input_enabled { "ENABLED (0-delta)" } else { "SKIPPED" }
    );
    println!("------------------------------------------------------------------------------------------------------");
    println!(
        "{:>8} | {:>9} | {:>11} | {:>7} | {:>8} | {:>8} | {:>8} | {:>8} | {:>8}",
        "Target", "Achieved", "Recv/Sent", "Drop %", "p50 (us)", "p95 (us)", "p99 (us)", "Max (us)", "SendIn"
    );
    println!("------------------------------------------------------------------------------------------------------");

    for r in results {
        println!(
            "{:>5} Hz | {:>6.1} Hz | {:>5}/{:<5} | {:>6.2}% | {:>8} | {:>8} | {:>8} | {:>8} | {:>8}",
            r.target_hz,
            r.achieved_hz,
            r.received_count,
            r.sent_count,
            r.drop_pct,
            r.p50_us,
            r.p95_us,
            r.p99_us,
            r.max_us,
            r.os_inject_ok
        );
    }
    println!("------------------------------------------------------------------------------------------------------");

    let recommended = pick_recommended_rate(results);
    println!(
        "Recommended Windows host ceiling: {} Hz (comfortable LAN/phone default: {} Hz)",
        recommended,
        recommended.min(240)
    );
    println!();
}

/// Select the highest rate with 0% drop and p99 latency under 2,000 us (2 ms).
pub fn pick_recommended_rate(results: &[SweepMetrics]) -> u16 {
    let mut best = 120u16;
    for r in results {
        if r.drop_pct == 0.0 && r.p99_us < 2_000 {
            best = r.target_hz;
        }
    }
    best
}
