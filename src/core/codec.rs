//! Hex encoding for values that must survive inside a
//! single line of a text file: any byte, no separators.

pub fn hex(s: &str) -> String {
    s.as_bytes().iter().map(|b| format!("{b:02x}")).collect()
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
    b.iter().map(|x| format!("{x:02x}")).collect()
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
