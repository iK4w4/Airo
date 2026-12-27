//! The pacer and the budget split: the two pieces of math the
//! packet engine runs on. Pure, deterministic, tested.

/// GCRA pacer: one virtual clock per direction per app.
/// `advance` returns how long a packet must wait so the
/// long-run average never exceeds the rate, while allowing a
/// bounded burst.
/// Longest pacer debt: held packets older than this are
/// useless to TCP anyway.
pub const MAX_WAIT_NS: u64 = 1_500_000_000;

/// Bytes a packet is charged against a cap. Even a tiny
/// packet occupies the link for a minimum Ethernet frame
/// (64 bytes) plus preamble and inter-frame gap (20 more),
/// so nothing is charged under 84. The pacer and the
/// priority lane must charge this same figure: the lane
/// used to spend the raw IP length, so a 40-byte packet
/// took 40 of lane credit while costing the pacer 84, and
/// tiny packets could claim over half the cap through a
/// lane sized at a quarter of it.
pub fn wire_len(ip_len: u64) -> u64 {
    ip_len.max(84)
}

/// Held-queue room for ONE direction of a capped app: a
/// quarter second of the cap, floored and capped. The cap
/// itself is per direction ("each way"), so the queue room
/// must be too: one shared room let a full download queue
/// refuse every upload packet that needed pacing (head
/// drop could only free the upload queue, which was empty),
/// starving one way of an app whose other way was busy.
pub fn queue_limit(cap: u64) -> usize {
    (cap / 4).clamp(64 * 1024, 2 * 1024 * 1024) as usize
}

/// Whether a packet fits this direction's held queue. Only
/// this direction's held bytes count; the other direction
/// holding its full room is not this packet's problem. (The
/// engine's global held cap still bounds all apps together.)
pub fn queue_fits(held_this_way: usize, len: usize, cap: u64) -> bool {
    held_this_way + len <= queue_limit(cap)
}

/// Clone is the churn tombstone: the engine keeps a removed
/// shape's pacer and lane briefly, so toggling a rule off
/// and back on does not grant a fresh burst and lane.
#[derive(Clone)]
pub struct Pacer {
    rate: u64,  // bytes/sec
    burst: u64, // bytes of credit
    t: u64,     // theoretical arrival time, ns
}

impl Pacer {
    pub fn new(rate_bps: u64) -> Self {
        let burst = burst_for(rate_bps);
        Self {
            rate: rate_bps.max(1),
            burst,
            t: 0,
        }
    }

    pub fn set_rate(&mut self, rate_bps: u64, now_ns: u64) {
        let r = rate_bps.max(1);
        if r == self.rate {
            return;
        }
        // The clock offset is a byte debt (or burst credit)
        // expressed in time at the old rate: a packet of S
        // bytes costs S/rate, so the same bytes take
        // offset * old / new at the new rate. Keeping the raw
        // offset instead left a raised limit waiting out the
        // old rate's debt (up to the 1.5 s cap) and let a
        // lowered limit release its backlog at the old pace.
        let eff = self
            .t
            .clamp(now_ns.saturating_sub(self.burst_ns()), now_ns + MAX_WAIT_NS);
        let old = self.rate;
        self.rate = r;
        self.burst = burst_for(r);
        self.t = if eff >= now_ns {
            now_ns + rescaled_wait(eff - now_ns, old, r).min(MAX_WAIT_NS)
        } else {
            let credit = (now_ns - eff) as u128 * old as u128 / r as u128;
            now_ns.saturating_sub((credit as u64).min(self.burst_ns()))
        };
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
        self.t =
            (self.t.max(now_ns.saturating_sub(self.burst_ns())) + cost).min(now_ns + MAX_WAIT_NS);
        wait
    }

