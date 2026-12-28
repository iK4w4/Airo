//! Number formatting. Values and units are split so the UI can
//! put each in its own fixed-width slot: changing digits never
//! move anything around them.

use super::settings::Mode;

/// Split a byte rate into (value, unit). Decimal units, the way
/// network rates are normally read. The value keeps a stable
/// digit count: 2 decimals below 10, 1 below 100, 0 above.
pub fn rate(bps: f64) -> (String, &'static str) {
    const UNITS: [&str; 4] = ["B/s", "KB/s", "MB/s", "GB/s"];
    let mut v = if bps.is_finite() { bps.max(0.0) } else { 0.0 };
    let mut u = 0;
    // 999.5 rounds to "1000" at 0 decimals: step up first, so a
    // value never shows four digits.
    while v >= 999.5 && u < UNITS.len() - 1 {
        v /= 1000.0;
        u += 1;
    }
    let s = if v < 9.995 {
        format!("{v:.2}")
    } else if v < 99.95 {
        format!("{v:.1}")
    } else {
        format!("{v:.0}")
    };
    (s, UNITS[u])
}

/// Split a byte total into (value, unit). Decimal units, the
/// same as the rates beside them: 1 KB = 1000 B, so a total and
/// a speed can be compared directly (binary totals read 2.4%
/// low per step next to decimal rates).
pub fn bytes(total: u64) -> (String, &'static str) {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = total as f64;
    let mut u = 0;
    while v >= 999.5 && u < UNITS.len() - 1 {
        v /= 1000.0;
        u += 1;
    }
    let s = if u == 0 {
        format!("{v:.0}")
    } else if v < 9.995 {
        format!("{v:.2}")
    } else if v < 99.95 {
        format!("{v:.1}")
    } else {
        format!("{v:.0}")
    };
    (s, UNITS[u])
}

/// Milliseconds with a stable width: one decimal below 10,
/// whole numbers above.
pub fn ms(v: f64) -> String {
    // Same guard as rate(): NaN, infinity and negatives
    // read as 0, never as text in a number slot.
    let v = if v.is_finite() { v.max(0.0) } else { 0.0 };
    if v < 9.95 {
        format!("{v:.1}")
    } else {
        format!("{v:.0}")
    }
}

/// UTC timestamp "YYYY-MM-DD HH:MM:SS" from Unix seconds, for
/// the log (civil-from-days, Howard Hinnant's algorithm).
pub fn utc_stamp(unix: u64) -> String {
    let days = (unix / 86_400) as i64;
    let rem = unix % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// Compact age: "5s", "3m", "2h", "4d".
pub fn age(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86400)
    }
}

/// One DNS-client QueryResults entry in the display form the
/// connection table uses. The DNS client writes IPv4 answers as
/// mapped v6 ("::ffff:1.2.3.4") and CNAME hops as "type: 5 name";
/// unnormalized, every v4 lookup missed.
pub fn dns_answer_ip(entry: &str) -> Option<String> {
    let e = entry.trim();
    if e.is_empty() || e.starts_with("type") {
        return None;
    }
    let e = e.split('%').next().unwrap_or(e);
    match e.parse::<std::net::IpAddr>().ok()? {
        std::net::IpAddr::V4(v4) => Some(v4.to_string()),
        std::net::IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => Some(v4.to_string()),
            None => Some(v6.to_string()),
        },
    }
}

/// Case-insensitive name order for sort comparators: exactly
/// `a.to_lowercase().cmp(&b.to_lowercase())`, but the common
/// all-ASCII app name compares byte by byte with no heap
/// allocation. A comparator runs O(n log n) times per sort, so
/// allocating two Strings per comparison was the Apps list's
/// biggest per-paint cost whenever idle rows tied at 0 B/s.
/// Non-ASCII names keep the allocating Unicode path, so final
/// sigma and friends order exactly as before.
pub fn cmp_lower(a: &str, b: &str) -> std::cmp::Ordering {
    if a.is_ascii() && b.is_ascii() {
        // Measured (Wave2 Lane F): a hand byte loop and the
        // mapped iterator tie on a 500-name sort; keep the
        // iterator form.
        a.bytes()
            .map(|c| c.to_ascii_lowercase())
            .cmp(b.bytes().map(|c| c.to_ascii_lowercase()))
    } else {
        a.to_lowercase().cmp(&b.to_lowercase())
    }
}

/// Case-insensitive substring test for the search boxes:
/// exactly `haystack.to_lowercase().contains(needle)` when
/// `needle` is already lowercased, but the common all-ASCII
/// haystack (a Windows path, a host name) compares byte by
/// byte with no heap allocation. Search runs per row per
/// repaint, so allocating a lowercase copy of every path was
/// the filter's main cost — and two call sites skipped the
/// lowercase entirely, so a folder or host search missed
/// every capital letter. Non-ASCII haystacks keep the
/// allocating Unicode path, so sigma and friends match
/// exactly as before.
pub fn contains_lower(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    if haystack.is_ascii() && needle.is_ascii() {
        let (h, n) = (haystack.as_bytes(), needle.as_bytes());
        if n.len() > h.len() {
            return false;
        }
        // Measured (Wave2 Lane F): candidate-scan and direct
        // loops both lose to windows()+zip here; the compiler
        // already turns this into the tight loop.
        h.windows(n.len())
            .any(|w| w.iter().zip(n).all(|(a, b)| a.to_ascii_lowercase() == *b))
    } else {
        haystack.to_lowercase().contains(needle)
    }
}

