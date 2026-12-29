pub const START_MARKER: &str = "<!-- managed:actual-start -->";
pub const END_MARKER: &str = "<!-- managed:actual-end -->";

#[cfg(test)]
/// Wraps content with managed section markers, including an ISO 8601 timestamp, version comment,
/// and optional ADR IDs metadata.
pub fn wrap_in_markers(content: &str, version: u32, adr_ids: &[String]) -> String {
    let timestamp = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let adr_line = if adr_ids.is_empty() {
        String::new()
    } else {
        format!("\n<!-- adr-ids: {} -->", adr_ids.join(","))
    };
    format!(
        "{START_MARKER}\n<!-- last-synced: {timestamp} -->\n<!-- version: {version} -->{adr_line}\n\n{content}\n\n{END_MARKER}"
    )
}

/// Returns the byte positions `(start_idx, end_idx)` of the START and END markers in `content`,
/// or `None` if either marker is absent or they appear in the wrong order (end before start).
///
/// `start_idx` is the byte offset of the first character of `START_MARKER`.
/// `end_idx` is the byte offset of the first character of `END_MARKER`.
pub fn find_managed_section_bounds(content: &str) -> Option<(usize, usize)> {
    let start_idx = content.find(START_MARKER)?;
    let end_idx = content.find(END_MARKER)?;
    if start_idx < end_idx {
        Some((start_idx, end_idx))
    } else {
        None
    }
}

/// Returns true when both START and END markers are present in the correct order.
pub fn has_managed_section(content: &str) -> bool {
    find_managed_section_bounds(content).is_some()
}

/// Extracts the version number from a `<!-- version: N -->` comment in the content.
/// Returns `Some(N)` if found, `None` otherwise.
pub fn extract_version(content: &str) -> Option<u32> {
    let managed = extract_managed_content(content).unwrap_or(content);
    let prefix = "<!-- version: ";
    let start = managed.find(prefix)? + prefix.len();
    let rest = &managed[start..];
    let end = rest.find(" -->")?;
    rest[..end].parse().ok()
}

/// Extracts the timestamp string from a `<!-- last-synced: TIMESTAMP -->` comment.
/// Returns a zero-copy `&str` of the timestamp, or `None` if not found.
pub fn extract_last_synced(content: &str) -> Option<&str> {
    let managed = extract_managed_content(content).unwrap_or(content);
    let prefix = "<!-- last-synced: ";
    let start = managed.find(prefix)? + prefix.len();
    let rest = &managed[start..];
    let end = rest.find(" -->")?;
    Some(&rest[..end])
}

