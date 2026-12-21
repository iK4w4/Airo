//! The pacer and the budget split: the two pieces of math the
//! packet engine runs on. Pure, deterministic, tested.

/// GCRA pacer: one virtual clock per direction per app.
/// `advance` returns how long a packet must wait so the
/// long-run average never exceeds the rate, while allowing a
/// bounded burst.
/// Longest pacer debt: held packets older than this are
/// useless to TCP anyway.
pub const MAX_WAIT_NS: u64 = 1_500_000_000;

pub struct Pacer {
    rate: u64,      // bytes/sec
    burst: u64,     // bytes of credit
    t: u64,         // theoretical arrival time, ns
}

impl Pacer {
    pub fn new(rate_bps: u64) -> Self {
        let burst = burst_for(rate_bps);
        Self { rate: rate_bps.max(1), burst, t: 0 }
    }

    pub fn set_rate(&mut self, rate_bps: u64) {
        let r = rate_bps.max(1);
        if r != self.rate {
            self.rate = r;
            self.burst = burst_for(r);
        }
    }

    /// Nanoseconds to wait before sending `len` bytes at `now`.
    /// Zero means send immediately. The virtual clock is always
    /// advanced, so callers must only call this when they will
    /// actually send (or queue) the packet.
    pub fn delay(&mut self, now_ns: u64, len: u64) -> u64 {
        let cost = len.saturating_mul(1_000_000_000) / self.rate;
        let wait = self.wait(now_ns);
        // Debt is capped: under sustained overload arrivals must
        // not push due times seconds ahead, or held packets die
        // of old age and throughput collapses below the cap.
        self.t = (self.t.max(now_ns.saturating_sub(self.burst_ns())) + cost)
            .min(now_ns + MAX_WAIT_NS);
        wait
    }

    /// The wait `delay` would return, without charging.
    pub fn wait(&self, now_ns: u64) -> u64 {
        let floor = now_ns.saturating_sub(self.burst_ns());
        self.t.max(floor).saturating_sub(now_ns)
    }

    fn burst_ns(&self) -> u64 {
        self.burst.saturating_mul(1_000_000_000) / self.rate
    }
}

fn burst_for(rate_bps: u64) -> u64 {
    // Burst credit: about 10 ms of traffic, but never more than a
    // quarter second of the cap. The old 8 KB floor let a 10 KB/s
    // limit release 8 KB at once — 0.8 s of budget in one burst,
    // which read as "the limit does nothing" on a small cap.
    let r = rate_bps.max(1);
    (r / 100).clamp(1200, 256 * 1024).min((r / 4).max(1))
}

/// Headroom an app asks for above what it moved last tick. A
/// capped app measures exactly its cap, so a share sized to the
/// measured rate alone could never grow again (each tick the cap
/// would confirm itself); asking a little more lets a busy app
/// claim spare budget within a few ticks.
fn ask(demand: u64) -> u64 {
    demand.saturating_add(demand / 4).saturating_add(4 * 1024)
}