/// Does a Connections search needle (already lowercased) match
/// this remote address? Partial text matches as before, and so
/// does the address exactly as the row shows it — IPv6 rows
/// read "[2001:db8::1]:443", brackets and all (RFC 5952
/// section 6), while the old search built the unbracketed
/// form, so searching what was on screen found nothing. A
/// whole address in any legitimate form also matches: the
/// expanded "2001:0db8:0:0:1:0:0:1" names the same host as
/// the compressed display (RFC 5952 section 3.1 is exactly
/// this search failing), and a v4-mapped "::ffff:192.0.2.1"
/// matches the plain v4 the row shows. A port in the needle
/// must be this connection's port.
pub fn addr_matches(ip: &str, port: u16, needle: &str) -> bool {
    if ip.contains(needle) {
        return true;
    }
    let shown = if ip.contains(':') {
        format!("[{ip}]:{port}")
    } else {
        format!("{ip}:{port}")
    };
    if shown.contains(needle) {
        return true;
    }
    let canon = |a: std::net::IpAddr| match a {
        std::net::IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => std::net::IpAddr::V4(v4),
            None => a,
        },
        v4 => v4,
    };
    let Some(mine) = ip.parse::<std::net::IpAddr>().ok().map(canon) else {
        return false;
    };
    if let Ok(sa) = needle.parse::<std::net::SocketAddr>() {
        return canon(sa.ip()) == mine && sa.port() == port;
    }
    let bare = needle
        .strip_prefix('[')
        .and_then(|n| n.strip_suffix(']'))
        .unwrap_or(needle);
    bare.parse::<std::net::IpAddr>()
        .map(|a| canon(a) == mine)
        .unwrap_or(false)
}

/// Does a Connections search needle (already lowercased) match
/// this row's protocol column? The column reads "TCP" for an
/// established connection and "TCP · Listening" / "TCP ·
/// Time wait" otherwise, but the search only ever compared the
/// bare protocol, so typing the state on screen found nothing
/// and there was no way to list just the listeners or the
/// half-closed sockets. The state matches on its own (an
/// established row answers to "established" even though the
/// column hides the word), and the whole column matches as
/// shown or typed plainly with a space for the middle dot.
pub fn proto_matches(proto: &str, state: &str, needle: &str) -> bool {
    if contains_lower(proto, needle) || contains_lower(state, needle) {
        return true;
    }
    if state.is_empty() || !(needle.contains(' ') || needle.contains('\u{b7}')) {
        return false;
    }
    let shown = format!("{proto} \u{b7} {state}");
    let plain = format!("{proto} {state}");
    contains_lower(&shown, needle) || contains_lower(&plain, needle)
}

/// Does an Apps search needle (already lowercased) match this
/// row's state line? The line reads "Blocked from the network",
/// "Boosted", "Limited to \u{2026}", "Protected by Focus",
/// "Focus share \u{2026}", "Boost paused \u{2026}",
/// "Block saved \u{b7} not enforced yet" or "Closed", but the
/// search only ever compared name and path, so there was no
/// way to list just the apps a rule holds. The state matches
/// in the form shown and in the button's form ("block",
/// "boost", "limit"), and a schedule-driven rule also answers
/// to "schedule". Precedence mirrors the row: blocked wins
/// over the mode, a paused rule still answers to its mode,
/// and Focus words only match where the line shows them
/// (a free app), never behind a Boost/Limit line.
#[allow(clippy::too_many_arguments)]
pub fn app_state_matches(
    blocked: bool,
    mode: Mode,
    by_schedule: bool,
    running: bool,
    protected: bool,
    focus_share: bool,
    paused: bool,
    not_enforced: bool,
    needle: &str,
) -> bool {
    let mut words: Vec<&str> = Vec::new();
    if blocked {
        words.extend(["blocked", "block"]);
        if not_enforced {
            words.extend(["not enforced yet", "enforced", "saved", "retrying"]);
        }
    } else {
        match mode {
            Mode::Boost => words.extend(["boosted", "boost", "sent first"]),
            Mode::Limit => words.extend(["limited", "limit"]),
            Mode::Free => {
                if protected {
                    words.extend(["protected by focus", "protected", "focus"]);
                } else if focus_share {
                    words.extend(["focus share", "focus", "share"]);
                } else if !running {
                    words.push("closed");
                }
            }
        }
        if paused && mode != Mode::Free {
            words.extend(["paused", "rate controls are off"]);
        }
        if by_schedule && mode != Mode::Free {
            words.push("schedule");
        }
    }
    words.iter().any(|w| contains_lower(w, needle))
}

