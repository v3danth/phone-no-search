//! JSON string encoding for the response writer.
//!
//! Every name in the snapshot is escaped once when it is loaded, so the
//! request path only escapes text the caller sent (echoed for invalid input).

/// Appends `s` as a quoted JSON string literal.
///
/// Runs of bytes that need no escape are copied in one piece; only `"`, `\`
/// and control characters are rewritten. Non-ASCII UTF-8 passes through.
pub fn push_str(out: &mut Vec<u8>, s: &str) {
    out.reserve(s.len() + 2);
    out.push(b'"');
    let bytes = s.as_bytes();
    let mut start = 0;
    for (i, &b) in bytes.iter().enumerate() {
        let escape: &[u8] = match b {
            b'"' => b"\\\"",
            b'\\' => b"\\\\",
            b'\n' => b"\\n",
            b'\r' => b"\\r",
            b'\t' => b"\\t",
            0x00..=0x1f => {
                out.extend_from_slice(&bytes[start..i]);
                out.extend_from_slice(b"\\u00");
                out.push(HEX[(b >> 4) as usize]);
                out.push(HEX[(b & 0xf) as usize]);
                start = i + 1;
                continue;
            }
            _ => continue,
        };
        out.extend_from_slice(&bytes[start..i]);
        out.extend_from_slice(escape);
        start = i + 1;
    }
    out.extend_from_slice(&bytes[start..]);
    out.push(b'"');
}

/// `s` as an owned JSON string literal, for values encoded once at load.
pub fn quoted(s: &str) -> Box<[u8]> {
    let mut out = Vec::with_capacity(s.len() + 2);
    push_str(&mut out, s);
    out.into_boxed_slice()
}

const HEX: &[u8; 16] = b"0123456789abcdef";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_quotes_backslashes_and_controls() {
        let mut out = Vec::new();
        push_str(&mut out, "a\"b\\c\nd\u{1}é");
        assert_eq!(out, "\"a\\\"b\\\\c\\nd\\u0001é\"".as_bytes());
    }

    #[test]
    fn round_trips_through_serde() {
        for s in [
            "",
            "plain",
            "Uttar Pradesh (East)",
            "tab\there",
            "\u{0}\u{1f}\"\\",
        ] {
            let decoded: String = serde_json::from_slice(&quoted(s)).unwrap();
            assert_eq!(decoded, s);
        }
    }
}