/// Split one shared budget between background apps.
///
/// Max-min fair (water-filling) on each app's ask: asks below the
/// fair level are met in full, the rest share the level equally.
/// Budget nobody asked for is then spread equally, so idle apps
/// still get a real (non-zero) cap and anyone can grow into the
/// spare. Shares sum to exactly `budget` (each is at least 1;
/// zero would mean "no cap" to the engine).
pub fn split_budget(demands: &[u64], budget: u64) -> Vec<u64> {
    let n = demands.len();
    if n == 0 {
        return Vec::new();
    }
    let asks: Vec<u64> = demands.iter().map(|&d| ask(d)).collect();
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by_key(|&i| (asks[i], i));
    let mut shares = vec![0u64; n];
    let mut remaining = budget;
    let mut left = n as u64;
    let mut k = 0;
    // Satisfy the smallest asks while they fit under the level.
    while k < n {
        let i = order[k];
        let level = remaining / left;
        if asks[i] > level {
            break;
        }
        shares[i] = asks[i];
        remaining -= asks[i];
        left -= 1;
        k += 1;
    }
    // Everyone else shares what is left equally (or, when all
    // were satisfied, everyone shares the spare).
    let (targets, base): (Vec<usize>, bool) = if k < n { (order[k..].to_vec(), false) } else { (order.clone(), true) };
    let m = targets.len() as u64;
    let each = remaining / m;
    let mut extra = remaining % m;
    // Largest asks take the rounding remainder.
    for &i in targets.iter().rev() {
        let add = each + if extra > 0 { extra -= 1; 1 } else { 0 };
        shares[i] = if base { shares[i] + add } else { add };
    }
    // Everyone gets at least 1 while the budget can pay for
    // it, smallest shares first. A budget smaller than the app
    // count cannot floor everyone — the rest stay 0 (no cap) —
    // but the sum is exact either way.
    let sum: u64 = shares.iter().sum();
    let mut zeros: Vec<usize> = (0..n).filter(|&i| shares[i] == 0).collect();
    zeros.sort_by_key(|&i| asks[i]);
    let affordable = zeros.len().min(budget.saturating_sub(sum) as usize);
    for &i in zeros.iter().take(affordable) {
        shares[i] = 1;
    }
    shares
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pacer_long_run_matches_rate() {
        let mut p = Pacer::new(100_000); // 100 KB/s
        let mut now = 1_000_000_000u64;
        let mut sent = 0u64;
        for _ in 0..2000 {
            let d = p.delay(now, 1500);
            now += d;
            sent += 1500;
            now += 1_000_000; // 1 ms of work between packets
        }
        let secs = (now - 1_000_000_000) as f64 / 1e9;
        let rate = sent as f64 / secs;
        assert!(rate <= 101_000.0, "rate {rate}");
        assert!(rate >= 95_000.0, "rate {rate}");
    }

    #[test]
    fn pacer_burst_then_paces() {
        let mut p = Pacer::new(10_000);
        let now = 5_000_000_000u64;
        // First packets ride the burst credit.
        assert_eq!(p.delay(now, 1500), 0);
        // Drain far past the credit: a wait must appear.
        let mut wait = 0;
        for _ in 0..100 {
            wait = p.delay(now, 1500);
        }
        assert!(wait > 0);
    }

    #[test]
    fn budget_always_sums_exactly() {
        for (d, b) in [
            (vec![100, 200], 1_000_000u64),
            (vec![900_000, 100_000], 500_000),
            (vec![0, 0, 0], 9_000),
            (vec![5, 1_000_000, 30_000, 0], 250_000),
            (vec![1_000_000; 7], 100_003),
        ] {
            let s = split_budget(&d, b);
            assert_eq!(s.iter().sum::<u64>(), b, "{d:?} / {b}");
        }
    }

    #[test]
    fn idle_apps_are_capped_not_free() {
        // A zero share would mean "uncapped" to the engine.
        let s = split_budget(&[0, 0, 0], 9000);
        assert_eq!(s, vec![3000, 3000, 3000]);
    }

    #[test]
    fn heavy_app_gets_most_light_apps_are_met() {
        let s = split_budget(&[900_000, 2_000], 500_000);
        // The light app's ask (2000 + 500 + 4096) is met in full.
        assert_eq!(s[1], 6_596);
        assert_eq!(s[0], 500_000 - 6_596);
    }

    #[test]
    fn under_budget_leaves_room_to_grow() {
        // Old behaviour capped each app at its measured rate, so a
        // capped app could never speed up again.
        let s = split_budget(&[10_000, 20_000], 1_000_000);
        assert!(s[0] > 10_000 * 10 && s[1] > 20_000 * 10);
    }

    #[test]
    fn equal_demands_equal_shares() {
        let s = split_budget(&[50_000, 50_000, 50_000], 90_000);
        assert_eq!(s, vec![30_000, 30_000, 30_000]);
    }

    #[test]
    fn tiny_budget_sum_stays_exact() {
        // Budget 2 across 3 apps cannot give everyone 1 AND
        // sum to 2; the exact sum wins.
        let s = split_budget(&[100, 100, 100], 2);
        assert_eq!(s.iter().sum::<u64>(), 2);
        assert_eq!(s.iter().filter(|&&v| v >= 1).count(), 2);
    }

    #[test]
    fn low_cap_does_not_release_a_big_burst() {
        // 10 KB/s used to allow an 8 KB instant burst (0.8 s of
        // budget). The burst must stay a fraction of a second.
        let mut p = Pacer::new(10_000);
        let now = 5_000_000_000u64;
        let mut sent = 0u64;
        let mut waited = 0u64;
        for _ in 0..100 {
            let d = p.delay(now + waited, 1400);
            waited += d;
            sent += 1400;
        }
        let secs = waited as f64 / 1e9;
        // Over 100 packets the average must respect the cap.
        assert!(sent as f64 / (secs + 0.001) <= 10_500.0, "rate {}", sent as f64 / (secs + 0.001));
        // And the first packet cannot be followed by a free 8 KB.
        let mut p2 = Pacer::new(10_000);
        let first = p2.delay(now, 1400);
        assert_eq!(first, 0);
        let second = p2.delay(now, 1400);
        assert!(second > 0, "the second packet must already wait at a 10 KB/s cap");
    }

    #[test]
    fn burst_is_bounded_at_both_ends() {
        // Very high rates still cap the burst at 256 KB.
        let p = Pacer::new(100_000_000);
        assert!(p.burst <= 256 * 1024);
        // A tiny rate keeps a burst of at least one packet, and
        // never more than a quarter second of its own budget.
        let p = Pacer::new(1_000);
        assert!(p.burst >= 250);
        assert!(p.burst <= 250);
    }
}