/// Label for a Limit rate preset, in KB/s. The parenthetical
/// gives the same rate in Mbps — the unit internet plans are
/// sold in (1 byte = 8 bits, decimal prefixes, so Mbps is
/// exactly KB/s * 8 / 1000) — plus MB/s once that reads
/// plainer than four digits of KB/s. It never just repeats
/// the KB/s figure back.
/// A KB/s rate in Mbps, the unit internet plans are sold in:
/// exactly KB/s * 8 / 1000, trailing zeros trimmed.
pub fn mbps_str(kb: u32) -> String {
    // Thousandths of a Mbps, exact integer math.
    let milli = kb as u64 * 8;
    if milli.is_multiple_of(1000) {
        format!("{}", milli / 1000)
    } else {
        let frac = format!("{:03}", milli % 1000);
        format!("{}.{}", milli / 1000, frac.trim_end_matches('0'))
    }
}

pub fn preset_label(kb: u32) -> String {
    let mbps = mbps_str(kb);
    let (n, u) = rate(kb as f64 * 1000.0);
    if u == "KB/s" {
        format!("{kb} KB/s   ({mbps} Mbps)")
    } else {
        let n = n.trim_end_matches('0').trim_end_matches('.');
        format!("{kb} KB/s   ({n} {u} \u{b7} {mbps} Mbps)")
    }
}

/// The five Latency tiles, label and plain-words meaning.
/// The labels alone (JITTER, ADDED BY LOAD) assume knowledge a
/// first-time user may not have, so each tile carries its
/// explanation as a tooltip; label and meaning live together
/// here so they cannot drift apart.
pub const LATENCY_TILES: [(&str, &str); 5] = [
    (
        "IDLE",
        "Your ping when the line is quiet: the best this connection normally does. The grade counts this too, so a high idle ping cannot grade A.",
    ),
    (
        "ADDED BY LOAD",
        "How much slower than idle your ping is right now, because downloads and uploads are queueing up. The grade counts this and the idle ping itself.",
    ),
    (
        "JITTER",
        "How much the ping jumps around from one test to the next. Low and steady feels smooth; high makes calls and games stutter even when the ping itself looks fine.",
    ),
    (
        "LOSS",
        "The share of recent test pings that never came back. Above a few percent, expect drops and stutter.",
    ),
    (
        "ROUTER",
        "Ping to your own router only. If this one is high, the problem is inside your home, often Wi-Fi, not your internet line.",
    ),
];

/// The four detail-panel tiles, label and plain-words meaning.
/// THIS SESSION and OPEN LINKS assume knowledge a first-time
/// user may not have (a session of what? links to where?), so
/// each tile carries its explanation as a tooltip, worded from
/// what the sampler actually counts.
pub const DETAIL_TILES: [(&str, &str); 4] = [
    (
        "DOWN NOW",
        "How fast this app is downloading right now, smoothed over about a second so the number does not flicker.",
    ),
    (
        "UP NOW",
        "How fast this app is uploading right now, smoothed over about a second so the number does not flicker.",
    ),
    (
        "THIS SESSION",
        "Everything this app has downloaded and uploaded since Airo started watching it. Closing Airo resets it; the Usage tab keeps the long-term totals.",
    ),
    (
        "OPEN LINKS",
        "Places this app is holding open on the network right now, including ones just waiting. The Connections tab lists the active conversations.",
    ),
];

/// Why Connections can be empty while apps are clearly
/// running: the sampler lists conversations, not apps that
/// are only waiting for someone to connect to them. Every
/// other empty view already explains itself; this one did
/// not, so a first-time user could read it as broken.
pub const CONNECTIONS_EMPTY_HINT: &str =
    "An app appears here while it talks to another computer. Apps only waiting are not listed.";

/// The four Connections headings, label and plain-words
/// meaning. REMOTE, PROTOCOL and AGE assume knowledge a
/// first-time user may not have, and AGE is not the true
/// start of the conversation: the sampler stamps a row when
/// it first sees it, so one already open when Airo started
/// counts from then. Each heading carries its explanation
/// as a tooltip, worded from what the sampler records.
pub const CONN_HEADINGS: [(&str, &str); 4] = [
    (
        "APP",
        "The app holding this conversation open. Click a name to see only that app's conversations.",
    ),
    (
        "REMOTE",
        "The other computer this app is talking to: its name when Airo knows it, then its address.",
    ),
    (
        "PROTOCOL",
        "How the conversation travels: TCP checks that everything arrived, UDP sends without checking. A word after TCP names its stage; no word means it is fully open.",
    ),
    (
        "AGE",
        "How long Airo has seen this conversation open. One already open when Airo started counts from when Airo first saw it, not from when it really began.",
    ),
];