pub fn extract_managed_content(content: &str) -> Option<&str> {
    let start_idx = content.find(START_MARKER)?;
    let end_idx = content.find(END_MARKER)?;
    if start_idx >= end_idx {
        return None;
    }
    let inner_start = start_idx + START_MARKER.len();
    let inner = &content[inner_start..end_idx];
    // Skip the first newline after the start marker line
    let inner = inner.strip_prefix('\n').unwrap_or(inner);
    // Strip the trailing newline before the end marker
    let inner = inner.strip_suffix('\n').unwrap_or(inner);
    Some(inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_wrap_in_markers_contains_start_marker() {
        let output = wrap_in_markers("hello", 1, &[]);
        assert!(
            output.contains(START_MARKER),
            "expected START_MARKER in: {}",
            output
        );
    }

    #[test]
    fn test_wrap_in_markers_contains_end_marker() {
        let output = wrap_in_markers("hello", 1, &[]);
        assert!(
            output.contains(END_MARKER),
            "expected END_MARKER in: {}",
            output
        );
    }

    #[test]
    fn test_wrap_in_markers_contains_version_comment() {
        let output = wrap_in_markers("hello", 1, &[]);
        assert!(
            output.contains("<!-- version: 1 -->"),
            "expected version comment in: {}",
            output
        );
    }

    #[test]
    fn test_wrap_in_markers_contains_timestamp() {
        let output = wrap_in_markers("hello", 1, &[]);
        assert!(
            output.contains("<!-- last-synced: "),
            "expected last-synced comment in: {}",
            output
        );
        // Extract and validate the timestamp
        let prefix = "<!-- last-synced: ";
        let start = output.find(prefix).unwrap() + prefix.len();
        let end = output[start..].find(" -->").unwrap() + start;
        let timestamp = &output[start..end];
        // Validates that timestamp is valid ISO 8601 - panics if not
        let _ = chrono::DateTime::parse_from_rfc3339(timestamp).unwrap();
    }

    #[test]
    fn test_wrap_in_markers_contains_content() {
        let output = wrap_in_markers("my special content", 1, &[]);
        let start_pos = output.find(START_MARKER).unwrap();
        let end_pos = output.find(END_MARKER).unwrap();
        let between = &output[start_pos..end_pos];
        assert!(
            between.contains("my special content"),
            "expected content between markers in: {}",
            output
        );
    }

    #[test]
    fn test_wrap_in_markers_start_before_end() {
        let output = wrap_in_markers("hello", 1, &[]);
        let start_pos = output.find(START_MARKER).unwrap();
        let end_pos = output.find(END_MARKER).unwrap();
        assert!(
            start_pos < end_pos,
            "expected START before END, start={} end={}",
            start_pos,
            end_pos
        );
    }

    #[test]
    fn test_has_managed_section_true() {
        let content = wrap_in_markers("hello", 1, &[]);
        assert!(
            has_managed_section(&content),
            "expected true for wrapped content"
        );
    }

    #[test]
    fn test_has_managed_section_false_no_markers() {
        assert!(
            !has_managed_section("just some plain text"),
            "expected false for plain text"
        );
    }

    #[test]
    fn test_has_managed_section_false_only_start() {
        let content = format!("{}\nsome content", START_MARKER);
        assert!(
            !has_managed_section(&content),
            "expected false with only start marker"
        );
    }

    #[test]
    fn test_has_managed_section_false_only_end() {
        let content = format!("some content\n{}", END_MARKER);
        assert!(
            !has_managed_section(&content),
            "expected false with only end marker"
        );
    }

    #[test]
    fn test_extract_managed_content_returns_content() {
        let wrapped = wrap_in_markers("inner content", 1, &[]);
        let extracted = extract_managed_content(&wrapped);
        assert!(extracted.is_some(), "expected Some, got None");
        assert!(
            extracted.unwrap().contains("inner content"),
            "expected inner content in extracted: {:?}",
            extracted
        );
    }

    #[test]
    fn test_extract_managed_content_returns_none_without_markers() {
        assert_eq!(
            extract_managed_content("just some text"),
            None,
            "expected None for plain text"
        );
    }

    #[test]
    fn test_extract_managed_content_returns_none_only_start() {
        let content = format!("{}\nsome content", START_MARKER);
        assert_eq!(
            extract_managed_content(&content),
            None,
            "expected None with only start marker"
        );
    }

    #[test]
    fn test_extract_managed_content_preserves_surrounding_content() {
        let wrapped = wrap_in_markers("managed part", 1, &[]);
        let full = format!("before\n{}\nafter", wrapped);
        let extracted = extract_managed_content(&full).unwrap();
        assert!(
            !extracted.contains("before"),
            "extracted should not contain 'before': {:?}",
            extracted
        );
        assert!(
            !extracted.contains("after"),
            "extracted should not contain 'after': {:?}",
            extracted
        );
        assert!(
            extracted.contains("managed part"),
            "extracted should contain 'managed part': {:?}",
            extracted
        );
    }

    #[test]
    fn test_roundtrip_wrap_then_extract() {
        let original = "line one\nline two\nline three";
        let wrapped = wrap_in_markers(original, 2, &[]);
        let extracted = extract_managed_content(&wrapped).expect("should extract content");
        assert!(
            extracted.contains(original),
            "expected original content in extracted: {:?}",
            extracted
        );
    }

    #[test]
    fn test_extract_managed_content_returns_none_only_end() {
        let content = format!("some content\n{END_MARKER}");
        assert_eq!(
            extract_managed_content(&content),
            None,
            "expected None with only end marker"
        );
    }

    #[test]
    fn test_extract_managed_content_returns_none_reversed_markers() {
        // End marker appears before start marker
        let content = format!("{END_MARKER}\nsome content\n{START_MARKER}");
        assert_eq!(
            extract_managed_content(&content),
            None,
            "expected None when markers are reversed"
        );
    }

    #[test]
    fn test_extract_version_from_comment() {
        assert_eq!(extract_version("<!-- version: 3 -->"), Some(3));
    }

    #[test]
    fn test_extract_version_from_managed_section() {
        let wrapped = wrap_in_markers("content", 5, &[]);
        assert_eq!(extract_version(&wrapped), Some(5));
    }

    #[test]
    fn test_extract_version_none_when_absent() {
        assert_eq!(extract_version("no version here"), None);
    }

    #[test]
    fn test_extract_last_synced_returns_timestamp() {
        let wrapped = wrap_in_markers("content", 1, &[]);
        let timestamp = extract_last_synced(&wrapped).expect("should find timestamp");
        // Verify it parses as a valid RFC 3339 / ISO 8601 timestamp
        chrono::DateTime::parse_from_rfc3339(timestamp)
            .expect("timestamp should be valid RFC 3339");
    }

    #[test]
    fn test_extract_managed_content_no_newlines_around_content() {
        // Markers directly adjacent to content without newlines
        let content = format!("{START_MARKER}content{END_MARKER}");
        let extracted = extract_managed_content(&content);
        assert_eq!(
            extracted,
            Some("content"),
            "expected 'content' when no newlines around it"
        );
    }

    #[test]
    fn test_has_managed_section_false_reversed_markers() {
        let content = format!("{END_MARKER}\nsome content\n{START_MARKER}");
        assert!(
            !has_managed_section(&content),
            "expected false when markers are reversed"
        );
    }

    // --- find_managed_section_bounds tests ---

    #[test]
    fn test_find_managed_section_bounds_returns_correct_positions() {
        let content = wrap_in_markers("hello", 1, &[]);
        let (start_idx, end_idx) =
            find_managed_section_bounds(&content).expect("should find bounds in wrapped content");
        assert_eq!(
            &content[start_idx..start_idx + START_MARKER.len()],
            START_MARKER
        );
        assert_eq!(&content[end_idx..end_idx + END_MARKER.len()], END_MARKER);
        assert!(start_idx < end_idx, "start must be before end");
    }

    #[test]
    fn test_find_managed_section_bounds_returns_none_for_plain_text() {
        assert_eq!(find_managed_section_bounds("just plain text"), None);
    }

    #[test]
    fn test_find_managed_section_bounds_returns_none_for_reversed_markers() {
        let content = format!("{END_MARKER}\nsome content\n{START_MARKER}");
        assert_eq!(
            find_managed_section_bounds(&content),
            None,
            "expected None when markers are reversed"
        );
    }

    #[test]
    fn test_find_managed_section_bounds_returns_none_only_start() {
        let content = format!("{START_MARKER}\nsome content");
        assert_eq!(find_managed_section_bounds(&content), None);
    }

    #[test]
    fn test_find_managed_section_bounds_returns_none_only_end() {
        let content = format!("some content\n{END_MARKER}");
        assert_eq!(find_managed_section_bounds(&content), None);
    }

    #[test]
    fn test_timestamp_is_valid_iso8601() {
        let output = wrap_in_markers("test", 1, &[]);
        let prefix = "<!-- last-synced: ";
        let start = output.find(prefix).unwrap() + prefix.len();
        let end = output[start..].find(" -->").unwrap() + start;
        let timestamp = &output[start..end];
        // Validates that timestamp is valid ISO 8601 - panics if not
        let _ = chrono::DateTime::parse_from_rfc3339(timestamp).unwrap();
    }

    // --- extract_adr_ids tests ---
    #[test]
    fn test_extract_version_malformed_value() {
        // Version comment present but with non-numeric value
        assert_eq!(extract_version("<!-- version: abc -->"), None);
    }

    #[test]
    fn test_extract_last_synced_absent() {
        assert_eq!(extract_last_synced("no timestamp here"), None);
    }

    #[test]
    fn test_extract_version_ignores_user_content_outside_managed_section() {
        let managed = wrap_in_markers("managed content", 3, &[]);
        let full = format!("# My Custom Rules\n\n<!-- version: 99 -->\n\n{managed}\n\n## Footer\n");
        assert_eq!(extract_version(&full), Some(3));
    }

    #[test]
    fn test_extract_last_synced_ignores_user_content_outside_managed_section() {
        let managed = wrap_in_markers("managed content", 1, &[]);
        let full =
            format!("# My Notes\n\n<!-- last-synced: 1999-01-01T00:00:00Z -->\n\n{managed}\n");
        let ts = extract_last_synced(&full).expect("should find timestamp");
        assert_ne!(ts, "1999-01-01T00:00:00Z");
        // Verify the returned timestamp is actually from the managed section
        chrono::DateTime::parse_from_rfc3339(ts)
            .expect("should be a valid RFC 3339 timestamp from the managed section");
    }

    #[test]
    fn test_extract_version_ignores_version_after_managed_section() {
        let managed = wrap_in_markers("managed content", 5, &[]);
        let full = format!("{managed}\n\n<!-- version: 42 -->\n");
        assert_eq!(extract_version(&full), Some(5));
    }

    #[test]
    fn test_extract_version_falls_back_when_no_managed_section() {
        assert_eq!(extract_version("<!-- version: 7 -->"), Some(7));
    }

    #[test]
    fn test_extract_last_synced_falls_back_when_no_managed_section() {
        assert_eq!(
            extract_last_synced("<!-- last-synced: 2025-06-01T00:00:00Z -->"),
            Some("2025-06-01T00:00:00Z")
        );
    }
}
