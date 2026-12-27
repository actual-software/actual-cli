/// Soft-wrap a line to `width` visible characters.
///
/// Returns a `Vec<String>` with one element if the line fits within `width`,
/// or multiple elements if it must be broken.
///
/// Breaking strategy:
/// 1. Try to break at word boundaries (spaces). A continuation line has any
///    leading space trimmed.
/// 2. If a single word is wider than `width`, fall back to a hard character-by-
///    character break for that word.
///
/// Uses `console::measure_text_width` for ANSI-safe width measurement so that
/// lines with ANSI escape sequences are measured by their *visible* width.
///
/// Edge case: `width == 0` returns `vec![line.to_string()]` unchanged.
pub fn wrap_line(line: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return vec![line.to_string()];
    }
    // ANSI defensively here as well.
    let visible = console::measure_text_width(line);
    if visible <= width {
        return vec![line.to_string()];
    }

    // The line is wider than the pane — need to wrap.
    // Work on the ANSI-stripped version for simplicity (stored lines are plain).
    let plain = console::strip_ansi_codes(line);
    let mut result: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut current_width: usize = 0;

    // Split into space-separated tokens. We split by spaces and add words one
    // at a time. `split_inclusive(' ')` keeps the trailing space on each token
    // except the last. We process tokens and track whether to add a space
    // separator between words on the same line.
    //
    // Collect words (non-space content) by splitting on ASCII space.
    let words: Vec<&str> = plain.split(' ').collect();

    for word in &words {
        let word_width = console::measure_text_width(word);

        if current_width == 0 {
            // Starting a new display line.
            if word_width <= width {
                current.push_str(word);
                current_width = word_width;
            } else {
                // Word alone exceeds width — hard break it.
                hard_break_into(&mut result, word, width);
                if let Some(last) = result.pop() {
                    current = last;
                    current_width = console::measure_text_width(&current);
                }
            }
        } else {
            // We're mid-line. Adding " " + word would use current_width + 1 + word_width.
            let needed = current_width + 1 + word_width;
            if needed <= width {
                // Fits on current line (with space separator).
                current.push(' ');
                current_width += 1;
                current.push_str(word);
                current_width += word_width;
            } else if word_width <= width {
                // Word fits on a fresh line but not on the current one.
                result.push(current.clone());
                current = word.to_string();
                current_width = word_width;
            } else {
                // Word alone exceeds width — flush current line, then hard break.
                result.push(current.clone());
                current = String::new();
                current_width = 0;
                hard_break_into(&mut result, word, width);
                if let Some(last) = result.pop() {
                    current = last;
                    current_width = console::measure_text_width(&current);
                }
            }
        }
    }

    // Push whatever remains in the current line buffer.
    result.push(current);

    result
}

/// Break `text` into chunks of at most `width` visible characters and append
/// them to `out`. The last chunk may be shorter than `width`; it is pushed
/// even if empty so that the caller has something to continue building from.
fn hard_break_into(out: &mut Vec<String>, text: &str, width: usize) {
    let mut chunk = String::new();
    let mut chunk_width: usize = 0;

    for ch in text.chars() {
        let ch_width = console::measure_text_width(&ch.to_string());
        if chunk_width + ch_width > width {
            out.push(chunk);
            chunk = String::new();
            chunk_width = 0;
        }
        chunk.push(ch);
        chunk_width += ch_width;
    }
    // Always push the last chunk (even if empty) so the caller can continue.
    out.push(chunk);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_wrap_line_short_line_unchanged() {
        let result = wrap_line("hello", 20);
        assert_eq!(result, vec!["hello"]);
    }

    #[test]
    fn test_wrap_line_exact_width_not_wrapped() {
        let result = wrap_line("hello", 5);
        assert_eq!(result, vec!["hello"]);
    }

    #[test]
    fn test_wrap_line_splits_at_word_boundary() {
        let result = wrap_line("hello world", 7);
        assert_eq!(result.len(), 2);
        for part in &result {
            let w = console::measure_text_width(part);
            assert!(w <= 7);
        }
        // Both words must be present somewhere
        let joined = result.join(" ");
        assert!(joined.contains("hello"));
        assert!(joined.contains("world"));
    }

    #[test]
    fn test_wrap_line_hard_breaks_very_long_word() {
        let word = "a".repeat(20);
        let result = wrap_line(&word, 5);
        // Should produce 4 chunks of 5 chars each
        assert_eq!(result.len(), 4);
        for part in &result {
            let w = console::measure_text_width(part);
            assert!(w <= 5);
        }
    }

    #[test]
    fn test_wrap_line_multiple_words_fit_on_same_line() {
        // "hi there world" at width=10: "hi there" (8) fits, "world" starts new line
        let result = wrap_line("hi there world", 10);
        assert_eq!(result.len(), 2);
        assert_eq!(result[0], "hi there");
        assert_eq!(result[1], "world");
    }

    #[test]
    fn test_wrap_line_hard_break_mid_line() {
        // "ab" fits at width=5, then "aaaaaaaaaa" (10 chars) doesn't fit
        // at all on current or new line — must hard-break
        let result = wrap_line("ab aaaaaaaaaa", 5);
        // "ab" → line 1; "aaaaa" → line 2; "aaaaa" → line 3
        assert_eq!(result.len(), 3);
        for part in &result {
            let w = console::measure_text_width(part);
            assert!(w <= 5);
        }
    }

    #[test]
    fn test_wrap_line_empty_line() {
        let result = wrap_line("", 10);
        assert_eq!(result, vec![""]);
    }

    #[test]
    fn test_wrap_line_width_zero() {
        let result = wrap_line("hello", 0);
        assert_eq!(result, vec!["hello"]);
    }
}