/// The five Apps headings, label and plain-words meaning.
/// SESSION and ACTIVITY assume knowledge a first-time user may
/// not have (a session of what? activity over how long, and
/// can two rows' graphs be compared?), and the heading tip
/// only said "Sort". Each heading now explains its column
/// first, worded from what the sampler records: SESSION is
/// download plus upload since Airo started watching the app,
/// and the ACTIVITY graph is the last 48 half-second samples
/// scaled to that app's own busiest moment.
pub const APP_HEADINGS: [(&str, &str); 5] = [
    (
        "APP",
        "The app using the network. A short line under the name says when a rule holds it; click the name for its detail.",
    ),
    (
        "DOWN",
        "How fast this app is downloading right now, smoothed over about a second so the number does not flicker.",
    ),
    (
        "UP",
        "How fast this app is uploading right now, smoothed over about a second so the number does not flicker.",
    ),
    (
        "SESSION",
        "Everything this app has downloaded and uploaded since Airo started watching it. Closing Airo resets it; the Usage tab keeps the long-term totals.",
    ),
    (
        "ACTIVITY",
        "This app's speed over about the last 24 seconds, scaled to its own busiest moment in that window, so graph heights do not compare between apps. Sorting by it puts the busiest app first, download and upload together.",
    ),
];

/// The four Usage headings, label and plain-words meaning.
/// DOWN and UP here are 31-day totals, not the speeds the same
/// words name on the Apps tab, and the percent beside a name
/// is a share of the whole 31 days even while searching — none
/// of which a first-time user could guess, and these headings
/// alone carried no explanation. Each now carries its meaning
/// as a tooltip, worded from what the history records: bytes
/// counted only while Airo runs, kept 31 days, biggest first.
pub const USAGE_HEADINGS: [(&str, &str); 4] = [
    (
        "APP",
        "The app that moved the data, biggest first. The percent beside the name is its share of everything recorded in the last 31 days, even while searching.",
    ),
    (
        "DOWN",
        "Everything this app downloaded in the last 31 days. This is a total, not a speed, and Airo only counts while it is running.",
    ),
    (
        "UP",
        "Everything this app uploaded in the last 31 days. This is a total, not a speed, and Airo only counts while it is running.",
    ),
    (
        "TOTAL",
        "Download plus upload for this app over the last 31 days. The list is ordered by this number, biggest first.",
    ),
];

/// The status bar's left word and its Session totals assume
/// knowledge a first-time user may not have ("Rate engine
/// running" — running what, and is that good?). Each state
/// carries its meaning as a tooltip, worded from what the
/// engine actually does in that state: idle loads nothing,
/// running is holding at least one Boost or Limit rule, and
/// the session totals reset when Airo closes.
pub const STATUS_READY_TIP: &str =
    "Nothing is being slowed or boosted right now, so Airo is only watching speeds. Pick Boost or Limit on an app to change that.";
pub const STATUS_RUNNING_TIP: &str =
    "A Boost or Limit rule is active, so Airo is holding that app's traffic to the rule. Turn the rule off and this goes back to Ready.";
pub const STATUS_FOCUS_TIP: &str =
    "Focus keeps Boosted apps fast while every other app shares the rate shown; only when nothing is Boosted is the app in front protected instead.";
pub const STATUS_SCHEDULE_TIP: &str =
    "A schedule is holding this rule right now. It lifts by itself when the scheduled hours end; edit the schedule in the app's detail to change it.";
