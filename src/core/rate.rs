//! Live speed from byte counters: a time-aware exponential
//! average. dt comes from the real clock, never a clamped
//! nominal interval, so a late poll cannot invent a speed.

pub struct RateMeter {
    smooth: f64,
    seeded: bool,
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
        Self {
            smooth: 0.0,
            seeded: false,
            last: None,
            tau: tau_secs,
        }
    }

    /// A meter for a counter known to be zero at `start` (a
    /// newly seen app): its first feed is a real interval, so
    /// the bytes that made the app appear count toward its
    /// speed. A plain new meter instead took that first total
    /// as its baseline and showed 0 B/s for the whole first
    /// interval, however much had just moved.
    pub fn born(start: std::time::Instant) -> Self {
        Self {
            last: Some((start, 0)),
            ..Self::default()
        }
    }

    /// Feed the cumulative byte counter; returns bytes/sec.
    pub fn feed(&mut self, now: std::time::Instant, total: u64) -> f64 {
        if let Some((t0, c0)) = self.last {
            let dt = now.duration_since(t0).as_secs_f64();
            if dt > 0.02 {
                let inst = total.saturating_sub(c0) as f64 / dt;
                if self.seeded {
                    let a = 1.0 - (-dt / self.tau).exp();
                    self.smooth += a * (inst - self.smooth);
                } else {
                    // Seed with the first measured interval, not
                    // zero: a zero seed is a fake observation, so
                    // a steady 100 KB/s read 46.5 KB/s after the
                    // first 500 ms tick and stayed low for seconds.
                    self.smooth = inst;
                    self.seeded = true;
                }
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

/// One jitter step (RFC 3550 Appendix A.8: the estimate moves
/// 1/16 of the way toward each |difference|). The first
/// difference seeds it, the same way the rate meter and the
/// latency average seed: starting from zero is a fake
/// observation of perfect steadiness, so a path whose ping
/// jumped 16 ms between its first two answers showed 1 ms of
/// jitter and stayed low for the ~16 samples (about 19 s of
/// round-robin probing) the average needed to climb.
pub fn jitter_step(current: Option<f32>, diff_ms: f32) -> f32 {
    match current {
        Some(j) => j + (diff_ms - j) / 16.0,
        None => diff_ms,
    }
}

/// One step of a reflector's smoothed ping, weighted by the
/// real time since its previous answer. The weight used to be
/// a fixed quarter per answer, but answers are not evenly
/// spaced: three reflectors take turns, each probe blocks for
/// its round trip (a full second on a timeout) plus the 400 ms
/// pause, so one reflector's answers land about 1.2 s apart on
/// a quiet line and several seconds apart exactly when the
/// line is slow or dropping probes. A fixed weight then kept
/// the old average alive longest when it was stalest (RFC 6298
/// section 3: a fixed alpha keeps an inadequate history when
/// the sample spacing changes). The time constant keeps the
/// old quarter weight at the normal 1.2 s spacing, so a quiet
/// line reads exactly as before. The first answer seeds the
/// average (RFC 6298 section 2.2), never a made-up zero.
pub fn ping_average_step(current: Option<f32>, ms: f32, gap_secs: f64) -> f32 {
    let Some(current) = current else {
        return ms;
    };
    if !gap_secs.is_finite() || gap_secs <= 0.0 {
        return current;
    }
    // tau with 1 - exp(-1.2 / tau) = 0.25.
    const TAU: f64 = 1.2 / 0.287_682_072_451_780_9;
    let alpha = (1.0 - (-gap_secs / TAU).exp()) as f32;
    current + alpha * (ms - current)
}

/// One step of a reflector's idle baseline: the ping with no
/// load queueing in front of it, which "added by load" and
/// the grade are measured against. It falls fast toward a
/// quicker answer (that answer plainly queued less) and
/// rises slowly toward a slower one, so a route change to a
/// longer path re-baselines in about a minute of probes.
/// The rise must not run under load, though: queueing delay
/// is exactly the added latency being measured, and a
/// baseline that chases it absorbs the congestion it should
/// report — at 1% per probe a steady 100 ms of queueing
/// read as 60 ms after 50 probes of that reflector and
/// 37 ms after 100, so the grade improved while the line
/// stayed just as loaded, and the Guard relaxed with it.
/// A slower path taken while loaded re-baselines once the
/// load stops; until then the added figure errs high, the
/// safe side for the Guard.
pub fn baseline_step(samples: u32, current: f32, ms: f32, loaded: bool) -> f32 {
    if samples <= 1 {
        ms
    } else if samples <= 5 {
        current.min(ms)
    } else if ms < current {
        current + 0.9 * (ms - current)
    } else if loaded {
        current
    } else {
        current + 0.01 * (ms - current)
    }
}

/// A latency probe gap past this is a new measurement, not a
/// continuation: the probe runs every 400 ms (a timeout plus
/// the gateway check still lands under ~2.5 s), so 10 s means
/// probing was paused — window hidden with the engine off, or
/// the PC asleep. Statistics kept across that gap mix two
/// different networks: jitter compares against a pre-pause
/// sample, the loss window reports the old minute, and the
/// graph presents hours-old samples as the last two minutes.
pub fn probe_gap_is_stale(gap_secs: f64) -> bool {
    !gap_secs.is_finite() || gap_secs > 10.0
}

/// History samples are one per 500 ms of real time, however
/// often the sampler ticks: hidden ticks run every 2 s, and
/// one sample per tick stretched the sparkline's time axis 4x.
/// Seconds of probe outcomes the loss percentage covers.
pub const LOSS_WINDOW_SECS: f64 = 60.0;

/// Packet loss over the last minute of real time, not the
/// last N probes. A probe cycle is the 400 ms pause plus
/// however long the answer took, so counting probes made
/// the window stretch exactly when it mattered: 150 quick
/// answers span about a minute, but 150 timeouts (a full
/// second each) span three and a half, diluting a line
/// that is dropping now with minutes-old outcomes. The
/// window is left-open, like a range selector: an outcome
/// exactly a minute old no longer counts.
pub fn probe_loss_pct(outcomes: impl Iterator<Item = (f64, bool)>, now_secs: f64) -> f32 {
    if !now_secs.is_finite() {
        return 0.0;
    }
    let (mut total, mut missed) = (0u32, 0u32);
    for (at, answered) in outcomes {
        if at > now_secs - LOSS_WINDOW_SECS && at <= now_secs {
            total += 1;
            missed += u32::from(!answered);
        }
    }
    if total == 0 {
        0.0
    } else {
        missed as f32 * 100.0 / total as f32
    }
}

/// Seconds of probe history the Latency graph shows. The
/// ring used to hold a fixed count of probes and space them
/// evenly, but a probe cycle is the 400 ms pause plus the
/// answer wait (a full second on a timeout, plus the gateway
/// check every eighth probe), so 300 probes spanned over two
/// minutes on a quiet line and about seven minutes exactly
/// when probes were timing out — while the card said "LAST 2
/// MINUTES". Samples carry their real time now and the axis
/// is time, not probe count.
pub const LATENCY_WINDOW_SECS: f64 = 120.0;

/// Where a sample sits on that axis, as a fraction of the
/// plot width: the newest sample at the right edge (1.0), a
/// sample a minute older halfway. A sample a full window
/// old, from the future, or with a nonsense stamp has no
/// place and is not drawn.
pub fn latency_x_frac(at_secs: f64, newest_secs: f64) -> Option<f64> {
    let age = newest_secs - at_secs;
    if !age.is_finite() || age < 0.0 || age >= LATENCY_WINDOW_SECS {
        None
    } else {
        Some(1.0 - age / LATENCY_WINDOW_SECS)
    }
}

/// One app's rate history, oldest first, capped. The sampler
/// publishes it twice a second for every app, but only the
/// sparkline tail and one detail graph read it, so the
/// published form is a shared slice rebuilt only when the
/// samples actually changed. A full history of one repeated
/// value (an idle or exited app, the common case) is
/// unchanged by pushing that value again, and republishing
/// it is a pointer clone instead of a fresh 720-sample copy.
/// `steps` counts unequal neighbours, maintained on each
/// push/pop, so flatness is exact, never sampled.
pub struct RateHist {
    samples: std::collections::VecDeque<f32>,
    cap: usize,
    steps: usize,
    snap: std::sync::Arc<[f32]>,
    dirty: bool,
}

impl RateHist {
    pub fn new(cap: usize) -> Self {
        Self {
            samples: std::collections::VecDeque::with_capacity(cap),
            cap,
            steps: 0,
            snap: std::sync::Arc::default(),
            dirty: false,
        }
    }

    /// Append `count` copies of `value` (a hidden tick owes
    /// several), ageing the oldest out past the cap.
    pub fn push(&mut self, value: f32, count: usize) {
        if count == 0 || self.cap == 0 {
            return;
        }
        let flat_full = self.samples.len() == self.cap
            && self.steps == 0
            && self.samples.front() == Some(&value);
        for _ in 0..count {
            if self.samples.len() == self.cap {
                if self.samples.len() > 1 && self.samples[0] != self.samples[1] {
                    self.steps -= 1;
                }
                self.samples.pop_front();
            }
            if let Some(&back) = self.samples.back() {
                if back != value {
                    self.steps += 1;
                }
            }
            self.samples.push_back(value);
        }
        if !flat_full {
            self.dirty = true;
        }
    }

    /// Append the samples one tick owes, ramping from the
    /// last sample to `value`. A hidden tick owes four
    /// samples (2 s at the 500 ms grid) but measures only
    /// the rate at its end; pushing that end value four
    /// times backdated it over the whole interval, so a
    /// speed reached only at the end read as held for the
    /// full two seconds (and a fall read as starting two
    /// seconds early). The smoothed rate moves gradually,
    /// so the owed samples join the two measured points
    /// with a straight line instead. A long gap is not a
    /// sampling interval, though: past eight owed samples
    /// (4 s, twice the hidden tick) it was a pause or
    /// sleep, and ramping would invent minutes of gradual
    /// change — those keep the plain fill, which ages the
    /// old samples out. With no previous sample there is
    /// nothing to ramp from.
    pub fn push_ramp(&mut self, value: f32, count: usize) {
        let Some(&prev) = self.samples.back() else {
            self.push(value, count);
            return;
        };
        if count <= 1 || count > 8 || prev == value {
            self.push(value, count);
            return;
        }
        for i in 1..=count {
            self.push(prev + (value - prev) * i as f32 / count as f32, 1);
        }
    }

    /// The history as the UI reads it. Rebuilt only after a
    /// push that changed the samples.
    pub fn snapshot(&mut self) -> std::sync::Arc<[f32]> {
        if self.dirty {
            let (a, b) = self.samples.as_slices();
            let mut v = Vec::with_capacity(self.samples.len());
            v.extend_from_slice(a);
            v.extend_from_slice(b);
            self.snap = v.into();
            self.dirty = false;
        }
        self.snap.clone()
    }
}

pub fn samples_due(elapsed_secs: f64) -> usize {
    if !elapsed_secs.is_finite() || elapsed_secs < 0.5 {
        0
    } else {
        (elapsed_secs / 0.5) as usize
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
    fn first_interval_seeds_the_average() {
        let t0 = Instant::now();
        let mut m = RateMeter::new(0.8);
        m.feed(t0, 0);
        // 50,000 B in 500 ms is exactly 100,000 B/s; a zero
        // seed showed only 46,474 of it.
        assert_eq!(m.feed(t0 + Duration::from_millis(500), 50_000), 100_000.0);
        // Seeding happens once: an idle interval then decays
        // by exp(-0.5/0.8), it does not re-seed to zero.
        let v = m.feed(t0 + Duration::from_millis(1000), 50_000);
        assert!((v - 53_526.142_851_899).abs() < 0.001, "{v}");
        // A meter whose first interval is idle seeds at zero
        // and stays a normal average afterwards.
        let mut idle = RateMeter::new(0.8);
        idle.feed(t0, 10_000);
        assert_eq!(idle.feed(t0 + Duration::from_millis(500), 10_000), 0.0);
        let v = idle.feed(t0 + Duration::from_millis(1000), 60_000);
        assert!((v - 46_473.857_148_101).abs() < 0.001, "{v}");
    }

    #[test]
    fn a_new_apps_first_interval_counts() {
        let t0 = Instant::now();
        // The app appears because 50,000 B moved in the 500 ms
        // since the previous drain: exactly 100,000 B/s, not
        // the 0 a baseline-first meter showed for that tick.
        let mut m = RateMeter::born(t0);
        assert_eq!(m.feed(t0 + Duration::from_millis(500), 50_000), 100_000.0);
        // Hidden ticks drain every 2 s: the same bytes over
        // the longer real interval read a quarter as fast.
        let mut m = RateMeter::born(t0);
        assert_eq!(m.feed(t0 + Duration::from_secs(2), 50_000), 25_000.0);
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
    fn the_first_jitter_difference_seeds_the_estimate() {
        // A 16 ms jump is 16 ms of jitter, not the 1 ms a
        // zero seed reported.
        assert_eq!(jitter_step(None, 16.0), 16.0);
        assert_eq!(jitter_step(None, 0.0), 0.0);
        // Seeding happens once: later steps move 1/16 of the
        // way, exactly as RFC 3550 Appendix A.8 states.
        assert_eq!(jitter_step(Some(16.0), 0.0), 15.0);
        assert_eq!(jitter_step(Some(16.0), 32.0), 17.0);
        // A steady difference holds the estimate steady.
        assert_eq!(jitter_step(Some(8.0), 8.0), 8.0);
    }

    #[test]
    fn the_ping_average_is_weighted_by_real_time() {
        // The first answer seeds it, whatever the gap says.
        assert_eq!(ping_average_step(None, 40.0, 0.0), 40.0);
        // Normal spacing (three reflectors, 400 ms apart):
        // exactly the old quarter weight, 40 toward 80 is 50.
        let v = ping_average_step(Some(40.0), 80.0, 1.2);
        assert!((v - 50.0).abs() < 0.001, "{v}");
        // Twice the gap earns 1 - 0.75^2 = 0.4375 of the way:
        // a slow line's late answer is not discounted for
        // arriving late.
        let v = ping_average_step(Some(40.0), 80.0, 2.4);
        assert!((v - 57.5).abs() < 0.001, "{v}");
        // Half the gap earns 1 - sqrt(0.75) of the way.
        let v = ping_average_step(Some(40.0), 80.0, 0.6);
        assert!((v - 45.358_984).abs() < 0.001, "{v}");
        // No real gap, no movement; a steady ping holds steady
        // at any spacing.
        assert_eq!(ping_average_step(Some(40.0), 80.0, 0.0), 40.0);
        assert_eq!(ping_average_step(Some(40.0), 80.0, f64::NAN), 40.0);
        assert_eq!(ping_average_step(Some(40.0), 40.0, 9.0), 40.0);
    }

    #[test]
    fn the_idle_baseline_never_chases_loaded_ping() {
        // Seeding: first answer, then the quickest of five.
        assert_eq!(baseline_step(1, 0.0, 40.0, false), 40.0);
        assert_eq!(baseline_step(5, 40.0, 25.0, true), 25.0);
        assert_eq!(baseline_step(5, 25.0, 40.0, false), 25.0);
        // A steady 100 ms of queueing over a 20 ms idle ping:
        // under load the baseline holds at 20 however long it
        // lasts, so added-by-load stays 100. Rising 1% per
        // probe read 59.5 after 50 probes (added 60.5) and
        // 83.4 after 100 (added 36.6) on the same line.
        let mut b = 20.0f32;
        for _ in 0..100 {
            b = baseline_step(6, b, 120.0, true);
        }
        assert_eq!(b, 20.0);
        // Idle, the same slower answer is a longer path and
        // re-baselines 1% per probe: 20 toward 120 is 21.
        assert_eq!(baseline_step(6, 20.0, 120.0, false), 21.0);
        // A quicker answer falls fast even under load: it
        // queued less than the baseline assumed.
        assert_eq!(baseline_step(6, 120.0, 20.0, true), 30.0);
        // An answer at the baseline holds it either way.
        assert_eq!(baseline_step(6, 20.0, 20.0, true), 20.0);
        assert_eq!(baseline_step(6, 20.0, 20.0, false), 20.0);
    }

    #[test]
    fn a_paused_probe_starts_a_fresh_measurement() {
        // Normal cadence, timeout and gateway check included.
        assert!(!probe_gap_is_stale(0.4));
        assert!(!probe_gap_is_stale(2.5));
        assert!(!probe_gap_is_stale(10.0));
        // Hidden with the engine off, or asleep: stale.
        assert!(probe_gap_is_stale(10.001));
        assert!(probe_gap_is_stale(3600.0));
        assert!(probe_gap_is_stale(f64::NAN));
    }

    #[test]
    fn history_samples_follow_real_time() {
        assert_eq!(samples_due(0.0), 0);
        assert_eq!(samples_due(0.49), 0);
        assert_eq!(samples_due(0.5), 1);
        assert_eq!(samples_due(1.99), 3);
        assert_eq!(samples_due(2.0), 4); // one hidden tick
        assert_eq!(samples_due(360.0), 720); // six minutes
        assert_eq!(samples_due(f64::NAN), 0);
    }

    #[test]
    fn loss_covers_a_minute_of_time_not_a_count_of_probes() {
        // Exactly a minute old is out (left-open); the two
        // inside split one miss, one answer: exactly 50%,
        // where counting all three read 66.7%.
        let outcomes = [(0.0, false), (30.0, true), (60.0, false)];
        assert_eq!(probe_loss_pct(outcomes.into_iter(), 60.0), 50.0);
        // A dropping line: timeouts land every 1.4 s, so a
        // minute holds 43 of them, not 150 spanning 210 s.
        // 43 misses after 107 old answers is 100% now, not
        // the 28.7% a 150-probe count reported.
        let old = (0..107).map(|i| (i as f64 * 0.42, true));
        let recent = (0..43).map(|i| (120.0 + i as f64 * 1.4, false));
        let all: Vec<_> = old.chain(recent).collect();
        assert_eq!(probe_loss_pct(all.into_iter(), 178.8), 100.0);
        // Nothing inside the window, a future stamp, and a
        // nonsense clock all read zero, never a stale share.
        assert_eq!(probe_loss_pct([(0.0, false)].into_iter(), 61.0), 0.0);
        assert_eq!(probe_loss_pct([(61.0, false)].into_iter(), 60.0), 0.0);
        assert_eq!(probe_loss_pct([].into_iter(), 60.0), 0.0);
        assert_eq!(probe_loss_pct([(60.0, false)].into_iter(), f64::NAN), 0.0);
    }

    #[test]
    fn the_latency_graph_axis_is_time_not_probe_count() {
        // Newest at the right edge, a minute older halfway,
        // 30 s older three quarters across: exact fractions.
        assert_eq!(latency_x_frac(300.0, 300.0), Some(1.0));
        assert_eq!(latency_x_frac(240.0, 300.0), Some(0.5));
        assert_eq!(latency_x_frac(270.0, 300.0), Some(0.75));
        // Just inside the window still draws, near the left
        // edge; exactly a window old does not. Counting 300
        // probes instead kept a timeout-stretched sample
        // 420 s old on a graph labelled two minutes.
        let f = latency_x_frac(180.001, 300.0).unwrap();
        assert!((f - 0.000_008_333_3).abs() < 1e-9, "{f}");
        assert_eq!(latency_x_frac(180.0, 300.0), None);
        assert_eq!(latency_x_frac(0.0, 420.0), None);
        // Future and nonsense stamps have no place.
        assert_eq!(latency_x_frac(301.0, 300.0), None);
        assert_eq!(latency_x_frac(f64::NAN, 300.0), None);
        assert_eq!(latency_x_frac(300.0, f64::NAN), None);
    }

    #[test]
    fn a_flat_history_is_republished_not_recopied() {
        let mut h = RateHist::new(4);
        // Growing is a change even when flat: length matters.
        h.push(0.0, 1);
        let a = h.snapshot();
        assert_eq!(&*a, &[0.0]);
        h.push(0.0, 3);
        let b = h.snapshot();
        assert_eq!(&*b, &[0.0, 0.0, 0.0, 0.0]);
        assert!(!std::sync::Arc::ptr_eq(&a, &b));
        // Full and flat: pushing the same value, once or a
        // hidden tick's worth, changes nothing and the very
        // same allocation is handed out again.
        h.push(0.0, 1);
        assert!(std::sync::Arc::ptr_eq(&b, &h.snapshot()));
        h.push(0.0, 720);
        assert!(std::sync::Arc::ptr_eq(&b, &h.snapshot()));
        // A real sample rebuilds, exact contents oldest first.
        h.push(5.0, 1);
        let c = h.snapshot();
        assert_eq!(&*c, &[0.0, 0.0, 0.0, 5.0]);
        assert!(!std::sync::Arc::ptr_eq(&b, &c));
        // While the step ages out the history keeps changing;
        // once flat again at the new value it stops.
        h.push(5.0, 2);
        assert_eq!(&*h.snapshot(), &[0.0, 5.0, 5.0, 5.0]);
        h.push(5.0, 1);
        let d = h.snapshot();
        assert_eq!(&*d, &[5.0, 5.0, 5.0, 5.0]);
        h.push(5.0, 4);
        assert!(std::sync::Arc::ptr_eq(&d, &h.snapshot()));
        // No push, no rebuild; a zero count is not a change.
        h.push(9.0, 0);
        assert!(std::sync::Arc::ptr_eq(&d, &h.snapshot()));
    }

    #[test]
    fn a_hidden_tick_ramps_instead_of_backdating_its_end_rate() {
        // One hidden tick owes four samples and measures
        // 100,000 B/s at its end, up from 0: the owed
        // samples are the straight line between the two
        // measured points, not four copies claiming the
        // end rate was held for the whole two seconds.
        let mut h = RateHist::new(720);
        h.push(0.0, 1);
        h.push_ramp(100_000.0, 4);
        assert_eq!(
            &*h.snapshot(),
            &[0.0, 25_000.0, 50_000.0, 75_000.0, 100_000.0]
        );
        // A fall ramps down the same way.
        h.push_ramp(0.0, 4);
        assert_eq!(&h.snapshot()[5..], &[75_000.0, 50_000.0, 25_000.0, 0.0]);
        // One owed sample is just that sample; no previous
        // sample means nothing to ramp from.
        h.push_ramp(10.0, 1);
        assert_eq!(h.snapshot()[9], 10.0);
        let mut fresh = RateHist::new(720);
        fresh.push_ramp(10.0, 4);
        assert_eq!(&*fresh.snapshot(), &[10.0, 10.0, 10.0, 10.0]);
        // A pause is not an interval: nine owed samples
        // keep the plain fill instead of inventing a ramp,
        // so a sleep still ages the old samples out.
        let mut slept = RateHist::new(720);
        slept.push(100_000.0, 1);
        slept.push_ramp(0.0, 9);
        assert_eq!(&slept.snapshot()[1..], &[0.0; 9]);
        // Eight is still an interval (twice the hidden
        // tick): exact eighths.
        let mut stall = RateHist::new(720);
        stall.push(0.0, 1);
        stall.push_ramp(80.0, 8);
        assert_eq!(
            &stall.snapshot()[1..],
            &[10.0, 20.0, 30.0, 40.0, 50.0, 60.0, 70.0, 80.0]
        );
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
