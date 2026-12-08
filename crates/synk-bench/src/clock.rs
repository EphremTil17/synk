use std::time::Instant;

/// High-resolution monotonic microsecond clock shared between benchmark sender and receiver.
#[derive(Debug, Clone, Copy)]
pub struct BenchClock {
    epoch: Instant,
}

impl BenchClock {
    pub fn start() -> Self {
        Self {
            epoch: Instant::now(),
        }
    }

    pub fn now_us(&self) -> u64 {
        self.epoch.elapsed().as_micros() as u64
    }
}
