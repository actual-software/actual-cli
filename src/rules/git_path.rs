//! Reading a file name as git wrote it in a diff header.

/// A `+++` path as git wrote it: as is, or C-quoted when it holds unusual
/// bytes, and followed by a tab when it holds a space. `/dev/null`, a
/// deleted file's new side, is `None`.
pub(crate) fn unquote(path: &str) -> Option<String> {
    let path = path.strip_suffix('\t').unwrap_or(path);
    if path == "/dev/null" {
        return None;
    }
    let Some(quoted) = path.strip_prefix('"').and_then(|p| p.strip_suffix('"')) else {
        return Some(path.to_string());
    };
    let mut bytes = Vec::new();
    let mut chars = quoted.bytes().peekable();
    while let Some(byte) = chars.next() {
        if byte != b'\\' {
            bytes.push(byte);
            continue;
        }
        match chars.next()? {
            b'n' => bytes.push(b'\n'),
            b't' => bytes.push(b'\t'),
            b'r' => bytes.push(b'\r'),
            b'a' => bytes.push(7),
            b'b' => bytes.push(8),
            b'f' => bytes.push(12),
            b'v' => bytes.push(11),
            digit @ b'0'..=b'7' => {
                let mut value = u32::from(digit - b'0');
                for _ in 0..2 {
                    let next = chars.next_if(|b| (b'0'..=b'7').contains(b))?;
                    value = value * 8 + u32::from(next - b'0');
                }
                bytes.push(u8::try_from(value).ok()?);
            }
            other => bytes.push(other),
        }
    }
    String::from_utf8(bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_unquote_reads_c_quoted_paths() {
        assert_eq!(unquote("b/plain.rs").as_deref(), Some("b/plain.rs"));
        assert_eq!(unquote("b/a b.txt\t").as_deref(), Some("b/a b.txt"));
        assert_eq!(
            unquote("\"b/a b\\303\\251.txt\"\t").as_deref(),
            Some("b/a bé.txt")
        );
        assert_eq!(unquote("/dev/null"), None);
        assert_eq!(
            unquote(r#""b/\a\b\f\v\r\n\t\"\\\303\251""#).as_deref(),
            Some("b/\u{7}\u{8}\u{c}\u{b}\r\n\t\"\\é")
        );
        assert_eq!(unquote(r#""b/trailing\""#), None);
        assert_eq!(unquote(r#""b/\39""#), None);
        assert_eq!(unquote(r#""b/\777""#), None);
        assert_eq!(unquote(r#""b/\377""#), None, "not UTF-8");
    }
}
