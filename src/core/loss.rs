//! When dropped ETW traffic is worth warning about. The
//! session counters (events not recorded, real-time buffers
//! not delivered) only ever grow for the life of a session,
//! so "counter above zero" warns forever after one bad
//! moment. The warning belongs to recent loss: it shows
//! while either counter is still climbing and clears a
//! minute after the last increase.

/// The pid an Airo trace-session name belongs to, when it is
/// not this process's own session: `Airo-<pid>` /
/// `AiroNames-<pid>` with a plain decimal pid and nothing
/// else. A crashed Airo leaves its real-time sessions behind
/// under a dead pid; the next launch sweeps exactly those
/// (and only when that pid is provably gone — a reused pid
/// keeps its session, since it may be a live second copy).
pub fn orphan_session_pid(name: &str, prefix: &str, own_pid: u32) -> Option<u32> {
    let rest = name.strip_prefix(prefix)?;
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let pid: u32 = rest.parse().ok()?;
    (pid != 0 && pid != own_pid).then_some(pid)
}

/// Seconds the warning stays up after the last increase.
pub const WARN_SECS: f64 = 60.0;
/// Seconds between loss-counter polls. Time-based, never
/// tick-based: the sampler ticks every 500 ms visible but
/// every 2 s hidden, so a tick-count cadence stretched the
/// pool-growth reaction to 5 s visible and 20 s in the
/// tray -- each doubling another whole wait while the
/// burst that filled the pool kept discarding events.
pub const POLL_SECS: f64 = 1.0;

/// Is a loss poll due at monotonic time `now`, given the
/// last poll's time? The first poll is always due, and a
/// clock reading behind the last poll (which a monotonic
/// clock should never give) polls again rather than
/// waiting out a gap that may never close.
pub fn poll_due(last: Option<f64>, now: f64) -> bool {
    match last {
        None => true,
        Some(last) => !(now - last >= 0.0 && now - last < POLL_SECS),
    }
}
/// Buffer-pool ceiling the session starts with. Buffers are
/// only allocated as they fill, so a higher ceiling costs
/// nothing until a burst actually needs it.
pub const START_MAX_BUFFERS: u32 = 64;
/// Growth stops here: 256 buffers of 128 KB is a 32 MB pool,
/// already far beyond a consumer that is merely behind.
pub const MAX_MAX_BUFFERS: u32 = 256;
/// The host-name (DNS) session's pool: it starts where it
/// always did, and growth stops at 64 buffers of 64 KB
/// (4 MB), plenty for lookup bursts.
pub const NAMES_START_BUFFERS: u32 = 16;
pub const NAMES_MAX_BUFFERS: u32 = 64;
/// LogFileMode for a live pool-growth update
/// (EVENT_TRACE_REAL_TIME_MODE). Unlike FlushTimer and
/// MaximumBuffers, where 0 means "leave it", a LogFileMode
/// of 0 in an update turns real-time consuming OFF -- so
/// the growth ask that was meant to stop dropped events
/// would have stopped delivery itself. Naming the
/// real-time bit keeps it on; Windows ORs it with the
/// session's current modes, so the traffic session's
/// millisecond flush timer survives too.
pub const UPDATE_LOG_FILE_MODE: u32 = 0x0000_0100;

/// One session query: cumulative loss counters plus the
/// pool's allocated/free buffer counts, so pressure can be
/// seen before it turns into loss.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Reading {
    pub events_lost: u32,
    pub buffers_lost: u32,
    pub allocated: u32,
    pub free: u32,
    /// The ceiling ETW actually holds, which it may have
    /// raised above the ask (it reserves at least two
    /// buffers per logical processor). 0 when unknown.
    pub ceiling: u32,
    /// Which incarnation of the session this reading came
    /// from, bumped by the session owner on every start.
    /// Counters alone cannot tell a fresh session whose
    /// loss already equals the dead session's total from
    /// the dead session sitting flat. 0 = not reported.
    pub generation: u64,
}

impl Reading {
    fn lost(&self) -> (u32, u32) {
        (self.events_lost, self.buffers_lost)
    }
}

pub struct LossWatch {
    /// Last (events lost, real-time buffers lost) seen.
    last: Option<(u32, u32)>,
    /// Generation of the session `last` came from.
    last_generation: Option<u64>,
    /// Monotonic second the warning expires.
    warn_until: f64,
    /// Pool ceiling currently asked of the session.
    max_buffers: u32,
    /// Ceiling a fresh session starts from.
    start: u32,
    /// Growth stops here.
    cap: u32,
}

