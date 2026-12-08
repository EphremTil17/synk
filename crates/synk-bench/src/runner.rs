use std::time::Duration;

use synk_core::crypto::{ReplayWindow, UdpSessionKey};
use synk_core::error::SynkResult;
use synk_core::protocol::InputDatagram;
use synk_core::transport::EncryptedUdpChannel;

use crate::clock::BenchClock;
use crate::win_inject::inject_zero_delta_mouse;

/// Aggregated statistics for a single polling-rate sweep step.
#[derive(Debug, Clone)]
pub struct SweepMetrics {
    pub target_hz: u16,
    pub sent_count: u64,
    pub received_count: u64,
    pub drop_pct: f64,
    pub achieved_hz: f64,
    pub p50_us: u64,
    pub p95_us: u64,
    pub p99_us: u64,
    pub max_us: u64,
    pub os_inject_ok: u64,
}

/// Execute an end-to-end encrypted UDP + Win32 `SendInput` sweep at `target_hz`.
pub async fn run_sweep(
    target_hz: u16,
    duration_ms: u64,
    exercise_send_input: bool,
) -> SynkResult<SweepMetrics> {
    let key = UdpSessionKey::generate();
    let receiver = EncryptedUdpChannel::bind("127.0.0.1:0".parse().unwrap(), &key)?;
    let sender = EncryptedUdpChannel::bind("127.0.0.1:0".parse().unwrap(), &key)?;
    let target_addr = receiver.local_addr()?;

    let total_packets = ((u64::from(target_hz) * duration_ms) / 1000).max(10);
    let interval_us = 1_000_000u64 / u64::from(target_hz);
    let clock = BenchClock::start();

    let recv_handle = tokio::spawn(async move {
        let mut replay = ReplayWindow::new();
        let mut latencies_us = Vec::with_capacity(total_packets as usize);
        let mut os_inject_ok: u64 = 0;

        loop {
            let recv_fut = receiver.recv_input(&mut replay);
            match tokio::time::timeout(Duration::from_millis(250), recv_fut).await {
                Ok(Ok((_seq, _from, pkt))) => {
                    if exercise_send_input && inject_zero_delta_mouse() {
                        os_inject_ok += 1;
                    }
                    let now_us = clock.now_us();
                    let e2e_us = now_us.saturating_sub(pkt.timestamp_us);
                    latencies_us.push(e2e_us);
                    if latencies_us.len() as u64 >= total_packets {
                        break;
                    }
                }
                Ok(Err(_)) => continue,
                Err(_) => break,
            }
        }

        (latencies_us, os_inject_ok)
    });

    let start_us = clock.now_us();
    for i in 0..total_packets {
        let scheduled_us = start_us + i * interval_us;
        // High-precision hybrid wait: yield while far, spin only for final ~400us so timing is exact.
        loop {
            let now = clock.now_us();
            if now >= scheduled_us {
                break;
            }
            let remaining = scheduled_us - now;
            if remaining > 1_500 {
                tokio::time::sleep(Duration::from_micros(remaining - 1_000)).await;
            } else {
                std::hint::spin_loop();
            }
        }

        let pkt = InputDatagram::pointer_move(clock.now_us(), 1, -1);
        sender.send_input(target_addr, &pkt).await?;
    }
    let elapsed_us = clock.now_us().saturating_sub(start_us).max(1);

    let (mut latencies_us, os_inject_ok) = recv_handle
        .await
        .expect("benchmark receiver task should not panic");

    latencies_us.sort_unstable();
    let received_count = latencies_us.len() as u64;
    let dropped = total_packets.saturating_sub(received_count);
    let drop_pct = (dropped as f64 / total_packets as f64) * 100.0;
    let achieved_hz = (received_count as f64) / (elapsed_us as f64 / 1_000_000.0);

    Ok(SweepMetrics {
        target_hz,
        sent_count: total_packets,
        received_count,
        drop_pct,
        achieved_hz,
        p50_us: percentile(&latencies_us, 50.0),
        p95_us: percentile(&latencies_us, 95.0),
        p99_us: percentile(&latencies_us, 99.0),
        max_us: *latencies_us.last().unwrap_or(&0),
        os_inject_ok,
    })
}

fn percentile(sorted: &[u64], pct: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((pct / 100.0) * (sorted.len() - 1) as f64).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}
