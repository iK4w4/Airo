//! The Latency Guard: while Focus is on, watch how much delay
//! the load adds and trim the background budget until ping
//! recovers. A pure state machine; the probe thread feeds it.

pub struct Guard {
    mult: f32,
    ring: [f32; 6],
    n: usize,
    last_cut_ms: u64,
    last_sample_ms: Option<u64>,
}

/// One evaluation input.
pub struct Sample {
    pub now_ms: u64,
    /// Loaded-minus-idle delay, ms. None when not measurable.
    pub extra: Option<f32>,
    /// Background traffic as a fraction of its budget.
    pub load: f32,
    /// Effective background budget, bytes/sec (0 = unknown).
    pub budget_bps: u64,
    pub focus_on: bool,
    /// False when probes have gone quiet; hold the last state.
    pub probe_alive: bool,
}

impl Guard {
    pub fn new() -> Self {
        Self {
            mult: 1.0,
            ring: [0.0; 6],
            n: 0,
            last_cut_ms: 0,
            last_sample_ms: None,
        }
    }

    pub fn multiplier(&self) -> f32 {
        self.mult
    }

    /// Serialization compensation: a tiny budget makes even one
    /// MTU take a while, and that delay is not bloat. The budget
    /// is bytes/sec, so one 1538-byte frame takes
    /// 1538 * 1000 / budget ms -- the old numerator multiplied
    /// by 8 as if the budget were bits/sec and over-compensated
    /// eightfold at every budget above the cap.
    fn comp(budget_bps: u64) -> f32 {
        if budget_bps == 0 {
            return 20.0;
        }
        (1_538_000.0 / budget_bps as f32).min(20.0)
    }

    pub fn eval(&mut self, s: &Sample) -> f32 {
        if !s.focus_on {
            // A new Focus session starts clean: cuts and bloat
            // evidence from an earlier session must not carry
            // over into this one.
            *self = Self::new();
            return 1.0;
        }
        if !s.probe_alive {
            return self.mult;
        }
        let extra = match s.extra {
            Some(e) => e,
            None => return self.mult,
        };
        // Bloat evidence has a shelf life: probes gone
        // quiet for over ten seconds (reflector outage,
        // route loss) leave a ring describing a network
        // that may no longer exist, and the first sample
        // back used to cut on three stale bloated entries
        // plus itself. The multiplier holds through the
        // outage; the evidence does not.
        if self
            .last_sample_ms
            .is_some_and(|at| s.now_ms.saturating_sub(at) > 10_000)
        {
            self.ring = [0.0; 6];
            self.n = 0;
        }
        self.last_sample_ms = Some(s.now_ms);
        self.ring[self.n % 6] = extra;
        self.n += 1;
        let comp = Self::comp(s.budget_bps);
        let thr = 30.0 + comp;

        let filled = self.n.min(6);
        let bloated = self.ring[..filled].iter().filter(|&&e| e > thr).count();

        // Cut only when the background is actually using a
        // meaningful share of its budget. `load` is background
        // throughput over the current (already cut) budget, and
        // the multiplier floors at 0.25: at load <= 0.25 even
        // the floor budget still covers everything the
        // background is sending, so a cut cannot bind and the
        // delay is somebody else's -- the foreground app, the
        // ISP, the Wi-Fi. Cutting anyway only shrank the
        // budget the background would need when it did start.
        if filled >= 4
            && bloated >= 3
            && s.load > 0.25
            && s.now_ms.saturating_sub(self.last_cut_ms) >= 1000
        {
            // Cut harder the further past the threshold we are.
            let worst = self.ring[..filled].iter().cloned().fold(0.0f32, f32::max);
            let sev = ((worst - thr) / 120.0).clamp(0.0, 1.0);
            let factor = 0.97 - 0.20 * sev;
            self.mult = (self.mult * factor).max(0.25);
            self.last_cut_ms = s.now_ms;
        } else if extra < 15.0 && s.load < 0.25 {
            // Quiet line: drift back toward full budget.
            self.mult = (self.mult * 1.02).min(1.0);
        } else if s.load > 0.75 && extra < thr {
            // Working hard without bloat: earn budget back faster.
            self.mult = (self.mult * 1.04).min(1.0);
        }
        self.mult
    }
}

impl Default for Guard {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(now: u64, extra: f32, load: f32) -> Sample {
        Sample {
            now_ms: now,
            extra: Some(extra),
            load,
            budget_bps: 1_000_000,
            focus_on: true,
            probe_alive: true,
        }
    }

    #[test]
    fn bloat_cuts_to_floor() {
        let mut g = Guard::new();
        for i in 0..60 {
            g.eval(&s(i * 1000, 200.0, 0.9));
        }
        assert_eq!(g.multiplier(), 0.25);
    }

