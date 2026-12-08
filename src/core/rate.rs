//! Live speed from byte counters: a time-aware exponential
//! average. dt comes from the real clock, never a clamped
//! nominal interval, so a late poll cannot invent a speed.

pub struct RateMeter {
    smooth: f64,
    last: Option<(std::time::Instant, u64)>,
    tau: f64,
}

impl Default for RateMeter {
    fn default() -> Self {
        Self::new(0.8)
    }
}

impl RateMeter {
    pub fn new(tau_secs: f64) -> Self {
        Self { smooth: 0.0, last: None, tau: tau_secs }
    }

    /// Feed the cumulative byte counter; returns bytes/sec.
    pub fn feed(&mut self, now: std::time::Instant, total: u64) -> f64 {
        if let Some((t0, c0)) = self.last {
            let dt = now.duration_since(t0).as_secs_f64();
            if dt > 0.02 {
                let inst = total.saturating_sub(c0) as f64 / dt;
                let a = 1.0 - (-dt / self.tau).exp();
                self.smooth += a * (inst - self.smooth);
                self.last = Some((now, total));
            }
        } else {
            self.last = Some((now, total));
        }
        self.smooth
    }

    pub fn value(&self) -> f64 {
        self.smooth
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn steady_rate_converges() {
        let t0 = Instant::now();
        let mut m = RateMeter::new(0.8);
        let mut total = 0u64;
        for i in 1..=40 {
            total += 50_000; // 100 KB/s at 500 ms steps
            m.feed(t0 + Duration::from_millis(500 * i), total);
        }
        assert!((m.value() - 100_000.0).abs() < 1000.0);
    }

    #[test]
    fn late_poll_uses_real_dt() {
        let t0 = Instant::now();
        let mut m = RateMeter::new(0.8);
        m.feed(t0, 0);
        // 2 seconds late with 200 KB: still 100 KB/s, not 400.
        let v = m.feed(t0 + Duration::from_secs(2), 200_000);
        assert!(v < 110_000.0);
    }

    #[test]
    fn idle_decays() {
        let t0 = Instant::now();
        let mut m = RateMeter::new(0.8);
        m.feed(t0, 0);
        m.feed(t0 + Duration::from_millis(500), 100_000);
        for i in 2..=20 {
            m.feed(t0 + Duration::from_millis(500 * i), 100_000);
        }
        assert!(m.value() < 1000.0);
    }
}