impl Default for LossWatch {
    fn default() -> Self {
        Self::with_pool(START_MAX_BUFFERS, MAX_MAX_BUFFERS)
    }
}

impl LossWatch {
    /// A watch for a session with its own pool bounds (the
    /// host-name session is smaller than the traffic one).
    pub fn with_pool(start: u32, cap: u32) -> Self {
        Self {
            last: None,
            last_generation: None,
            warn_until: 0.0,
            max_buffers: start,
            start,
            cap,
        }
    }

    /// Feed one counter reading (`None` when the query
    /// failed) at monotonic time `now` seconds. Returns
    /// whether the warning should show, plus a new pool
    /// ceiling to ask the session for when loss is still
    /// climbing: warning about dropped events while leaving
    /// the pool that dropped them untouched just drops the
    /// next burst too. The ceiling doubles per climbing
    /// reading, up to the watch's cap.
    pub fn observe(&mut self, now: f64, reading: Option<Reading>) -> (bool, Option<u32>) {
        let mut grow = None;
        if let Some(reading) = reading {
            let cur = reading.lost();
            // A fresh session: a counter went backwards, or
            // the owner reports a new generation. The
            // generation matters when the fresh session's
            // counters happen to equal the dead one's --
            // counters alone read that as "flat, nothing
            // new" and the new session's loss (and its
            // small starting pool) went unwarned and
            // ungrown.
            let fresh = self
                .last
                .is_some_and(|prev| cur.0 < prev.0 || cur.1 < prev.1)
                || (reading.generation != 0
                    && self
                        .last_generation
                        .is_some_and(|g| g != reading.generation));
            let climbing = match self.last {
                // First reading: loss already on the books
                // happened since the session started, which
                // is recent enough to name once.
                None => cur != (0, 0),
                // Fresh session: its own loss counts, the old
                // session's warning and pool do not carry over.
                Some(_) if fresh => {
                    self.max_buffers = self.start;
                    cur != (0, 0)
                }
                Some(prev) => cur != prev,
            };
            // ETW may hold a different ceiling than Airo
            // asked for: higher (it reserves buffers per
            // processor) or lower (the non-paged pool it
            // draws from is capped, so the ask is not
            // always honored). Adopt the real one either
            // way: pressure is measured against it, and a
            // growth ask doubles it instead of naming a
            // smaller number and shrinking the pool it
            // meant to grow -- or, when the ask was
            // capped, waiting for an allocated count the
            // pool can never reach before growing.
            if reading.ceiling > 0 {
                self.max_buffers = reading.ceiling;
            }
            // Pool pressure: every buffer ETW may allocate
            // is allocated and almost none are free, so the
            // next burst discards events. Grow now, before
            // the loss the warning would only report after.
            // Below the ceiling ETW can still allocate on
            // demand, so a low free count alone is no ask.
            let pressure =
                reading.allocated >= self.max_buffers && reading.free <= reading.allocated / 8;
            if climbing {
                self.warn_until = now + WARN_SECS;
            }
            if climbing || pressure {
                if self.max_buffers < self.cap {
                    self.max_buffers = (self.max_buffers * 2).min(self.cap);
                    grow = Some(self.max_buffers);
                }
            } else if fresh {
                // Fresh session, clean so far: clear at once.
                self.warn_until = now;
            }
            self.last = Some(cur);
            if reading.generation != 0 {
                self.last_generation = Some(reading.generation);
            }
        }
        // A failed query neither clears nor extends: the
        // warning simply runs out on schedule.
        (now < self.warn_until, grow)
    }

    /// The session refused a growth ask: step back so the
    /// next climbing reading retries the same ceiling
    /// instead of skipping past it.
    pub fn grow_failed(&mut self) {
        self.max_buffers = (self.max_buffers / 2).max(self.start);
    }
}

/// Did the real-time consumer end on its own? ProcessTrace
/// returns when the session stops, so any return Airo did
/// not ask for -- an error, ERROR_CANCELLED, even success
/// after an outside stop -- means nobody is draining the
/// session any more. Left running, it keeps taking kernel
/// buffers and discarding every one, and the loss watch
/// would grow its pool to the cap feeding a dead consumer.
/// The caller stops the session instead, the same cleanup
/// a consumer that never opened already gets.
pub fn consumer_died(stopped_by_us: bool, _rc: u32) -> bool {
    !stopped_by_us
}