pub const STATUS_SESSION_TIP: &str =
    "Everything downloaded and uploaded since Airo opened. Closing Airo resets it; the Usage tab keeps the daily totals.";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_keeps_digit_width() {
        assert_eq!(rate(0.0), ("0.00".into(), "B/s"));
        assert_eq!(rate(1234.0), ("1.23".into(), "KB/s"));
        assert_eq!(rate(99_960.0), ("100".into(), "KB/s"));
        assert_eq!(rate(-5.0).0, "0.00");
    }

    #[test]
    fn ms_guards_bad_values_like_rate() {
        assert_eq!(ms(0.0), "0.0");
        assert_eq!(ms(9.94), "9.9");
        assert_eq!(ms(12.4), "12");
        assert_eq!(ms(-5.0), "0.0");
        assert_eq!(ms(f64::NAN), "0.0");
        assert_eq!(ms(f64::INFINITY), "0.0");
        assert_eq!(ms(f64::NEG_INFINITY), "0.0");
    }

    #[test]
    fn mbps_str_is_exact_for_any_typed_rate() {
        // The rate field accepts any value 10..=100_000, not
        // just presets; each must translate exactly.
        assert_eq!(mbps_str(10), "0.08");
        assert_eq!(mbps_str(100), "0.8");
        assert_eq!(mbps_str(125), "1");
        assert_eq!(mbps_str(133), "1.064");
        assert_eq!(mbps_str(12_500), "100");
        assert_eq!(mbps_str(100_000), "800");
    }

    #[test]
    fn preset_labels_speak_mbps_without_repeating_kb() {
        // Every shipped preset, exact: Mbps = KB/s * 8 / 1000.
        assert_eq!(preset_label(50), "50 KB/s   (0.4 Mbps)");
        assert_eq!(preset_label(100), "100 KB/s   (0.8 Mbps)");
        assert_eq!(preset_label(250), "250 KB/s   (2 Mbps)");
        assert_eq!(preset_label(500), "500 KB/s   (4 Mbps)");
        assert_eq!(preset_label(1000), "1000 KB/s   (1 MB/s \u{b7} 8 Mbps)");
        assert_eq!(preset_label(2500), "2500 KB/s   (2.5 MB/s \u{b7} 20 Mbps)");
        assert_eq!(preset_label(5000), "5000 KB/s   (5 MB/s \u{b7} 40 Mbps)");
        assert_eq!(preset_label(10000), "10000 KB/s   (10 MB/s \u{b7} 80 Mbps)");
        // 125 KB/s is exactly 1 Mbps; a non-round rate keeps
        // its exact thousandths, no float rounding.
        assert_eq!(preset_label(125), "125 KB/s   (1 Mbps)");
        assert_eq!(preset_label(133), "133 KB/s   (1.064 Mbps)");
    }

    #[test]
    fn bytes_decimal_units() {
        assert_eq!(bytes(512), ("512".into(), "B"));
        assert_eq!(bytes(1500), ("1.50".into(), "KB"));
        assert_eq!(bytes(999_600), ("1.00".into(), "MB"));
        assert_eq!(bytes(2_500_000_000), ("2.50".into(), "GB"));
    }

    #[test]
    fn rate_never_shows_four_digits() {
        assert_eq!(rate(999_700.0), ("1.00".into(), "MB/s"));
        assert_eq!(rate(f64::NAN).0, "0.00");
    }

    #[test]
    fn utc_stamps() {
        assert_eq!(utc_stamp(0), "1970-01-01 00:00:00");
        assert_eq!(utc_stamp(951_782_400), "2000-02-29 00:00:00");
        assert_eq!(utc_stamp(1_796_683_045), "2026-12-07 22:37:25");
    }

    #[test]
    fn dns_answers_normalize() {
        assert_eq!(
            dns_answer_ip("::ffff:142.250.72.4").as_deref(),
            Some("142.250.72.4")
        );
        assert_eq!(dns_answer_ip(" 1.1.1.1 ").as_deref(), Some("1.1.1.1"));
        assert_eq!(
            dns_answer_ip("2607:f8b0:4005:080b:0000:0000:0000:200e").as_deref(),
            Some("2607:f8b0:4005:80b::200e")
        );
        assert_eq!(dns_answer_ip("type:  5 www.example.com"), None);
        assert_eq!(dns_answer_ip(""), None);
    }

    #[test]
    fn ages() {
        assert_eq!(age(5), "5s");
        assert_eq!(age(125), "2m");
        assert_eq!(age(7200), "2h");
        assert_eq!(age(200_000), "2d");
    }
    #[test]
    fn cmp_lower_matches_the_allocating_order() {
        // The old comparator is the oracle, including the cases
        // a per-char lowercase would get wrong (final sigma,
        // dotted capital I expanding to two chars).
        for (a, b) in [
            ("Zebra.exe", "apple.exe"),
            ("app2.exe", "App10.exe"),
            ("A", "a"),
            ("", "a"),
            ("same.exe", "SAME.EXE"),
            ("\u{39f}\u{3a3}", "\u{39f}\u{3a1}"),
            ("\u{130}", "i"),
            ("\u{c4}pfel", "apple"),
        ] {
            assert_eq!(
                cmp_lower(a, b),
                a.to_lowercase().cmp(&b.to_lowercase()),
                "{a} vs {b}"
            );
        }
    }
    #[test]
    fn contains_lower_matches_the_oracle_on_overlaps_and_edges() {
        // The candidate-scan rewrite must agree with the
        // allocating oracle wherever the needle is already
        // lowercased: overlapping repeats, a match ending at
        // the last byte, single-byte and whole-string needles.
        for (hay, needle) in [
            ("aaaa", "aaa"),
            ("AaAa", "aaa"),
            ("abcABC", "abc"),
            ("xyz", "z"),
            ("xyz", "xyz"),
            ("XYZ", "xyz"),
            ("aabaa", "aba"),
            ("steam.exe", "exe"),
            ("steam.exe", ".exe."),
            ("C:\\A\\B.EXE", "b.exe"),
            ("", "a"),
            ("a", ""),
            ("", ""),
            ("\\u{c4}pfel.exe", "pfel"),
        ] {
            assert_eq!(
                contains_lower(hay, needle),
                hay.to_lowercase().contains(needle),
                "{hay:?} contains {needle:?}"
            );
        }
        // cmp_lower prefix/length edges against the oracle.
        for (a, b) in [("app", "app.exe"), ("APP", "app"), ("", ""), ("b", "A")] {
            assert_eq!(
                cmp_lower(a, b),
                a.to_lowercase().cmp(&b.to_lowercase()),
                "{a} vs {b}"
            );
        }
    }
    #[test]
    fn search_matches_capitals_in_paths_and_hosts() {
        // The old allocating form is the oracle. The path and
        // host cases are the ones the search boxes used to
        // miss: the needle was lowercased, the haystack was
        // not, so "program files" never matched the folder.
        for (hay, needle) in [
            ("C:\\Program Files\\Steam\\steam.exe", "program files"),
            ("C:\\Users\\x\\AppData\\Local\\x.exe", "appdata"),
            ("Edge.STEAMCONTENT.com", "steamcontent"),
            ("steam.exe", "steam"),
            ("steam.exe", "origin"),
            ("", "steam"),
            ("steam.exe", ""),
            ("a", "abc"),
            ("\u{39f}\u{3a3}\u{39f}\u{3a3}.exe", "\u{3bf}\u{3c3}"),
            ("\u{c4}pfel.exe", "\u{e4}pfel"),
        ] {
            assert_eq!(
                contains_lower(hay, needle),
                hay.to_lowercase().contains(needle),
                "{hay} ~ {needle}"
            );
        }
        assert!(contains_lower("C:\\Program Files\\x.exe", "program files"));
        assert!(!contains_lower("C:\\Program Files\\x.exe", "programfiles"));
    }

    #[test]
    fn every_detail_tile_explains_itself_in_plain_words() {
        let labels: Vec<&str> = DETAIL_TILES.iter().map(|t| t.0).collect();
        assert_eq!(labels, ["DOWN NOW", "UP NOW", "THIS SESSION", "OPEN LINKS"]);
        for (label, tip) in DETAIL_TILES {
            assert!(tip.len() > 40, "{label} tip too short to explain");
            assert!(tip.ends_with('.'), "{label} tip is not a sentence");
            // The meaning must not lean on the jargon it explains.
            let lower = tip.to_lowercase();
            for word in ["socket", "session", "throughput", "bandwidth"] {
                assert!(!lower.contains(word), "{label} tip uses {word}");
            }
        }
        // The two facts a first-time user cannot guess are stated:
        // the session total resets, and links include waiting.
        assert!(DETAIL_TILES[2].1.contains("Closing Airo resets it"));
        assert!(DETAIL_TILES[3].1.contains("just waiting"));
        for (i, a) in DETAIL_TILES.iter().enumerate() {
            for b in &DETAIL_TILES[i + 1..] {
                assert_ne!(a.1, b.1);
            }
        }
    }

    #[test]
    fn the_empty_connections_view_explains_itself() {
        let hint = CONNECTIONS_EMPTY_HINT;
        assert!(hint.len() > 40 && hint.ends_with('.'));
        // Both facts a first-time user cannot guess: what
        // appears, and that waiting-only apps never do.
        assert!(hint.contains("talks to another computer"));
        assert!(hint.contains("only waiting are not listed"));
        let lower = hint.to_lowercase();
        for word in ["socket", "listener", "tcp", "udp", "port"] {
            assert!(!lower.contains(word), "hint uses {word}");
        }
    }

    #[test]
    fn every_connections_heading_explains_itself_in_plain_words() {
        let labels: Vec<&str> = CONN_HEADINGS.iter().map(|t| t.0).collect();
        assert_eq!(labels, ["APP", "REMOTE", "PROTOCOL", "AGE"]);
        for (label, tip) in CONN_HEADINGS {
            assert!(tip.len() > 40, "{label} tip too short to explain");
            assert!(tip.ends_with('.'), "{label} tip is not a sentence");
            let lower = tip.to_lowercase();
            for word in ["socket", "endpoint", "handshake", "datagram"] {
                assert!(!lower.contains(word), "{label} tip uses {word}");
            }
        }
        // The facts a first-time user cannot guess: TCP checks
        // delivery and UDP does not, a bare TCP is fully open,
        // and AGE counts from when Airo first saw the row.
        assert!(CONN_HEADINGS[2]
            .1
            .contains("checks that everything arrived"));
        assert!(CONN_HEADINGS[2]
            .1
            .contains("no word means it is fully open"));
        assert!(CONN_HEADINGS[3]
            .1
            .contains("first saw it, not from when it really began"));
        for (i, a) in CONN_HEADINGS.iter().enumerate() {
            for b in &CONN_HEADINGS[i + 1..] {
                assert_ne!(a.1, b.1);
            }
        }
    }

    #[test]
    fn every_apps_heading_explains_itself_in_plain_words() {
        let labels: Vec<&str> = APP_HEADINGS.iter().map(|t| t.0).collect();
        assert_eq!(labels, ["APP", "DOWN", "UP", "SESSION", "ACTIVITY"]);
        for (label, tip) in APP_HEADINGS {
            assert!(tip.len() > 40, "{label} tip too short to explain");
            assert!(tip.ends_with('.'), "{label} tip is not a sentence");
            let lower = tip.to_lowercase();
            for word in ["sparkline", "throughput", "bytes/sec", "bps"] {
                assert!(!lower.contains(word), "{label} tip uses {word}");
            }
        }
        // The facts a first-time user cannot guess: SESSION
        // resets with Airo, and ACTIVITY is a short window
        // scaled per app, so heights never compare across rows.
        assert!(APP_HEADINGS[3].1.contains("Closing Airo resets it"));
        assert!(APP_HEADINGS[3].1.contains("Usage tab"));
        assert!(APP_HEADINGS[4].1.contains("last 24 seconds"));
        assert!(APP_HEADINGS[4]
            .1
            .contains("heights do not compare between apps"));
        assert!(APP_HEADINGS[4].1.contains("download and upload together"));
        for (i, a) in APP_HEADINGS.iter().enumerate() {
            for b in &APP_HEADINGS[i + 1..] {
                assert_ne!(a.1, b.1);
            }
        }
    }

    #[test]
    fn every_usage_heading_explains_itself_in_plain_words() {
        let labels: Vec<&str> = USAGE_HEADINGS.iter().map(|t| t.0).collect();
        assert_eq!(labels, ["APP", "DOWN", "UP", "TOTAL"]);
        for (label, tip) in USAGE_HEADINGS {
            assert!(tip.len() > 40, "{label} tip too short to explain");
            assert!(tip.ends_with('.'), "{label} tip is not a sentence");
            assert!(tip.contains("31 days"), "{label} tip hides the window");
            let lower = tip.to_lowercase();
            for word in ["throughput", "bandwidth", "bytes/sec", "bps"] {
                assert!(!lower.contains(word), "{label} tip uses {word}");
            }
        }
        // The facts a first-time user cannot guess: DOWN/UP are
        // totals not speeds, counting needs Airo running, the
        // percent is of the whole window while searching, and
        // TOTAL is what orders the list.
        assert!(USAGE_HEADINGS[0].1.contains("even while searching"));
        assert!(USAGE_HEADINGS[1].1.contains("total, not a speed"));
        assert!(USAGE_HEADINGS[2]
            .1
            .contains("only counts while it is running"));
        assert!(USAGE_HEADINGS[3].1.contains("Download plus upload"));
        assert!(USAGE_HEADINGS[3].1.contains("ordered by this number"));
        for (i, a) in USAGE_HEADINGS.iter().enumerate() {
            for b in &USAGE_HEADINGS[i + 1..] {
                assert_ne!(a.1, b.1);
            }
        }
    }

    #[test]
    fn the_status_bar_explains_itself_in_plain_words() {
        let tips = [
            STATUS_READY_TIP,
            STATUS_RUNNING_TIP,
            STATUS_FOCUS_TIP,
            STATUS_SCHEDULE_TIP,
            STATUS_SESSION_TIP,
        ];
        for tip in tips {
            assert!(tip.len() > 40 && tip.ends_with('.'), "{tip}");
            let lower = tip.to_lowercase();
            for word in ["engine", "driver", "packet", "dscp", "windivert"] {
                assert!(!lower.contains(word), "tip uses {word}: {tip}");
            }
        }
        // The facts a first-time user cannot guess.
        assert!(STATUS_READY_TIP.contains("only watching speeds"));
        assert!(STATUS_RUNNING_TIP.contains("goes back to Ready"));
        assert!(STATUS_SCHEDULE_TIP.contains("lifts by itself"));
        // Focus protects Boosted apps first; the app in
        // front only when nothing is Boosted (sample.rs).
        assert!(STATUS_FOCUS_TIP.contains("only when nothing is Boosted"));
        assert!(STATUS_SESSION_TIP.contains("Closing Airo resets it"));
        for (i, a) in tips.iter().enumerate() {
            for b in &tips[i + 1..] {
                assert_ne!(a, b);
            }
        }
    }

    #[test]
    fn every_latency_tile_explains_itself_in_plain_words() {
        let labels: Vec<&str> = LATENCY_TILES.iter().map(|t| t.0).collect();
        assert_eq!(
            labels,
            ["IDLE", "ADDED BY LOAD", "JITTER", "LOSS", "ROUTER"]
        );
        for (label, tip) in LATENCY_TILES {
            assert!(tip.len() > 40, "{label} tip too short to explain");
            assert!(tip.ends_with('.'), "{label} tip is not a sentence");
            // The meaning must not lean on the jargon it explains.
            let lower = tip.to_lowercase();
            for word in ["jitter", "latency", "packet", "bufferbloat", "gateway"] {
                assert!(!lower.contains(word), "{label} tip uses {word}");
            }
        }
        // No two tiles share an explanation.
        for (i, a) in LATENCY_TILES.iter().enumerate() {
            for b in &LATENCY_TILES[i + 1..] {
                assert_ne!(a.1, b.1);
            }
        }
    }

    #[test]
    fn an_address_search_matches_the_address_as_shown() {
        // IPv6 row shows "[2001:db8::1]:443".
        for q in [
            "2001:db8",
            "[2001:db8::1]:443",
            "[2001:db8::1]",
            "2001:db8::1",
            "2001:0db8:0:0:0:0:0:1",
            "[2001:0db8:0000:0000:0000:0000:0000:0001]:443",
        ] {
            assert!(addr_matches("2001:db8::1", 443, q), "{q}");
        }
        // A different host, or this host on another port, is no
        // match once the needle names a whole address.
        for q in ["2001:db8::2", "[2001:db8::1]:80", "2001:0db8:0:0:0:0:0:2"] {
            assert!(!addr_matches("2001:db8::1", 443, q), "{q}");
        }
        // IPv4 as before, plus its v4-mapped IPv6 spelling.
        for q in ["192.0.2", "192.0.2.1:443", "192.0.2.1", "::ffff:192.0.2.1"] {
            assert!(addr_matches("192.0.2.1", 443, q), "{q}");
        }
        assert!(!addr_matches("192.0.2.1", 443, "192.0.2.1:80"));
        assert!(!addr_matches("192.0.2.1", 443, "::ffff:192.0.2.2"));
    }

    #[test]
    fn a_state_search_matches_the_protocol_column_as_shown() {
        // The column as painted, the state alone, and the plain
        // typing of the middle dot all find the row.
        for q in [
            "tcp",
            "listening",
            "listen",
            "tcp \u{b7} listening",
            "tcp listening",
        ] {
            assert!(proto_matches("TCP", "Listening", q), "{q}");
        }
        for q in ["time wait", "tcp time wait", "wait"] {
            assert!(proto_matches("TCP", "Time wait", q), "{q}");
        }
        assert!(proto_matches("TCP", "SYN sent", "syn"));
        // Established is hidden in the column but still answers.
        assert!(proto_matches("TCP", "Established", "established"));
        assert!(proto_matches("TCP", "Established", "tcp"));
        // UDP has no state to find, and another state is no match.
        assert!(proto_matches("UDP", "", "udp"));
        assert!(!proto_matches("UDP", "", "listening"));
        assert!(!proto_matches("TCP", "Listening", "time wait"));
        assert!(!proto_matches("TCP", "Listening", "udp listening"));
    }

    #[test]
    fn an_apps_search_finds_the_state_on_the_row() {
        // (blocked, mode, by_schedule, running, protected,
        // focus_share, paused, not_enforced, needle)
        let m = |blocked, mode, sched, running, prot, share, paused, unenforced, q| {
            app_state_matches(
                blocked, mode, sched, running, prot, share, paused, unenforced, q,
            )
        };
        let plain = |blocked, mode, sched, running, q| {
            m(blocked, mode, sched, running, false, false, false, false, q)
        };
        // Shown form and button form both find each rule state.
        for q in ["blocked", "block"] {
            assert!(plain(true, Mode::Free, false, true, q), "{q}");
        }
        for q in ["boosted", "boost"] {
            assert!(plain(false, Mode::Boost, false, true, q), "{q}");
        }
        for q in ["limited", "limit"] {
            assert!(plain(false, Mode::Limit, false, true, q), "{q}");
        }
        assert!(plain(false, Mode::Free, false, false, "closed"));
        // A schedule-driven rule answers to "schedule"; a manual
        // one does not, and neither does a blocked app whose
        // line hides the mode entirely.
        assert!(plain(false, Mode::Limit, true, true, "schedule"));
        assert!(!plain(false, Mode::Limit, false, true, "schedule"));
        assert!(!plain(true, Mode::Limit, true, true, "schedule"));
        assert!(!plain(true, Mode::Boost, false, true, "boost"));
        // Focus states: protected and share answer to the
        // words on the row; a Boosted app's line hides Focus,
        // so it does not answer to it.
        for q in ["protected", "focus", "protected by focus"] {
            assert!(
                m(false, Mode::Free, false, true, true, false, false, false, q),
                "{q}"
            );
        }
        for q in ["focus", "focus share", "share"] {
            assert!(
                m(false, Mode::Free, false, true, false, true, false, false, q),
                "{q}"
            );
        }
        assert!(!m(
            false,
            Mode::Boost,
            false,
            true,
            true,
            true,
            false,
            false,
            "focus"
        ));
        assert!(!plain(false, Mode::Free, false, true, "focus"));
        // Paused: the word on the row, and the mode it pauses.
        for q in ["paused", "boost", "rate controls are off"] {
            assert!(
                m(
                    false,
                    Mode::Boost,
                    false,
                    true,
                    false,
                    false,
                    true,
                    false,
                    q
                ),
                "{q}"
            );
        }
        assert!(!plain(false, Mode::Boost, false, true, "paused"));
        // Not enforced: only a blocked app whose filter is
        // not live answers; a live block does not.
        for q in ["not enforced", "enforced", "saved", "retrying", "blocked"] {
            assert!(
                m(true, Mode::Free, false, true, false, false, false, true, q),
                "{q}"
            );
        }
        assert!(!plain(true, Mode::Free, false, true, "enforced"));
        // A free running app has no state to find, and another
        // state's word is no match.
        assert!(!plain(false, Mode::Free, false, true, "closed"));
        assert!(!plain(false, Mode::Boost, false, true, "limited"));
        assert!(!plain(false, Mode::Free, false, false, "blocked"));
    }
}
