//! Order statistics and sequence accounting shared by the sweep and the remote listener.

/// Samples needed before p99.9 means anything.
const MIN_SAMPLES_P999: usize = 5000;

/// Nearest-rank percentile of an ascending slice; `permille` is 500 for p50, 999 for p99.9.
pub(crate) fn percentile(sorted: &[u64], permille: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let rank = (sorted.len() * permille).div_ceil(1000);
    sorted[rank.max(1) - 1]
}

/// p99.9, or `None` when there are too few samples for it to be more than the maximum.
pub(crate) fn p999(sorted: &[u64]) -> Option<u64> {
    (sorted.len() >= MIN_SAMPLES_P999).then(|| percentile(sorted, 999))
}

/// A step is pacing-limited when its p99 pacing error exceeds 10% of the send interval.
pub(crate) const fn pacing_limited(pacing_p99_ns: u64, interval_ns: u64) -> bool {
    pacing_p99_ns.saturating_mul(10) > interval_ns
}

/// Counts received, lost and reordered datagrams from the sequence numbers that arrive.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SeqTracker {
    first: u64,
    highest: u64,
    pub received: u64,
    /// Sequence numbers skipped over and not (yet) seen. A late arrival takes its gap back.
    pub lost: u64,
    /// Datagrams that arrived after a higher sequence number.
    pub reordered: u64,
}

impl SeqTracker {
    /// The first sequence number seen is the baseline: nothing before it counts as lost, and a late
    /// arrival from before it takes no gap back.
    pub(crate) const fn record(&mut self, seq: u64) {
        self.received += 1;
        if self.first == 0 {
            self.first = seq;
        }
        if seq > self.highest {
            if self.highest != 0 {
                self.lost += seq - self.highest - 1;
            }
            self.highest = seq;
        } else {
            self.reordered += 1;
            if seq > self.first {
                self.lost = self.lost.saturating_sub(1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(seqs: &[u64]) -> SeqTracker {
        let mut t = SeqTracker::default();
        for &s in seqs {
            t.record(s);
        }
        t
    }

    #[test]
    fn percentiles_use_nearest_rank() {
        let v: Vec<u64> = (1..=100).collect();
        assert_eq!(percentile(&v, 500), 50);
        assert_eq!(percentile(&v, 990), 99);
        assert_eq!(percentile(&v, 1000), 100);
        assert_eq!(percentile(&[7], 990), 7);
        assert_eq!(percentile(&[], 500), 0);
    }

    #[test]
    fn p999_needs_five_thousand_samples() {
        let few: Vec<u64> = (0..4999).collect();
        assert_eq!(p999(&few), None);
        let enough: Vec<u64> = (1..=5000).collect();
        assert_eq!(p999(&enough), Some(4995));
    }

    #[test]
    fn gaps_and_late_arrivals_are_counted() {
        let t = track(&[1, 2, 4, 3, 6]);
        assert_eq!((t.received, t.lost, t.reordered), (5, 1, 1));
        let t = track(&[1, 2, 3]);
        assert_eq!((t.lost, t.reordered), (0, 0));
        let t = track(&[10, 11, 14]);
        assert_eq!((t.lost, t.reordered), (2, 0));
    }

    #[test]
    fn a_late_packet_from_before_the_baseline_does_not_cancel_a_real_loss() {
        let t = track(&[2, 4, 1]);
        assert_eq!((t.received, t.lost, t.reordered), (3, 1, 1));
        let t = track(&[5, 7, 3]);
        assert_eq!((t.lost, t.reordered), (1, 1));
        let t = track(&[3, 5, 4]);
        assert_eq!((t.lost, t.reordered), (0, 1));
    }

    #[test]
    fn pacing_limit_is_ten_percent_of_the_interval() {
        assert!(!pacing_limited(100_000, 1_000_000));
        assert!(pacing_limited(100_001, 1_000_000));
    }
}