    #[test]
    fn idle_recovers() {
        let mut g = Guard::new();
        for i in 0..30 {
            g.eval(&s(i * 1000, 200.0, 0.9));
        }
        assert!(g.multiplier() < 0.5);
        for i in 30..300 {
            g.eval(&s(i * 1000, 2.0, 0.0));
        }
        assert_eq!(g.multiplier(), 1.0);
    }

    #[test]
    fn off_resets_dead_holds() {
        let mut g = Guard::new();
        for i in 0..20 {
            g.eval(&s(i * 1000, 200.0, 0.9));
        }
        let m = g.multiplier();
        assert!(m < 1.0);
        // Probes dead: hold the state, cuts survive a blip.
        let mut dead = s(100_000, 500.0, 1.0);
        dead.probe_alive = false;
        assert_eq!(g.eval(&dead), m);
        // Focus off: the next session starts from a clean 1.0.
        let mut off = s(101_000, 500.0, 1.0);
        off.focus_on = false;
        assert_eq!(g.eval(&off), 1.0);
        assert_eq!(g.multiplier(), 1.0);
    }

    #[test]
    fn stale_bloat_evidence_does_not_cut_after_an_outage() {
        // Three bloated samples, then probes go quiet for
        // a minute. The first sample back is bloated too,
        // but it stands alone: no cut until fresh evidence
        // fills the ring again.
        let mut g = Guard::new();
        for i in 0..3 {
            g.eval(&s(i * 1000, 200.0, 0.9));
        }
        assert_eq!(g.multiplier(), 1.0);
        g.eval(&s(62_000, 200.0, 0.9));
        assert_eq!(g.multiplier(), 1.0);
        // Fresh evidence still cuts on the usual terms:
        // four filled, three bloated.
        for i in 63..66 {
            g.eval(&s(i * 1000, 200.0, 0.9));
        }
        assert!(g.multiplier() < 1.0, "{}", g.multiplier());
        // A short blip keeps the evidence: samples two
        // seconds apart still combine.
        let mut g = Guard::new();
        for i in 0..3 {
            g.eval(&s(i * 1000, 200.0, 0.9));
        }
        g.eval(&s(4_000, 200.0, 0.9));
        assert!(g.multiplier() < 1.0, "{}", g.multiplier());
    }

    #[test]
    fn small_budget_compensates() {
        let mut g = Guard::new();
        // 20 KB/s budget raises the threshold by the 20 ms cap;
        // 45 ms extra is under it and must not trigger cuts.
        for i in 0..20 {
            let mut x = s(i * 1000, 45.0, 0.9);
            x.budget_bps = 20_000;
            g.eval(&x);
        }
        assert_eq!(g.multiplier(), 1.0);
    }
    #[test]
    fn bloat_without_background_load_never_cuts() {
        // Delay with an idle background is not the
        // background's fault, and at load <= 0.25 even the
        // 0.25 floor budget would not bind: no cut, exactly.
        for load in [0.0, 0.1, 0.25] {
            let mut g = Guard::new();
            for i in 0..60 {
                g.eval(&s(i * 1000, 200.0, load));
            }
            assert_eq!(g.multiplier(), 1.0, "load {load}");
        }
        // Just past the floor share the same delay cuts.
        let mut g = Guard::new();
        for i in 0..60 {
            g.eval(&s(i * 1000, 200.0, 0.26));
        }
        assert_eq!(g.multiplier(), 0.25);
    }

    #[test]
    fn serialization_comp_is_bytes_not_bits() {
        // 100 KB/s budget: one 1538 B frame is 15.38 ms, so
        // the threshold is 45.38 ms. 40 ms extra never cuts;
        // 50 ms does. The old 8x numerator capped comp at
        // 20 ms here (threshold 50 ms) and 50 ms never cut.
        let mut g = Guard::new();
        for i in 0..20 {
            let mut x = s(i * 1000, 40.0, 0.9);
            x.budget_bps = 100_000;
            g.eval(&x);
        }
        assert_eq!(g.multiplier(), 1.0);
        let mut g = Guard::new();
        for i in 0..20 {
            let mut x = s(i * 1000, 50.0, 0.9);
            x.budget_bps = 100_000;
            g.eval(&x);
        }
        assert!(g.multiplier() < 1.0, "{}", g.multiplier());
        assert_eq!(Guard::comp(0), 20.0);
        assert_eq!(Guard::comp(20_000), 20.0);
        assert!((Guard::comp(100_000) - 15.38).abs() < 0.01);
        assert!((Guard::comp(1_000_000) - 1.538).abs() < 0.001);
    }
}
