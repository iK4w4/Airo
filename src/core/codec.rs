//! Hex encoding for values that must survive inside a
//! single line of a text file: any byte, no separators.

const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

/// Append `s` hex-encoded to `out`. Serialize paths call this
/// per rule per save; the old `format!("{b:02x}")` per byte
/// cost ~50 ns a byte and made a 100-rule settings serialize
/// 380 us of pure formatting (bench, Wave2 Lane F).
pub fn push_hex(out: &mut String, s: &str) {
    out.reserve(s.len() * 2);
    for &b in s.as_bytes() {
        // ASCII by construction, so push of a char is exact.
        out.push(HEX_DIGITS[(b >> 4) as usize] as char);
        out.push(HEX_DIGITS[(b & 0xf) as usize] as char);
    }
}

pub fn hex(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    push_hex(&mut out, s);
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Decode hex bytes without ever slicing the string: a token
/// whose byte length is even can still split a multi-byte
/// character, and slicing there panics — a hand-edited config
/// must fail to parse, never crash the app.
pub fn dehex_bytes(s: &str) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    if b.is_empty() || !b.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(b.len() / 2);
    for pair in b.as_chunks::<2>().0 {
        out.push((hex_val(pair[0])? << 4) | hex_val(pair[1])?);
    }
    Some(out)
}

pub fn dehex(s: &str) -> Option<String> {
    // Empty decodes to nothing, not an empty string: an empty
    // path token in the config is junk, not a rule for "".
    String::from_utf8(dehex_bytes(s)?).ok()
}

pub fn hex_bytes(b: &[u8]) -> String {
    let mut out = String::with_capacity(b.len() * 2);
    for &x in b {
        out.push(HEX_DIGITS[(x >> 4) as usize] as char);
        out.push(HEX_DIGITS[(x & 0xf) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        assert_eq!(dehex(&hex("c:\\a b.exe")).as_deref(), Some("c:\\a b.exe"));
        assert_eq!(
            dehex_bytes(&hex_bytes(&[0xde, 0xad])),
            Some(vec![0xde, 0xad])
        );
    }

    #[test]
    fn hex_matches_the_format_oracle_for_every_byte() {
        // The table encoder replaced format!("{b:02x}") per
        // byte; every byte value must spell the same.
        let all: Vec<u8> = (0..=255u8).collect();
        let oracle: String = all.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex_bytes(&all), oracle);
        assert_eq!(dehex_bytes(&oracle), Some(all));
        let mut pushed = String::from("x");
        push_hex(&mut pushed, "Az\u{20ac}");
        assert_eq!(pushed, format!("x{}", hex("Az\u{20ac}")));
        assert_eq!(hex(""), "");
    }

    #[test]
    fn junk_is_none_never_panic() {
        assert_eq!(dehex(""), None);
        assert_eq!(dehex("abc"), None);
        assert_eq!(dehex("zz"), None);
        // Even byte length, but byte 2 splits a 3-byte char:
        // this used to panic on the slice.
        assert_eq!(dehex("€a"), None);
        assert_eq!(dehex_bytes("€a"), None);
    }
}
