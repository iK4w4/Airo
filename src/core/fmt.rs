//! Number formatting. Values and units are split so the UI can
//! put each in its own fixed-width slot: changing digits never
//! move anything around them.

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
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}", rem / 3600, rem % 3600 / 60, rem % 60)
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
        assert_eq!(dns_answer_ip("::ffff:142.250.72.4").as_deref(), Some("142.250.72.4"));
        assert_eq!(dns_answer_ip(" 1.1.1.1 ").as_deref(), Some("1.1.1.1"));
        assert_eq!(dns_answer_ip("2607:f8b0:4005:080b:0000:0000:0000:200e").as_deref(), Some("2607:f8b0:4005:80b::200e"));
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
}