/// What the consumer thread does after ProcessTrace returns.
/// A return Airo asked for (its own stop) ends the thread.
/// Any other return -- the session stopped from outside, a
/// cancelled or failed processing call, a consumer that never
/// opened -- restarts the session after the shared restart
/// backoff instead of leaving measurement off until Airo is
/// relaunched: the other workers already recover this way,
/// and a dead consumer was the one fault that never healed.
/// The error stays up while restarting and clears only when
/// a session is live again, so the picture never claims
/// measurement that is not happening.
#[derive(Debug, PartialEq, Eq)]
pub enum ConsumerStep {
    Exit,
    Restart,
}

pub fn consumer_step(stopped_by_us: bool, rc: u32) -> ConsumerStep {
    if consumer_died(stopped_by_us, rc) {
        ConsumerStep::Restart
    } else {
        ConsumerStep::Exit
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orphan_session_names_parse_strictly() {
        assert_eq!(orphan_session_pid("Airo-1234", "Airo-", 99), Some(1234));
        assert_eq!(
            orphan_session_pid("AiroNames-1234", "AiroNames-", 99),
            Some(1234)
        );
        // Own session, other tools, and malformed names: never.
        assert_eq!(orphan_session_pid("Airo-99", "Airo-", 99), None);
        assert_eq!(orphan_session_pid("AiroNames-1234", "Airo-", 99), None);
        assert_eq!(orphan_session_pid("Airo-", "Airo-", 99), None);
        assert_eq!(orphan_session_pid("Airo-12x", "Airo-", 99), None);
        assert_eq!(orphan_session_pid("Airo-0", "Airo-", 99), None);
        assert_eq!(orphan_session_pid("NT Kernel Logger", "Airo-", 99), None);
    }

    fn some(events_lost: u32, buffers_lost: u32) -> Option<Reading> {
        Some(Reading {
            events_lost,
            buffers_lost,
            allocated: 0,
            free: 0,
            ceiling: 0,
            generation: 0,
        })
    }

    #[test]
    fn warning_follows_recent_loss_not_the_cumulative_total() {
        let mut w = LossWatch::default();
        // Clean session: never warns.
        assert!(!w.observe(0.0, some(0, 0)).0);
        assert!(!w.observe(100.0, some(0, 0)).0);
        // First drop at t=110: warns, still up at +59.9 s.
        assert!(w.observe(110.0, some(3, 0)).0);
        assert!(w.observe(169.9, some(3, 0)).0);
        // Same total at +60 s: cleared, and stays cleared
        // however long the old total sits there.
        assert!(!w.observe(170.0, some(3, 0)).0);
        assert!(!w.observe(10_000.0, some(3, 0)).0);
        // A buffer-only increase warns again on its own.
        assert!(w.observe(10_010.0, some(3, 1)).0);
        assert!(!w.observe(10_070.0, some(3, 1)).0);
        // Fresh session (counters reset) with loss already
        // on its books warns; reset to clean clears at once.
        assert!(w.observe(20_000.0, some(1, 0)).0);
        assert!(!w.observe(20_005.0, some(0, 0)).0);
        // Loss present at the very first reading warns once.
        let mut w2 = LossWatch::default();
        assert!(w2.observe(5.0, some(0, 2)).0);
        assert!(!w2.observe(65.0, some(0, 2)).0);
        // A failed query keeps the warning until it expires,
        // then lets it clear.
        let mut w3 = LossWatch::default();
        assert!(w3.observe(0.0, some(1, 0)).0);
        assert!(w3.observe(30.0, None).0);
        assert!(!w3.observe(60.0, None).0);
    }

    #[test]
    fn climbing_loss_grows_the_pool_until_the_ceiling() {
        let mut w = LossWatch::default();
        // Clean readings never ask for growth.
        assert_eq!(w.observe(0.0, some(0, 0)), (false, None));
        assert_eq!(w.observe(5.0, some(0, 0)), (false, None));
        // Each climbing reading doubles the ceiling:
        // 64 -> 128 -> 256, then growth stops at the cap
        // while the warning keeps showing.
        assert_eq!(w.observe(10.0, some(4, 0)), (true, Some(128)));
        assert_eq!(w.observe(15.0, some(9, 0)), (true, Some(256)));
        assert_eq!(w.observe(20.0, some(30, 1)), (true, None));
        // A flat total asks for nothing.
        assert_eq!(w.observe(25.0, some(30, 1)), (true, None));
        // A refused ask is retried at the same ceiling on
        // the next climb, not skipped.
        w.grow_failed();
        assert_eq!(w.observe(30.0, some(31, 1)), (true, Some(256)));
        // Fresh session: pool resets, its own loss grows it.
        assert_eq!(w.observe(40.0, some(1, 0)), (true, Some(128)));
        // Fresh and clean: warning clears, no growth.
        assert_eq!(w.observe(45.0, some(0, 0)), (false, None));
        // Failed queries never grow the pool.
        assert_eq!(w.observe(50.0, None), (false, None));
    }
    #[test]
    fn pool_pressure_grows_the_ceiling_before_any_loss() {
        let pool = |allocated, free| {
            Some(Reading {
                events_lost: 0,
                buffers_lost: 0,
                allocated,
                free,
                ceiling: 0,
                generation: 0,
            })
        };
        let mut w = LossWatch::default();
        // Below the 64 ceiling ETW allocates on demand: even
        // zero free buffers ask for nothing.
        assert_eq!(w.observe(0.0, pool(32, 0)), (false, None));
        // At the ceiling with more than an eighth free: fine.
        assert_eq!(w.observe(5.0, pool(64, 9)), (false, None));
        // At the ceiling, an eighth free: grow, no warning --
        // nothing was lost yet.
        assert_eq!(w.observe(10.0, pool(64, 8)), (false, Some(128)));
        // Pressure at the new ceiling grows again, then the
        // cap holds however hard the pool is pressed.
        assert_eq!(w.observe(15.0, pool(128, 16)), (false, Some(256)));
        assert_eq!(w.observe(20.0, pool(256, 0)), (false, None));
        // Pressure plus climbing loss is one doubling, not two.
        let mut w2 = LossWatch::default();
        let both = Some(Reading {
            events_lost: 7,
            buffers_lost: 0,
            allocated: 64,
            free: 0,
            ceiling: 0,
            generation: 0,
        });
        assert_eq!(w2.observe(0.0, both), (true, Some(128)));
    }

    #[test]
    fn a_ceiling_etw_raised_is_never_shrunk_by_a_growth_ask() {
        // ETW raised the 64 ask to 160 (two buffers per
        // logical processor on an 80-thread machine).
        let pool = |allocated, free, ceiling| {
            Some(Reading {
                events_lost: 0,
                buffers_lost: 0,
                allocated,
                free,
                ceiling,
                generation: 0,
            })
        };
        let mut w = LossWatch::default();
        // 100 allocated is past the old 64 ask but well
        // under the real 160 ceiling: no pressure, no ask.
        assert_eq!(w.observe(0.0, pool(100, 0, 160)), (false, None));
        // Pressed at the real ceiling, the ask doubles
        // 160 toward the cap -- never the 128 that would
        // have shrunk the pool.
        assert_eq!(w.observe(5.0, pool(160, 20, 160)), (false, Some(256)));
        // A ceiling already past the cap is left alone:
        // climbing loss warns but asks for nothing.
        let mut w2 = LossWatch::default();
        let lost = Some(Reading {
            events_lost: 9,
            buffers_lost: 0,
            allocated: 512,
            free: 0,
            ceiling: 512,
            generation: 0,
        });
        assert_eq!(w2.observe(0.0, lost), (true, None));
    }

    #[test]
    fn a_ceiling_etw_capped_below_the_ask_still_shows_pressure() {
        // ETW honored only 32 of the 64 asked (its
        // non-paged pool is capped): allocated can never
        // reach the remembered 64, so pressure measured
        // against the ask would never fire.
        let pool = |allocated, free, ceiling, events_lost| {
            Some(Reading {
                events_lost,
                buffers_lost: 0,
                allocated,
                free,
                ceiling,
                generation: 0,
            })
        };
        let mut w = LossWatch::default();
        // Below the real 32 ceiling ETW allocates on
        // demand: no pressure even with nothing free.
        assert_eq!(w.observe(0.0, pool(16, 0, 32, 0)), (false, None));
        // Pressed at the real ceiling, an eighth free:
        // grow by doubling the real 32, not the ask.
        assert_eq!(w.observe(5.0, pool(32, 4, 32, 0)), (false, Some(64)));
        // The retry was capped at 32 again and loss is
        // climbing: warn, and ask the same 64 again --
        // the pool cap may have freed since -- instead
        // of escalating past a ceiling never granted.
        assert_eq!(w.observe(10.0, pool(32, 0, 32, 3)), (true, Some(64)));
        // Once the ask is honored, growth doubles from
        // the granted ceiling as usual.
        assert_eq!(w.observe(15.0, pool(64, 0, 64, 4)), (true, Some(128)));
    }

    #[test]
    fn the_names_pool_grows_within_its_own_bounds() {
        let mut w = LossWatch::with_pool(NAMES_START_BUFFERS, NAMES_MAX_BUFFERS);
        // Clean readings ask for nothing; climbing loss
        // doubles 16 -> 32 -> 64, then the names cap holds
        // (never the traffic pool's 256).
        assert_eq!(w.observe(0.0, some(0, 0)), (false, None));
        assert_eq!(w.observe(5.0, some(2, 0)), (true, Some(32)));
        assert_eq!(w.observe(10.0, some(5, 1)), (true, Some(64)));
        assert_eq!(w.observe(15.0, some(9, 1)), (true, None));
        // A refused ask retries the same ceiling.
        w.grow_failed();
        assert_eq!(w.observe(20.0, some(10, 1)), (true, Some(64)));
        // Fresh session resets to the names start, not 64.
        assert_eq!(w.observe(25.0, some(1, 0)), (true, Some(32)));
        assert_eq!(w.observe(30.0, some(0, 0)), (false, None));
    }

    #[test]
    fn a_pool_growth_update_keeps_real_time_delivery_on() {
        // Exactly the real-time bit: 0 would turn delivery
        // off, and no file/buffering mode rides along.
        assert_eq!(UPDATE_LOG_FILE_MODE, 256);
        assert_ne!(UPDATE_LOG_FILE_MODE, 0);
    }

    #[test]
    fn the_loss_poll_runs_on_time_not_on_ticks() {
        // First poll due at once, then exactly every
        // POLL_SECS: not a moment before, due on the mark.
        assert!(poll_due(None, 0.0));
        assert!(!poll_due(Some(10.0), 10.0));
        assert!(!poll_due(Some(10.0), 10.999));
        assert!(poll_due(Some(10.0), 11.0));
        assert!(poll_due(Some(10.0), 30.0));
        // A backwards reading polls again instead of
        // sticking; NaN never suppresses a poll either.
        assert!(poll_due(Some(10.0), 9.0));
        assert!(poll_due(Some(10.0), f64::NAN));
        assert_eq!(POLL_SECS, 1.0);
    }

    #[test]
    fn an_unasked_consumer_end_stops_the_session() {
        // Asked-for stop: normal however ProcessTrace
        // reports it (success, cancelled, anything).
        assert!(!consumer_died(true, 0));
        assert!(!consumer_died(true, 1223));
        assert!(!consumer_died(true, 5));
        // Unasked: died, even on a success return (the
        // session was stopped from outside) -- nobody is
        // draining it, so it must not keep discarding.
        assert!(consumer_died(false, 0));
        assert!(consumer_died(false, 1223));
        assert!(consumer_died(false, 5));
        assert!(consumer_died(false, u32::MAX));
    }

    #[test]
    fn a_dead_consumer_restarts_unless_airo_asked_it_to_stop() {
        // Airo's own stop ends the thread, however the
        // processing call reports it.
        assert_eq!(consumer_step(true, 0), ConsumerStep::Exit);
        assert_eq!(consumer_step(true, 1223), ConsumerStep::Exit);
        assert_eq!(consumer_step(true, 5), ConsumerStep::Exit);
        // Every unasked end restarts: outside stop (success
        // return), cancelled, refused, anything else.
        assert_eq!(consumer_step(false, 0), ConsumerStep::Restart);
        assert_eq!(consumer_step(false, 1223), ConsumerStep::Restart);
        assert_eq!(consumer_step(false, 5), ConsumerStep::Restart);
        assert_eq!(consumer_step(false, u32::MAX), ConsumerStep::Restart);
    }
    #[test]
    fn a_fresh_session_with_equal_counters_still_warns_and_grows() {
        let gen = |events_lost, generation| {
            Some(Reading {
                events_lost,
                buffers_lost: 0,
                allocated: 0,
                free: 0,
                ceiling: 0,
                generation,
            })
        };
        let mut w = LossWatch::default();
        // Session 1 loses 5, warning runs out, pool grew.
        assert_eq!(w.observe(0.0, gen(5, 1)), (true, Some(128)));
        assert_eq!(w.observe(100.0, gen(5, 1)), (false, None));
        // Session 2 starts and has already lost exactly 5:
        // counters alone read "flat", the generation says
        // fresh -- warn again and grow from the start pool.
        assert_eq!(w.observe(110.0, gen(5, 2)), (true, Some(128)));
        assert_eq!(w.observe(115.0, gen(5, 2)), (true, None));
        // Session 3 fresh and clean at the same counters the
        // old session died with (0 after a clean run would
        // be ambiguous too): clears at once, pool reset.
        assert_eq!(w.observe(120.0, gen(0, 3)), (false, None));
        assert_eq!(w.observe(125.0, gen(1, 3)), (true, Some(128)));
        // Generation 0 (not reported) never fakes a restart.
        assert_eq!(w.observe(200.0, gen(1, 0)), (false, None));
    }
}