    /// Whether one more packet may join the queue. The debt
    /// cap in `delay` stops the clock at MAX_WAIT_NS, so
    /// every packet admitted past a full debt was due at
    /// that same instant: at a 10 KB/s cap a flood queued
    /// 33 packets (49.5 KB, five seconds of budget) all due
    /// together, and the flush released them as one burst.
    /// GCRA's conformance test refuses arrivals past the
    /// tolerance and leaves the clock untouched; a refused
    /// packet here is dropped uncharged the same way, and
    /// its retransmit is paced when the debt has room.
    pub fn admits(&self, now_ns: u64) -> bool {
        self.wait(now_ns) < MAX_WAIT_NS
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

/// A wait earned at `old` rate, re-expressed at `new` rate
/// for the same byte debt. Rounds up so a rate change never
/// forgives part of the debt.
pub fn rescaled_wait(wait_ns: u64, old_rate: u64, new_rate: u64) -> u64 {
    let num = wait_ns as u128 * old_rate.max(1) as u128;
    let den = new_rate.max(1) as u128;
    num.div_ceil(den) as u64
}

/// A held packet's due time after a rate change: the same
/// byte debt at the new rate, under the same wait cap the
/// pacer itself applies. Without the cap a drastic lowering
/// pushed dues far past the queue's over-age drop, so held
/// packets were discarded stale instead of released at the
/// capped debt the pacer had already forgiven to. A due
/// already reached stays reached.
pub fn rescaled_due(now_ns: u64, due_ns: u64, old_rate: u64, new_rate: u64) -> u64 {
    if due_ns <= now_ns {
        return due_ns;
    }
    now_ns + rescaled_wait(due_ns - now_ns, old_rate, new_rate).min(MAX_WAIT_NS)
}

/// Priority lane for small packets and DNS: a token bucket
/// (RFC 2697 metering) sized to the cap. The bucket refills
/// continuously at a quarter of the cap, capped at 64 KB/s,
/// and holds at most one second of that refill, so the lane
/// can never outrun the limit it sits inside. Tokens are
/// milli-bytes so sub-byte refill credit is not truncated
/// away at high packet rates.
#[derive(Clone)]
pub struct Lane {
    rate: u64,   // bytes/sec of refill
    tokens: i64, // milli-bytes available; negative is debt
    at: u64,     // last refill, ns
    rem: u64,    // refill numerator remainder, under one milli-byte
}

fn lane_rate(cap: u64) -> u64 {
    (cap / 4).min(64 * 1024)
}

impl Lane {
    pub fn new(cap: u64, now_ns: u64) -> Self {
        let rate = lane_rate(cap);
        Self {
            rate,
            tokens: (rate * 1000) as i64,
            at: now_ns,
            rem: 0,
        }
    }

    pub fn set_cap(&mut self, cap: u64, now_ns: u64) {
        self.refill(now_ns);
        self.rate = lane_rate(cap);
        self.tokens = self.tokens.min((self.rate * 1000) as i64);
    }

    /// Spend `len` bytes of lane credit if the bucket holds
    /// them; a packet the bucket cannot cover spends nothing
    /// and takes the normal paced queue instead. One packet
    /// bigger than the whole bucket (a full-size DNS answer
    /// at a small cap, where the bucket holds a quarter
    /// second of the cap) could never be covered however
    /// long it waited, so the lane was dead for it forever:
    /// a token bucket's burst size is meant to cover the
    /// largest packet (RFC 2698). A full bucket therefore
    /// lets that one packet through and carries the excess
    /// as debt the refill must repay, so the long-run lane
    /// rate stays exact.
    pub fn try_take(&mut self, now_ns: u64, len: u64) -> bool {
        self.refill(now_ns);
        let cost = (len as i128) * 1000;
        let cap = (self.rate * 1000) as i128;
        if self.tokens as i128 >= cost
            || (self.rate > 0 && self.tokens as i128 == cap && cost > cap)
        {
            self.tokens = (self.tokens as i128 - cost).max(i64::MIN as i128) as i64;
            true
        } else {
            false
        }
    }

    fn refill(&mut self, now_ns: u64) {
        let elapsed = now_ns.saturating_sub(self.at);
        if elapsed == 0 {
            return;
        }
        self.at = now_ns;
        // Carry the sub-milli-byte remainder: truncating it
        // while still advancing the clock discarded most of
        // the refill when small packets were checked back to
        // back, each earning a fraction of a milli-byte.
        let num = elapsed as u128 * self.rate as u128 + self.rem as u128;
        let add = num / 1_000_000;
        self.rem = (num % 1_000_000) as u64;
        let cap = (self.rate * 1000) as i64;
        // Room includes repaying any oversize debt first.
        let room = cap as i128 - self.tokens as i128;
        if add as i128 >= room {
            // A full bucket banks nothing past its size,
            // remainder included.
            self.tokens = cap;
            self.rem = 0;
        } else {
            self.tokens += add as i64;
        }
    }
}

/// The priority lane, one bucket per direction. The cap is
/// per direction ("each way") and so are the pacers, but a
/// single shared lane let small download packets spend the
/// whole quarter-cap credit, so upload DNS and game packets
/// queued behind bulk traffic even though their own
/// direction's lane had earned its share untouched. A token
/// bucket meters one stream (RFC 2697); upload and download
/// are two streams with two caps, so each meters its own.
#[derive(Clone)]
pub struct Lanes {
    up: Lane,
    down: Lane,
}

impl Lanes {
    pub fn new(cap: u64, now_ns: u64) -> Self {
        Self {
            up: Lane::new(cap, now_ns),
            down: Lane::new(cap, now_ns),
        }
    }

    pub fn set_cap(&mut self, cap: u64, now_ns: u64) {
        self.up.set_cap(cap, now_ns);
        self.down.set_cap(cap, now_ns);
    }

    pub fn try_take(&mut self, outbound: bool, now_ns: u64, len: u64) -> bool {
        if outbound {
            self.up.try_take(now_ns, len)
        } else {
            self.down.try_take(now_ns, len)
        }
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
    let (targets, base): (Vec<usize>, bool) = if k < n {
        (order[k..].to_vec(), false)
    } else {
        (order.clone(), true)
    };
    let m = targets.len() as u64;
    let each = remaining / m;
    let mut extra = remaining % m;
    // Largest asks take the rounding remainder.
    for &i in targets.iter().rev() {
        let add = each
            + if extra > 0 {
                extra -= 1;
                1
            } else {
                0
            };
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

/// Quantize raw shares to whole steps so small tick-to-tick
/// moves do not republish the policy. Largest remainder keeps
/// the total within the budget. The step is 0.5% of the
/// budget, floored at 1 B/s, and never more than a quarter
/// of the equal share: the old step (5%, at least 1 KB/s,
/// capped at budget/apps) had exactly as many steps as apps
/// once more than 20 background apps shared the budget, so
/// every app quantized to one step and fair shares collapsed
/// to equal shares however uneven the demands were. With at
/// least four steps per app on average, a heavy app keeps
/// its lead and a light one its small share. When the
/// budget can pay for it, every share is at least one step,
/// taken from the largest holders if rounding left a zero --
/// a zero share means "no cap" to the engine.
pub fn quantize_shares(raw: &[u64], budget: u64) -> Vec<u64> {
    let n = raw.len();
    if n == 0 || budget == 0 {
        return vec![0; n];
    }
    let step = (budget / 200).max(1).min((budget / (4 * n as u64)).max(1));
    let units_total = (budget / step).max(1);
    let mut units: Vec<u64> = raw.iter().map(|v| v / step).collect();
    // Largest remainder first; ties keep input order.
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(raw[i] % step));
    let mut sum: u64 = units.iter().sum();
    let mut k = 0;
    while sum < units_total {
        units[order[k % n]] += 1;
        sum += 1;
        k += 1;
    }
    // Raw shares summing past the budget: trim from the
    // smallest remainders, keeping everyone non-zero while
    // that is still possible.
    let mut k = 0;
    while sum > units_total {
        let i = order[n - 1 - (k % n)];
        if units[i] > 1 || (units_total as usize) < n && units[i] > 0 {
            units[i] -= 1;
            sum -= 1;
        }
        k += 1;
    }
    // No zero shares while the budget can floor everyone.
    if units_total as usize >= n {
        for i in 0..n {
            if units[i] == 0 {
                if let Some(donor) = (0..n).filter(|&j| units[j] > 1).max_by_key(|&j| units[j]) {
                    units[donor] -= 1;
                    units[i] = 1;
                }
            }
        }
    }
    units.into_iter().map(|u| u * step).collect()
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
        assert!(
            sent as f64 / (secs + 0.001) <= 10_500.0,
            "rate {}",
            sent as f64 / (secs + 0.001)
        );
        // And the first packet cannot be followed by a free 8 KB.
        let mut p2 = Pacer::new(10_000);
        let first = p2.delay(now, 1400);
        assert_eq!(first, 0);
        let second = p2.delay(now, 1400);
        assert!(
            second > 0,
            "the second packet must already wait at a 10 KB/s cap"
        );
    }

    #[test]
    fn lane_never_outruns_a_small_cap() {
        // The old lane started with 64 KB of credit at any cap
        // and refilled at least 4 KB/s, so a 1 KB/s limit let
        // small packets through at over four times the cap.
        let t0 = 5_000_000_000u64;
        let mut lane = Lane::new(1_000, t0);
        // Initial burst is a quarter second of the cap: 250 B.
        assert!(lane.try_take(t0, 128));
        assert!(lane.try_take(t0, 122));
        assert!(!lane.try_take(t0, 1));
        // One second later exactly 250 B has refilled.
        assert!(lane.try_take(t0 + 1_000_000_000, 250));
        assert!(!lane.try_take(t0 + 1_000_000_000, 1));
        // Idle time cannot bank more than the one-second burst.
        assert!(lane.try_take(t0 + 61_000_000_000, 250));
        assert!(!lane.try_take(t0 + 61_000_000_000, 1));
    }

    #[test]
    fn lane_refills_continuously_not_in_window_bursts() {
        // A fixed one-second window allowed twice the credit
        // across its boundary; continuous refill allows only
        // what the elapsed time earned.
        let t0 = 5_000_000_000u64;
        let mut lane = Lane::new(40_000, t0); // lane rate 10 KB/s
        assert!(lane.try_take(t0, 10_000));
        assert!(!lane.try_take(t0, 1));
        // 100 ms earns exactly 1,000 B.
        assert!(lane.try_take(t0 + 100_000_000, 1_000));
        assert!(!lane.try_take(t0 + 100_000_000, 1));
        // A failed take spends nothing: 10 ms later the 100 B
        // earned is still whole.
        assert!(!lane.try_take(t0 + 100_000_000, 500));
        assert!(lane.try_take(t0 + 110_000_000, 100));
    }

    #[test]
    fn lane_refill_survives_back_to_back_checks() {
        // Cap 10 KB/s: lane rate 2,500 B/s. Checked every
        // 100 ns, each check earns 0.25 milli-bytes; the old
        // refill truncated that to zero and still advanced
        // its clock, so a flood of small packets checked
        // back to back starved the lane of its refill.
        let t0 = 5_000_000_000u64;
        let mut lane = Lane::new(10_000, t0);
        assert!(lane.try_take(t0, 2_500));
        assert!(!lane.try_take(t0, 1));
        // 4,000 checks over 400 us earn exactly 1 byte.
        for i in 1..4_000u64 {
            assert!(!lane.try_take(t0 + i * 100, 1));
        }
        assert!(lane.try_take(t0 + 400_000, 1));
        assert!(!lane.try_take(t0 + 400_000, 1));
        // The remainder is not banked past a full bucket:
        // idle to full, spend it all, and the next byte
        // still takes its full 400 us.
        let t1 = t0 + 10_000_000_000;
        assert!(lane.try_take(t1, 2_500));
        assert!(!lane.try_take(t1 + 399_900, 1));
        assert!(lane.try_take(t1 + 400_000, 1));
    }

    #[test]
    fn lane_shrinks_with_the_cap() {
        let t0 = 5_000_000_000u64;
        let mut lane = Lane::new(1_000_000, t0); // lane capped 64 KB/s
        assert!(lane.try_take(t0, 64 * 1024));
        assert!(!lane.try_take(t0, 1));
        // Lowering the cap clamps banked credit to the new lane.
        let mut lane = Lane::new(1_000_000, t0);
        lane.set_cap(4_000, t0);
        assert!(lane.try_take(t0, 1_000));
        assert!(!lane.try_take(t0, 1));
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

    #[test]
    fn quantized_focus_shares_never_leave_an_app_uncapped() {
        // 30 background apps on the default 100 KB/s budget:
        // the old fixed 5 KB/s step had only 20 steps, so 10
        // apps got a zero share — no cap at all in Focus.
        // Now nobody is zero, the total is the whole budget,
        // and equal demands stay within one 500 B/s step of
        // each other.
        let raw = split_budget(&[0; 30], 100_000);
        let shares = quantize_shares(&raw, 100_000);
        assert!(shares.iter().all(|&v| v >= 3_000), "{shares:?}");
        assert!(shares.iter().all(|&v| v <= 3_500), "{shares:?}");
        assert_eq!(shares.iter().sum::<u64>(), 100_000);
        // 15 apps on a 10 KB/s budget: the 1 KB/s step floor
        // left 5 uncapped the same way.
        let raw = split_budget(&[0; 15], 10_000);
        let shares = quantize_shares(&raw, 10_000);
        assert!(
            shares.iter().all(|&v| (600..=700).contains(&v)),
            "{shares:?}"
        );
        assert_eq!(shares.iter().sum::<u64>(), 10_000);
        // A heavy app keeps its lead exactly and the light
        // ones keep their small shares, not one fat step.
        let shares = quantize_shares(&[95_000, 1_000, 1_000, 1_000, 1_000, 1_000], 100_000);
        assert_eq!(shares, vec![95_000, 1_000, 1_000, 1_000, 1_000, 1_000]);
        // Ordinary shares quantize exactly as before.
        assert_eq!(
            quantize_shares(&[60_000, 40_000], 100_000),
            vec![60_000, 40_000]
        );
        // A budget smaller than the app count cannot floor
        // everyone; the total still never passes the budget.
        let shares = quantize_shares(&[1, 1, 0], 2);
        assert_eq!(shares.iter().sum::<u64>(), 2);
        assert!(quantize_shares(&[], 100_000).is_empty());
        assert_eq!(quantize_shares(&[5, 5], 0), vec![0, 0]);
    }

    #[test]
    fn focus_shares_stay_fair_past_twenty_apps() {
        // 25 apps, one taking half the budget and 24 sharing
        // the rest: the old step (budget/apps past 20 apps)
        // gave every app exactly one step -- 4,000 each --
        // however uneven the demands. Exact now: the heavy
        // app keeps 50,000 and each light app its raw share
        // rounded to the 500 B/s step (2,083 -> 2,000, with
        // the largest remainders taking the spare steps).
        let mut raw = vec![50_000u64];
        raw.extend(std::iter::repeat_n(50_000 / 24, 24));
        let shares = quantize_shares(&raw, 100_000);
        assert_eq!(shares[0], 50_000);
        assert!(
            shares[1..].iter().all(|&v| v == 2_000 || v == 2_500),
            "{shares:?}"
        );
        assert_eq!(shares.iter().sum::<u64>(), 100_000);
        // A 1 B/s floor: a tiny budget still floors every
        // app at a real cap instead of a zero (no cap).
        let shares = quantize_shares(&[97, 1, 1, 1], 100);
        assert!(shares.iter().all(|&v| v >= 1), "{shares:?}");
        assert_eq!(shares.iter().sum::<u64>(), 100);
    }

    #[test]
    fn a_rate_change_rescales_the_byte_debt_not_the_clock() {
        let now = 5_000_000_000u64;
        // 10 KB/s, burst credit 120 ms: charging 16,200 B puts
        // the clock exactly 1.5 s out (15,000 B of debt).
        let mut p = Pacer::new(10_000);
        p.delay(now, 16_200);
        assert_eq!(p.wait(now), 1_500_000_000);
        // Raising the limit tenfold used to keep the 1.5 s
        // wait; the same 15,000 B clears in 150 ms at 100 KB/s.
        p.set_rate(100_000, now);
        assert_eq!(p.wait(now), 150_000_000);
        // Lowering it back restores the 1.5 s exactly.
        p.set_rate(10_000, now);
        assert_eq!(p.wait(now), 1_500_000_000);
        // A same-rate call changes nothing.
        p.set_rate(10_000, now);
        assert_eq!(p.wait(now), 1_500_000_000);
        // Debt past the cap stays capped: 1.5 s at 100 KB/s
        // lowered to 10 KB/s would be 15 s, held at 1.5 s.
        let mut p = Pacer::new(100_000);
        p.delay(now, 151_200);
        assert_eq!(p.wait(now), 1_500_000_000);
        p.set_rate(10_000, now);
        assert_eq!(p.wait(now), MAX_WAIT_NS);
        // Idle burst credit is bytes too: 120 ms at 10 KB/s is
        // 1,200 B, which is 12 ms of credit at 100 KB/s.
        let mut p = Pacer::new(10_000);
        p.set_rate(100_000, now);
        assert_eq!(p.t, now - 12_000_000);
        assert_eq!(p.delay(now, 1_200), 0);
        // Rescaling never forgives a fraction of the debt.
        assert_eq!(rescaled_wait(1, 10_000, 100_000), 1);
        assert_eq!(rescaled_wait(150_000_000, 100_000, 10_000), 1_500_000_000);
    }

    #[test]
    fn a_lowered_limit_never_parks_held_packets_past_the_wait_cap() {
        let now = 5_000_000_000u64;
        // Due in 1.5 s at 100 KB/s, lowered to 10 KB/s: the
        // same bytes would wait 15 s, past the 2 s over-age
        // drop, so the packet died stale in the queue. The
        // pacer caps its own debt at 1.5 s; held dues now
        // take the same cap.
        assert_eq!(
            rescaled_due(now, now + 1_500_000_000, 100_000, 10_000),
            now + MAX_WAIT_NS
        );
        // Ordinary rescales stay exact both ways.
        assert_eq!(
            rescaled_due(now, now + 150_000_000, 10_000, 100_000),
            now + 15_000_000
        );
        assert_eq!(
            rescaled_due(now, now + 15_000_000, 100_000, 10_000),
            now + 150_000_000
        );
        // A due already reached is never pushed back out.
        assert_eq!(rescaled_due(now, now - 1, 100_000, 10_000), now - 1);
        assert_eq!(rescaled_due(now, now, 100_000, 10_000), now);
        // Capping keeps queue order: later dues never pass
        // earlier ones.
        let dues = [100_000_000u64, 500_000_000, 1_500_000_000];
        let out: Vec<u64> = dues
            .iter()
            .map(|&d| rescaled_due(now, now + d, 100_000, 10_000))
            .collect();
        assert!(out.windows(2).all(|w| w[0] <= w[1]));
    }

    #[test]
    fn the_lane_charges_the_same_wire_bytes_as_the_pacer() {
        // Nothing is charged under the 84-byte minimum frame.
        assert_eq!(wire_len(0), 84);
        assert_eq!(wire_len(40), 84);
        assert_eq!(wire_len(84), 84);
        assert_eq!(wire_len(85), 85);
        assert_eq!(wire_len(1500), 1500);
        // Cap 40 KB/s: the lane holds 10,000 B of credit.
        // Charged at wire length, 40-byte packets spend 84
        // each, so exactly 119 fit (9,996 B) and the next
        // waits; charged at raw IP length 250 would have
        // fit, over half the cap through a quarter lane.
        let t0 = 5_000_000_000u64;
        let mut lane = Lane::new(40_000, t0);
        let mut taken = 0;
        while lane.try_take(t0, wire_len(40)) {
            taken += 1;
        }
        assert_eq!(taken, 119);
    }

    #[test]
    fn each_direction_holds_its_own_queue_room() {
        // Room is a quarter second of the cap, floored at
        // 64 KB and capped at 2 MB, exactly.
        assert_eq!(queue_limit(10_000), 64 * 1024);
        assert_eq!(queue_limit(1_000_000), 250_000);
        assert_eq!(queue_limit(10_000_000), 2 * 1024 * 1024);
        // A download queue holding its full 2 MB room does
        // not refuse an upload packet: only the upload
        // queue's own bytes are counted against it.
        assert!(queue_fits(0, 1_500, 10_000_000));
        // The boundary itself is exact both ways.
        assert!(queue_fits(248_500, 1_500, 1_000_000));
        assert!(!queue_fits(248_501, 1_500, 1_000_000));
        assert!(!queue_fits(250_000, 1, 1_000_000));
    }

    #[test]
    fn a_full_debt_refuses_new_packets_instead_of_bursting_them() {
        // 10 KB/s, 1,500 B packets arriving together. Burst
        // credit is 120 ms, each packet costs 150 ms, so
        // queued dues step 30, 180, ..., 1,380 ms and the
        // debt is then full. Before, the queue (64 KB at
        // this cap) kept admitting: 33 more packets all due
        // at the 1.5 s cap instant, 49.5 KB released as one
        // burst — five seconds of budget at once.
        let now = 5_000_000_000u64;
        let mut p = Pacer::new(10_000);
        assert_eq!(p.delay(now, 1_500), 0); // rides the burst
        let mut dues = Vec::new();
        while p.admits(now) {
            dues.push(p.delay(now, 1_500));
        }
        assert_eq!(
            dues,
            vec![
                30_000_000,
                180_000_000,
                330_000_000,
                480_000_000,
                630_000_000,
                780_000_000,
                930_000_000,
                1_080_000_000,
                1_230_000_000,
                1_380_000_000,
            ]
        );
        // Refusal is exact and changes nothing: the debt
        // stays at the cap however often it is asked.
        assert_eq!(p.wait(now), MAX_WAIT_NS);
        assert!(!p.admits(now));
        assert_eq!(p.wait(now), MAX_WAIT_NS);
        // One packet-cost later there is room again, and
        // the next due continues the spacing, not the burst.
        assert!(p.admits(now + 150_000_000));
        assert_eq!(p.delay(now + 150_000_000, 1_500), 1_350_000_000);
    }

    #[test]
    fn each_direction_spends_its_own_lane_credit() {
        // Cap 40 KB/s each way: each lane holds 10,000 B.
        // Draining the download lane used to drain the one
        // shared bucket, so an upload DNS packet queued
        // behind bulk traffic on a direction whose lane
        // share was never touched.
        let t0 = 5_000_000_000u64;
        let mut lanes = Lanes::new(40_000, t0);
        assert!(lanes.try_take(false, t0, 10_000));
        assert!(!lanes.try_take(false, t0, 1));
        // The upload lane is whole, exactly.
        assert!(lanes.try_take(true, t0, 10_000));
        assert!(!lanes.try_take(true, t0, 1));
        // Refills are per direction too: 100 ms earns each
        // lane 1,000 B, and spending one leaves the other.
        assert!(lanes.try_take(false, t0 + 100_000_000, 1_000));
        assert!(!lanes.try_take(false, t0 + 100_000_000, 1));
        assert!(lanes.try_take(true, t0 + 100_000_000, 1_000));
        assert!(!lanes.try_take(true, t0 + 100_000_000, 1));
        // A cap change clamps both buckets, not just one.
        let mut lanes = Lanes::new(1_000_000, t0);
        lanes.set_cap(4_000, t0);
        assert!(lanes.try_take(true, t0, 1_000));
        assert!(!lanes.try_take(true, t0, 1));
        assert!(lanes.try_take(false, t0, 1_000));
        assert!(!lanes.try_take(false, t0, 1));
    }

    #[test]
    fn an_oversize_dns_packet_uses_a_full_bucket_and_repays_it() {
        // Cap 1 KB/s: lane rate 250 B/s, bucket 250 B. A
        // 1,500 B DNS answer is bigger than the whole bucket,
        // so it could never take the lane however long the
        // bucket sat full. A full bucket lets it through and
        // the 1,250 B excess is debt: exactly five seconds of
        // refill brings the bucket back to zero, and the next
        // byte takes its full 4 ms.
        let t0 = 5_000_000_000u64;
        let mut lane = Lane::new(1_000, t0);
        assert!(lane.try_take(t0, 1_500));
        assert!(!lane.try_take(t0, 1));
        assert!(!lane.try_take(t0 + 5_000_000_000, 1));
        assert!(!lane.try_take(t0 + 5_003_999_999, 1));
        assert!(lane.try_take(t0 + 5_004_000_000, 1));
        // Not full, no oversize: spending 128 B leaves 122 B,
        // and the big packet waits the 512 ms the refill
        // needs to fill the bucket again.
        let mut lane = Lane::new(1_000, t0);
        assert!(lane.try_take(t0, 128));
        assert!(!lane.try_take(t0, 1_500));
        assert!(!lane.try_take(t0 + 511_999_999, 1_500));
        assert!(lane.try_take(t0 + 512_000_000, 1_500));
        // A lane with no refill at all never lends.
        let mut lane = Lane::new(3, t0);
        assert!(!lane.try_take(t0, 128));
    }

    #[test]
    fn cloned_pacer_and_lane_keep_their_debt_exactly() {
        // The churn tombstone: a shape removed and revived
        // from its clone must not regain burst or lane
        // credit it had already spent.
        let t0 = 5_000_000_000u64;
        let mut p = Pacer::new(10_000);
        p.delay(t0, 16_200);
        assert_eq!(p.wait(t0), 1_500_000_000);
        let revived = p.clone();
        assert_eq!(revived.wait(t0), 1_500_000_000);
        // Debt still decays at the rate, no faster.
        assert_eq!(revived.wait(t0 + 500_000_000), 1_000_000_000);
        let mut lanes = Lanes::new(40_000, t0);
        assert!(lanes.try_take(true, t0, 10_000));
        let mut revived = lanes.clone();
        assert!(!revived.try_take(true, t0, 1));
        // 100 ms of refill earns exactly 1,000 B back.
        assert!(revived.try_take(true, t0 + 100_000_000, 1_000));
        assert!(!revived.try_take(true, t0 + 100_000_000, 1));
        // The untouched direction keeps its own credit.
        assert!(revived.try_take(false, t0, 10_000));
    }

    #[test]
    fn control_packets_charged_at_wire_length_exactly() {
        // A 40-byte bare ACK is charged the 84-byte minimum
        // frame, a full-size packet its own length.
        assert_eq!(wire_len(40), 84);
        assert_eq!(wire_len(84), 84);
        assert_eq!(wire_len(1500), 1500);
        // At a 100 KB/s cap each charged ACK costs exactly
        // 84 * 1e9 / 100_000 = 840_000 ns of pacer clock.
        // Burst credit is 1_200 B = 12 ms, so the first 15
        // ACKs (12.6 ms of debt) still wait 0 at the instant
        // they arrive, and after 20 the next packet waits
        // exactly 20 * 840_000 - 12_000_000 = 4_800_000 ns:
        // a control flood is no longer free.
        let t0 = 1_000_000_000u64;
        let mut pacer = Pacer::new(100_000);
        for i in 0..20 {
            let wait = pacer.delay(t0, wire_len(40));
            if i < 15 {
                assert_eq!(wait, 0, "ack {i}");
            }
        }
        assert_eq!(pacer.wait(t0), 4_800_000);
        assert_eq!(pacer.wait(t0 + 4_800_000), 0);
    }
}
