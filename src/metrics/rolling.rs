use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Samples recorded within the last `window`, pruned lazily on every record and read.
/// Typed readers are defined per sample type below.
pub struct RollingWindow<T: Copy> {
    window: Duration,
    samples: Mutex<VecDeque<(Instant, T)>>,
}

impl<T: Copy> RollingWindow<T> {
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            samples: Mutex::new(VecDeque::new()),
        }
    }

    pub fn record(&self, value: T) {
        let now = Instant::now();
        let mut samples = self.samples.lock().unwrap();
        samples.push_back((now, value));
        self.prune(&mut samples, now);
    }

    fn pruned_samples(&self) -> MutexGuard<'_, VecDeque<(Instant, T)>> {
        let mut samples = self.samples.lock().unwrap();
        self.prune(&mut samples, Instant::now());
        samples
    }

    fn prune(&self, samples: &mut VecDeque<(Instant, T)>, now: Instant) {
        let cutoff = now.checked_sub(self.window).unwrap_or(now);
        while samples
            .front()
            .is_some_and(|(recorded_at, _)| *recorded_at < cutoff)
        {
            samples.pop_front();
        }
    }
}

impl RollingWindow<f64> {
    pub fn average_seconds(&self) -> Option<f64> {
        let samples = self.pruned_samples();
        if samples.is_empty() {
            return None;
        }
        let sum: f64 = samples.iter().map(|(_, secs)| secs).sum();
        Some(sum / samples.len() as f64)
    }
}

impl RollingWindow<u64> {
    pub fn bytes_per_sec(&self) -> f64 {
        let samples = self.pruned_samples();
        let total_bytes: u64 = samples.iter().map(|(_, bytes)| bytes).sum();
        let window_secs = self.window.as_secs_f64();
        if window_secs <= 0.0 {
            return 0.0;
        }
        total_bytes as f64 / window_secs
    }
}

impl RollingWindow<()> {
    pub fn ops_per_sec(&self) -> f64 {
        let samples = self.pruned_samples();
        let window_secs = self.window.as_secs_f64();
        if window_secs <= 0.0 {
            return 0.0;
        }
        samples.len() as f64 / window_secs
    }
}
