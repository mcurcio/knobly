//! Lone surrogates across the protocol (spec/conformance.md 3, "the lone-surrogate trap"): serde_json refuses a lone
//! `\ud800` escape, so a request string holding one is decoded here into its WTF-8 bytes, and a token whose bytes are
//! not UTF-8 is written back with `\u` escapes.

/// The bytes of a JSON string literal (with its quotes), a lone surrogate escape as its three WTF-8 bytes.
pub fn decode_string(raw: &str) -> Result<Vec<u8>, String> {
    let inner = raw
        .strip_prefix('"')
        .and_then(|r| r.strip_suffix('"'))
        .ok_or("not a string")?;
    let bytes = inner.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let hex = |at: usize| -> Result<u32, String> {
        inner
            .get(at..at + 4)
            .and_then(|h| u32::from_str_radix(h, 16).ok())
            .ok_or_else(|| "bad \\u escape".to_string())
    };
    while i < bytes.len() {
        if bytes[i] != b'\\' {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        let esc = *bytes.get(i + 1).ok_or("dangling escape")?;
        i += 2;
        let simple = match esc {
            b'"' => Some(b'"'),
            b'\\' => Some(b'\\'),
            b'/' => Some(b'/'),
            b'b' => Some(8),
            b'f' => Some(12),
            b'n' => Some(b'\n'),
            b'r' => Some(b'\r'),
            b't' => Some(b'\t'),
            b'u' => None,
            _ => return Err("bad escape".into()),
        };
        if let Some(b) = simple {
            out.push(b);
            continue;
        }
        let mut cp = hex(i)?;
        i += 4;
        if (0xD800..0xDC00).contains(&cp) && inner.get(i..i + 2) == Some("\\u") {
            let low = hex(i + 2)?;
            if (0xDC00..0xE000).contains(&low) {
                cp = 0x1_0000 + ((cp - 0xD800) << 10) + (low - 0xDC00);
                i += 6;
            }
        }
        push_wtf8(&mut out, cp);
    }
    Ok(out)
}

fn push_wtf8(out: &mut Vec<u8>, cp: u32) {
    match cp {
        0..=0x7F => out.push(cp as u8),
        0x80..=0x7FF => out.extend([0xC0 | (cp >> 6) as u8, 0x80 | (cp & 0x3F) as u8]),
        0x800..=0xFFFF => out.extend([
            0xE0 | (cp >> 12) as u8,
            0x80 | ((cp >> 6) & 0x3F) as u8,
            0x80 | (cp & 0x3F) as u8,
        ]),
        _ => out.extend([
            0xF0 | (cp >> 18) as u8,
            0x80 | ((cp >> 12) & 0x3F) as u8,
            0x80 | ((cp >> 6) & 0x3F) as u8,
            0x80 | (cp & 0x3F) as u8,
        ]),
    }
}

/// Bytes as a JSON string literal: UTF-8 as serde_json writes it, a surrogate's WTF-8 form as its `\u` escape, and
/// any other byte that is not UTF-8 as U+FFFD.
pub fn encode_string(bytes: &[u8]) -> String {
    let mut out = String::from("\"");
    let mut rest = bytes;
    while !rest.is_empty() {
        match std::str::from_utf8(rest) {
            Ok(text) => {
                push_text(&mut out, text);
                break;
            }
            Err(e) => {
                let (good, bad) = rest.split_at(e.valid_up_to());
                push_text(&mut out, std::str::from_utf8(good).unwrap());
                if bad.len() >= 3
                    && bad[0] == 0xED
                    && (0xA0..=0xBF).contains(&bad[1])
                    && bad[2] & 0xC0 == 0x80
                {
                    let cp = 0xD000 | (u32::from(bad[1] & 0x3F) << 6) | u32::from(bad[2] & 0x3F);
                    out.push_str(&format!("\\u{cp:04x}"));
                    rest = &bad[3..];
                } else {
                    out.push_str("\\ufffd");
                    rest = &bad[e.error_len().unwrap_or(bad.len())..];
                }
            }
        }
    }
    out.push('"');
    out
}

fn push_text(out: &mut String, text: &str) {
    let quoted = serde_json::to_string(text).unwrap();
    out.push_str(&quoted[1..quoted.len() - 1]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lone_surrogate_round_trips() {
        let bytes = decode_string(r#""x \ud800 \ud83d\ude00 \"""#).unwrap();
        assert_eq!(bytes, b"x \xED\xA0\x80 \xF0\x9F\x98\x80 \"");
        assert_eq!(encode_string(&bytes), "\"x \\ud800 \u{1F600} \\\"\"");
    }
}
