//! Constant-space duration summaries shared by the host and native target.

use std::time::Duration;

#[derive(Clone, Copy, Debug, Default)]
pub struct TimingStats {
    pub count: u64,
    pub mean_ms: f64,
    pub max_ms: f64,
}

impl TimingStats {
    pub fn observe(&mut self, duration: Duration) {
        let value = duration.as_secs_f64() * 1000.0;
        self.count += 1;
        self.mean_ms += (value - self.mean_ms) / self.count as f64;
        self.max_ms = self.max_ms.max(value);
    }
}
