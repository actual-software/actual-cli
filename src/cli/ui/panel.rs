//! Box-drawing panel helpers for consistent CLI output framing.
//!
//! The [`Panel`] builder produces bordered, box-drawn panels using Unicode
//! box-drawing characters. Panel rendering is a **pure function** — it does
//! not query the terminal. Callers determine width and pass it to
//! [`Panel::render`].
//!
//! # Width detection (call-site responsibility)
//!
//! ```ignore
//! let width = console::Term::stdout().size_checked()
//!     .map(|(_, cols)| cols as usize)
//!     .unwrap_or(80)
//!     .min(90);
//! let output = panel.render(width);
//! ```
//!
//! # NO_COLOR behaviour
//!
//! Box-drawing characters are plain Unicode and render identically regardless
//! of `NO_COLOR`. Only styled content inside panels is affected. Panel borders
//! use [`theme::border()`](super::theme::border) (dim), which respects
//! `NO_COLOR` automatically via `console::style()`.

use std::fmt::Write;

use super::theme;

/// Minimum panel width. Below this threshold, [`Panel::render`] degrades to
/// plain unframed text (content lines without borders).
const MIN_PANEL_WIDTH: usize = 40;

/// The SGR sequence `console` closes every styled span with.
const ANSI_RESET: &str = "\x1b[0m";

/// A row inside a [`Panel`].
enum PanelRow {
    /// Full-width content line.
    Line(String),
    /// Content that wraps onto as many lines as it needs, each line starting
    /// `indent` columns in.
    Wrapped { text: String, indent: usize },
    /// Key-value pair with optional right-aligned annotation.
    KeyValue {
        key: String,
        value: String,
        annotation: Option<String>,
    },
    /// Horizontal separator: `├───┤`.
    Separator,
    /// Footer line: rendered with a separator above and muted (dim) text,
    /// visually distinct from a plain [`PanelRow::Line`].
    Footer(String),
}

/// A box-drawn panel with optional title and mixed content rows.
///
/// Use the builder methods to assemble content, then call [`Panel::render`]
/// with the desired width.
pub struct Panel {
    title: Option<String>,
    rows: Vec<PanelRow>,
}

impl Panel {
    /// Create a new untitled panel.
    pub fn new() -> Self {
        Self {
            title: None,
            rows: Vec::new(),
        }
    }

    /// Create a new panel with a title embedded in the top border.
    pub fn titled(title: &str) -> Self {
        Self {
            title: Some(title.to_string()),
            rows: Vec::new(),
        }
    }

    /// Add a full-width content line.
    pub fn line(mut self, text: &str) -> Self {
        self.rows.push(PanelRow::Line(text.to_string()));
        self
    }

    /// Add content that wraps onto as many lines as it needs, where
    /// [`Panel::line`] would truncate it.
    pub fn wrapped(self, text: &str) -> Self {
        self.wrapped_indented(0, text)
    }

    /// Add content that wraps like [`Panel::wrapped`], with every line,
    /// continuation lines included, starting `indent` columns in.
    pub fn wrapped_indented(mut self, indent: usize, text: &str) -> Self {
        self.rows.push(PanelRow::Wrapped {
            text: text.to_string(),
            indent,
        });
        self
    }

    /// Add a key-value row.
    pub fn kv(mut self, key: &str, value: &str) -> Self {
        self.rows.push(PanelRow::KeyValue {
            key: key.to_string(),
            value: value.to_string(),
            annotation: None,
        });
        self
    }

    /// Add a key-value row with a right-aligned annotation.
    pub fn kv_annotated(mut self, key: &str, value: &str, annotation: &str) -> Self {
        self.rows.push(PanelRow::KeyValue {
            key: key.to_string(),
            value: value.to_string(),
            annotation: Some(annotation.to_string()),
        });
        self
    }

    /// Add a horizontal separator (`├───┤`).
    pub fn separator(mut self) -> Self {
        self.rows.push(PanelRow::Separator);
        self
    }

    /// Add a footer row: rendered with a separator above and muted text,
    /// visually distinct from [`Panel::line`].
    pub fn footer(mut self, text: &str) -> Self {
        self.rows.push(PanelRow::Footer(text.to_string()));
        self
    }

    /// Render the panel as a string at the given `width` (in columns).
    ///
    /// If `width < MIN_PANEL_WIDTH` (40), the panel degrades to plain unframed
    /// text — just the content lines without borders.
    pub fn render(&self, width: usize) -> String {
        if width < MIN_PANEL_WIDTH {
            return self.render_plain();
        }

        let mut out = String::new();

        // Inner width is panel width minus the border + padding on each side:
        // "│ " (2) on the left and " │" (2) on the right = 4 total.
        let inner = width.saturating_sub(4);

        // ── Top border ──
        out.push_str(&self.render_top_border(width));
        out.push('\n');

        // ── Content rows ──
        for row in &self.rows {
            match row {
                PanelRow::Line(text) => {
                    let line = Self::fit_content(text, inner);
                    let _ = writeln!(
                        out,
                        "{} {}{} {}",
                        theme::border("│"),
                        line,
                        Self::padding(inner, Self::visual_width(text).min(inner)),
                        theme::border("│"),
                    );
                }
                PanelRow::Wrapped { text, indent } => {
                    // An indent as wide as the box still leaves the text a column.
                    let indent = (*indent).min(inner.saturating_sub(1));
                    let lead = " ".repeat(indent);
                    for line in Self::wrap(text, inner - indent) {
                        let _ = writeln!(
                            out,
                            "{} {}{}{} {}",
                            theme::border("│"),
                            lead,
                            line,
                            Self::padding(inner, indent + Self::visual_width(&line)),
                            theme::border("│"),
                        );
                    }
                }
                PanelRow::KeyValue {
                    key,
                    value,
                    annotation,
                } => {
                    Self::render_kv(&mut out, key, value, annotation.as_deref(), inner);
                }
                PanelRow::Separator => {
                    let fill: String = "─".repeat(inner + 2);
                    let _ = writeln!(
                        out,
                        "{}{}{}",
                        theme::border("├"),
                        theme::border(fill),
                        theme::border("┤")
                    );
                }
                PanelRow::Footer(text) => {
                    // Separator above footer
                    let fill: String = "─".repeat(inner + 2);
                    let _ = writeln!(
                        out,
                        "{}{}{}",
                        theme::border("├"),
                        theme::border(fill),
                        theme::border("┤")
                    );
                    // Muted footer text
                    let line = Self::fit_content(text, inner);
                    let _ = writeln!(
                        out,
                        "{} {}{} {}",
                        theme::border("│"),
                        theme::muted(&line),
                        Self::padding(inner, Self::visual_width(text).min(inner)),
                        theme::border("│"),
                    );
                }
            }
        }

        // ── Bottom border ──
        let bottom_fill: String = "─".repeat(width.saturating_sub(2));
        let _ = write!(
            out,
            "{}{}{}",
            theme::border("╰"),
            theme::border(bottom_fill),
            theme::border("╯")
        );

        out
    }

    /// Render the top border, embedding the title if present.
    fn render_top_border(&self, width: usize) -> String {
        match &self.title {
            Some(title) => {
                // Format: ┌─ Title ─...─┐
                // Total: ┌(1) + ─ (2) + title + " "(1) + dashes + ┐(1) = width
                // So dashes = width - 5 - title_visual
                let title_visual = console::measure_text_width(title);
                let overhead = 5; // ┌(1) + "─ "(2) + " "(1) + ┐(1)

                let available_for_title = width.saturating_sub(overhead + 1); // need at least 1 dash

                if title_visual > available_for_title {
                    // Title is too long — truncate it.
                    let truncated = console::truncate_str(title, available_for_title, "…");
                    let truncated_width = console::measure_text_width(&truncated);
                    let dashes = width.saturating_sub(overhead + truncated_width);
                    let dash_str: String = "─".repeat(dashes);
                    format!(
                        "{}{}{}{}{}{}",
                        theme::border("╭"),
                        theme::border("─ "),
                        theme::heading(&*truncated),
                        theme::border(" "),
                        theme::border(dash_str),
                        theme::border("╮"),
                    )
                } else {
                    let dashes = width.saturating_sub(overhead + title_visual);
                    let dash_str: String = "─".repeat(dashes);
                    format!(
                        "{}{}{}{}{}{}",
                        theme::border("╭"),
                        theme::border("─ "),
                        theme::heading(title),
                        theme::border(" "),
                        theme::border(dash_str),
                        theme::border("╮"),
                    )
                }
            }
            None => {
                let fill: String = "─".repeat(width.saturating_sub(2));
                format!(
                    "{}{}{}",
                    theme::border("╭"),
                    theme::border(fill),
                    theme::border("╮")
                )
            }
        }
    }

    /// Render a key-value row, with optional right-aligned annotation.
    fn render_kv(out: &mut String, key: &str, value: &str, annotation: Option<&str>, inner: usize) {
        // Format: "key: value" or "key: value    annotation"
        let kv_text = format!("{key}: {value}");
        let kv_width = console::measure_text_width(&kv_text);

        match annotation {
            Some(ann) => {
                let ann_width = console::measure_text_width(ann);
                // We need: kv_text + at least 2 spaces + annotation
                let total_content = kv_width + 2 + ann_width;

                if total_content <= inner {
                    // Fits: pad between kv and annotation
                    let gap = inner - kv_width - ann_width;
                    let gap_str: String = " ".repeat(gap);
                    let _ = writeln!(
                        out,
                        "{} {}{}{} {}",
                        theme::border("│"),
                        kv_text,
                        gap_str,
                        ann,
                        theme::border("│"),
                    );
                } else {
                    // Doesn't fit: truncate the kv portion, drop annotation
                    let line = Self::fit_content(&kv_text, inner);
                    let vis = Self::visual_width(&kv_text).min(inner);
                    let _ = writeln!(
                        out,
                        "{} {}{} {}",
                        theme::border("│"),
                        line,
                        Self::padding(inner, vis),
                        theme::border("│"),
                    );
                }
            }
            None => {
                let line = Self::fit_content(&kv_text, inner);
                let vis = Self::visual_width(&kv_text).min(inner);
                let _ = writeln!(
                    out,
                    "{} {}{} {}",
                    theme::border("│"),
                    line,
                    Self::padding(inner, vis),
                    theme::border("│"),
                );
            }
        }
    }

    /// Fit content to the inner width, truncating with "…" if necessary.
    fn fit_content(text: &str, inner: usize) -> String {
        let vis = Self::visual_width(text);
        if vis > inner {
            console::truncate_str(text, inner, "…").into_owned()
        } else {
            text.to_string()
        }
    }

    /// Break `text` into lines no wider than `width`: at spaces where it can,
    /// mid-word when a word is wider than a line, and at every newline.
    fn wrap(text: &str, width: usize) -> Vec<String> {
        let mut lines = Vec::new();
        for paragraph in text.split('\n') {
            let mut line = String::new();
            for (i, word) in paragraph.split(' ').enumerate() {
                let used = Self::visual_width(&line);
                if i > 0 && used + 1 + Self::visual_width(word) <= width {
                    line.push(' ');
                    line.push_str(word);
                } else {
                    if i > 0 {
                        lines.push(std::mem::take(&mut line));
                    }
                    line = Self::break_word(word, width, &mut lines);
                }
            }
            lines.push(line);
        }
        Self::carry_styles(&mut lines);
        lines
    }

    /// Split `word` into chunks of at most `width` columns, pushing each full
    /// chunk onto `lines` and returning the last one.
    fn break_word(word: &str, width: usize, lines: &mut Vec<String>) -> String {
        let mut chunk = String::new();
        let mut used = 0;
        for (piece, is_ansi) in console::AnsiCodeIterator::new(word) {
            if is_ansi {
                chunk.push_str(piece);
                continue;
            }
            for ch in piece.chars() {
                let ch_width = Self::visual_width(ch.encode_utf8(&mut [0; 4]));
                if used > 0 && used + ch_width > width {
                    lines.push(std::mem::take(&mut chunk));
                    used = 0;
                }
                chunk.push(ch);
                used += ch_width;
            }
        }
        chunk
    }

    /// End every line that leaves a style open with a reset, and reopen that
    /// style at the start of the next line, so a styled span that wraps keeps
    /// its style without bleeding into the border.
    fn carry_styles(lines: &mut [String]) {
        let mut open = String::new();
        for line in lines.iter_mut() {
            let mut active = open.clone();
            let codes = console::AnsiCodeIterator::new(line).filter(|&(_, is_ansi)| is_ansi);
            for (code, _) in codes {
                if code == ANSI_RESET {
                    active.clear();
                } else {
                    active.push_str(code);
                }
            }
            line.insert_str(0, &open);
            if !active.is_empty() {
                line.push_str(ANSI_RESET);
            }
            open = active;
        }
    }

    /// Right-pad to fill the remaining inner width.
    fn padding(inner: usize, used: usize) -> String {
        let remaining = inner.saturating_sub(used);
        " ".repeat(remaining)
    }

    /// Measure the visual width of text, handling ANSI escape codes.
    fn visual_width(text: &str) -> usize {
        console::measure_text_width(text)
    }

    /// Plain-text fallback for narrow terminals (width < MIN_PANEL_WIDTH).
    fn render_plain(&self) -> String {
        let mut out = String::new();

        if let Some(title) = &self.title {
            let _ = writeln!(out, "{title}");
        }

        for row in &self.rows {
            match row {
                PanelRow::Line(text) => {
                    let _ = writeln!(out, "{text}");
                }
                PanelRow::Wrapped { text, indent } => {
                    let _ = writeln!(out, "{}{text}", " ".repeat(*indent));
                }
                PanelRow::KeyValue {
                    key,
                    value,
                    annotation,
                } => {
                    if let Some(ann) = annotation {
                        let _ = writeln!(out, "{key}: {value}  {ann}");
                    } else {
                        let _ = writeln!(out, "{key}: {value}");
                    }
                }
                PanelRow::Separator => {
                    let _ = writeln!(out, "---");
                }
                PanelRow::Footer(text) => {
                    let _ = writeln!(out, "---");
                    let _ = writeln!(out, "{text}");
                }
            }
        }

        out
    }
}

impl Default for Panel {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Strip ANSI codes from rendered output for assertion.
    fn plain(rendered: &str) -> String {
        console::strip_ansi_codes(rendered).into_owned()
    }

    // ── 1. Empty panel ──

    #[test]
    fn empty_panel_renders_top_and_bottom_borders() {
        let rendered = Panel::new().render(80);
        let p = plain(&rendered);
        let lines: Vec<&str> = p.lines().collect();
        assert_eq!(
            lines.len(),
            2,
            "empty panel should have 2 lines (top + bottom)"
        );
        assert!(lines[0].starts_with('╭'), "top border should start with ╭");
        assert!(lines[0].ends_with('╮'), "top border should end with ╮");
        assert!(
            lines[1].starts_with('╰'),
            "bottom border should start with ╰"
        );
        assert!(lines[1].ends_with('╯'), "bottom border should end with ╯");
        assert_eq!(
            lines[0].chars().count(),
            80,
            "top border should be 80 chars wide"
        );
        assert_eq!(
            lines[1].chars().count(),
            80,
            "bottom border should be 80 chars wide"
        );
    }

    // ── 2. Titled panel ──

    #[test]
    fn titled_panel_embeds_title_in_top_border() {
        let rendered = Panel::titled("Config").render(80);
        let p = plain(&rendered);
        let lines: Vec<&str> = p.lines().collect();
        assert!(
            lines[0].starts_with("╭─ Config "),
            "top border should start with '╭─ Config '"
        );
        assert!(lines[0].ends_with('╮'), "top border should end with ╮");
        assert_eq!(lines[0].chars().count(), 80);
    }

    // ── 3. Single line ──

    #[test]
    fn single_line_panel_renders_content_between_borders() {
        let rendered = Panel::new().line("hello").render(80);
        let p = plain(&rendered);
        let lines: Vec<&str> = p.lines().collect();
        assert_eq!(lines.len(), 3, "should have top + 1 content + bottom");
        assert!(
            lines[1].starts_with("│ "),
            "content line should start with '│ '"
        );
        assert!(
            lines[1].ends_with(" │"),
            "content line should end with ' │'"
        );
        assert!(lines[1].contains("hello"), "content should contain 'hello'");
        assert_eq!(lines[1].chars().count(), 80);
    }

    // ── 4. Key-value rows ──

    #[test]
    fn kv_rows_show_key_colon_value() {
        let rendered = Panel::new()
            .kv("Name", "actual-cli")
            .kv("Version", "1.0.0")
            .render(80);
        let p = plain(&rendered);
        assert!(
            p.contains("Name: actual-cli"),
            "should contain 'Name: actual-cli'"
        );
        assert!(
            p.contains("Version: 1.0.0"),
            "should contain 'Version: 1.0.0'"
        );

        // Verify borders on content lines
        let lines: Vec<&str> = p.lines().collect();
        for line in &lines[1..lines.len() - 1] {
            assert!(
                line.starts_with("│ "),
                "kv line should start with '│ ': {line}"
            );
            assert!(line.ends_with(" │"), "kv line should end with ' │': {line}");
            assert_eq!(line.chars().count(), 80);
        }
    }

    // ── 5. Key-value with annotation ──

    #[test]
    fn kv_annotated_shows_right_aligned_annotation() {
        let rendered = Panel::new()
            .kv_annotated("Status", "synced", "(3s ago)")
            .render(80);
        let p = plain(&rendered);
        let content_line = p.lines().nth(1).expect("should have content line");
        assert!(
            content_line.contains("Status: synced"),
            "should contain key-value: {content_line}"
        );
        assert!(
            content_line.contains("(3s ago)"),
            "should contain annotation: {content_line}"
        );
        // Annotation should be to the right of the value
        let kv_pos = content_line.find("Status: synced").unwrap();
        let ann_pos = content_line.find("(3s ago)").unwrap();
        assert!(
            ann_pos > kv_pos + "Status: synced".len(),
            "annotation should be right of value"
        );
    }

    // ── 6. Separator ──

    #[test]
    fn separator_renders_t_junctions() {
        let rendered = Panel::new()
            .line("above")
            .separator()
            .line("below")
            .render(80);
        let p = plain(&rendered);
        let lines: Vec<&str> = p.lines().collect();
        // Find the separator line (should be line index 2)
        let sep = lines[2];
        assert!(sep.starts_with('├'), "separator should start with ├: {sep}");
        assert!(sep.ends_with('┤'), "separator should end with ┤: {sep}");
        assert!(
            sep.chars().all(|c| c == '├' || c == '─' || c == '┤'),
            "separator should only contain ├, ─, ┤: {sep}"
        );
        assert_eq!(sep.chars().count(), 80);
    }

    // ── 7. Footer ──

    #[test]
    fn footer_renders_with_separator_above_and_muted_text() {
        let rendered = Panel::new()
            .line("content")
            .footer("Total: 5 items")
            .render(80);
        let p = plain(&rendered);
        let lines: Vec<&str> = p.lines().collect();
        // Structure: top(0) + content(1) + footer-sep(2) + footer-text(3) + bottom(4)
        assert_eq!(lines.len(), 5, "should have 5 lines");
        let sep_line = lines[2];
        assert!(
            sep_line.starts_with('├'),
            "separator above footer should start with ├: {sep_line}"
        );
        assert!(
            sep_line.ends_with('┤'),
            "separator above footer should end with ┤: {sep_line}"
        );
        let footer_line = lines[3];
        assert!(
            footer_line.contains("Total: 5 items"),
            "footer should contain text: {footer_line}"
        );
        assert!(
            footer_line.starts_with("│ "),
            "footer should have left border"
        );
        assert!(
            footer_line.ends_with(" │"),
            "footer should have right border"
        );
    }

    #[test]
    fn footer_is_distinct_from_line() {
        // A plain line should NOT insert a separator above it; a footer SHOULD.
        let with_line = plain(&Panel::new().line("text").render(80));
        let with_footer = plain(&Panel::new().footer("text").render(80));

        let line_rows: Vec<&str> = with_line.lines().collect();
        let footer_rows: Vec<&str> = with_footer.lines().collect();

        // line: top + content + bottom = 3 rows
        assert_eq!(line_rows.len(), 3, "line panel should have 3 rows");
        // footer: top + separator + footer-text + bottom = 4 rows
        assert_eq!(
            footer_rows.len(),
            4,
            "footer panel should have 4 rows (sep + text)"
        );

        // The extra row in footer is the separator
        let sep_row = footer_rows[1];
        assert!(
            sep_row.starts_with('├'),
            "footer's extra row should be a separator: {sep_row}"
        );
    }

    // ── 8. Width 80 vs 120 ──

    #[test]
    fn width_adjusts_border_and_padding() {
        let panel = Panel::new().line("test");

        let r80 = plain(&panel.render(80));
        let r120 = plain(&panel.render(120));

        let lines_80: Vec<&str> = r80.lines().collect();
        let lines_120: Vec<&str> = r120.lines().collect();

        // All lines in each rendering should match their target width
        for line in &lines_80 {
            assert_eq!(
                line.chars().count(),
                80,
                "width=80: line should be 80 chars: '{line}'"
            );
        }
        for line in &lines_120 {
            assert_eq!(
                line.chars().count(),
                120,
                "width=120: line should be 120 chars: '{line}'"
            );
        }
    }

    // ── 9. Width below MIN_PANEL_WIDTH ──

    #[test]
    fn narrow_width_degrades_to_plain_text() {
        let rendered = Panel::titled("Config")
            .line("hello")
            .kv("key", "val")
            .separator()
            .footer("done")
            .render(30);

        // Should NOT contain box-drawing characters
        assert!(!rendered.contains('┌'), "plain mode should not have ┌");
        assert!(!rendered.contains('│'), "plain mode should not have │");
        assert!(!rendered.contains('└'), "plain mode should not have └");

        // Should contain content
        assert!(rendered.contains("Config"), "should contain title");
        assert!(rendered.contains("hello"), "should contain line content");
        assert!(rendered.contains("key: val"), "should contain kv");
        assert!(rendered.contains("---"), "separator should degrade to ---");
        assert!(rendered.contains("done"), "should contain footer");
    }

    // ── 10. Styled content (ANSI-aware width) ──

    #[test]
    fn styled_content_does_not_break_alignment() {
        let styled = format!("{}", theme::success("OK"));
        let rendered = Panel::new().line(&styled).render(80);
        let p = plain(&rendered);
        let lines: Vec<&str> = p.lines().collect();

        // Content line should still be exactly 80 chars (ANSI codes stripped)
        assert_eq!(
            lines[1].chars().count(),
            80,
            "styled content line should be 80 chars after stripping ANSI"
        );
        assert!(lines[1].contains("OK"), "content should contain 'OK'");
    }

    // ── 11. Title truncation ──

    #[test]
    fn long_title_is_truncated() {
        let long_title = "This Is A Very Long Title That Should Be Truncated";
        let rendered = Panel::titled(long_title).render(40);
        let p = plain(&rendered);
        let lines: Vec<&str> = p.lines().collect();
        let top = lines[0];

        assert_eq!(
            top.chars().count(),
            40,
            "top border should be exactly 40 chars: '{top}'"
        );
        assert!(top.starts_with("╭─ "), "should start with ╭─ : '{top}'");
        assert!(top.ends_with('╮'), "should end with ╮: '{top}'");
        assert!(
            top.contains('…'),
            "truncated title should contain …: '{top}'"
        );
    }

    // ── 12. Content truncation ──

    #[test]
    fn long_content_is_truncated_with_ellipsis() {
        let long_text = "A".repeat(200);
        let rendered = Panel::new().line(&long_text).render(50);
        let p = plain(&rendered);
        let content_line = p.lines().nth(1).expect("should have content line");

        assert_eq!(
            content_line.chars().count(),
            50,
            "content line should be 50 chars: '{content_line}'"
        );
        assert!(
            content_line.contains('…'),
            "truncated content should contain …: '{content_line}'"
        );
    }

    // ── Additional coverage tests ──

    #[test]
    fn default_creates_empty_panel() {
        let panel = Panel::default();
        let rendered = panel.render(80);
        let p = plain(&rendered);
        let lines: Vec<&str> = p.lines().collect();
        assert_eq!(lines.len(), 2, "default panel should have 2 lines");
    }

    #[test]
    fn kv_annotated_overflow_drops_annotation() {
        // Use a very long key+value so annotation doesn't fit at width 40
        let long_value = "A".repeat(40);
        let rendered = Panel::new()
            .kv_annotated("Key", &long_value, "(annotation)")
            .render(40);
        let p = plain(&rendered);
        let content_line = p.lines().nth(1).expect("should have content line");

        // Line should be exactly 40 chars
        assert_eq!(
            content_line.chars().count(),
            40,
            "content line should be 40 chars: '{content_line}'"
        );
        // Annotation should not appear (dropped because it doesn't fit)
        assert!(
            !content_line.contains("(annotation)"),
            "annotation should be dropped when it doesn't fit: '{content_line}'"
        );
        // Content should be truncated
        assert!(
            content_line.contains('…'),
            "overflowing kv should be truncated: '{content_line}'"
        );
    }

    #[test]
    fn plain_text_without_title() {
        let rendered = Panel::new().line("hello").kv("key", "val").render(30);
        // Should not start with a title line
        assert!(
            rendered.starts_with("hello"),
            "plain text without title should start with first content line"
        );
        assert!(rendered.contains("key: val"), "should contain kv");
    }

    #[test]
    fn plain_text_kv_annotated() {
        let rendered = Panel::new()
            .kv_annotated("Status", "ok", "(fast)")
            .render(30);
        assert!(
            rendered.contains("Status: ok  (fast)"),
            "plain text kv_annotated should show annotation: '{rendered}'"
        );
    }

    #[test]
    fn plain_text_kv_without_annotation() {
        let rendered = Panel::new().kv("key", "val").render(30);
        assert!(
            rendered.contains("key: val"),
            "plain text kv should show key: val"
        );
        // Should not have extra spaces from annotation
        assert!(
            rendered.trim_end().ends_with("key: val"),
            "should end with just key: val"
        );
    }

    #[test]
    fn plain_text_footer_renders_separator_and_text() {
        // Footer in plain mode (width < MIN_PANEL_WIDTH) emits "---\n<text>\n"
        let rendered = Panel::new().footer("summary line").render(30);
        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(
            lines.len(),
            2,
            "plain footer should produce 2 lines (--- + text)"
        );
        assert_eq!(lines[0], "---", "first plain footer line should be ---");
        assert_eq!(
            lines[1], "summary line",
            "second plain footer line should be the text"
        );
    }

    #[test]
    fn long_footer_is_truncated() {
        let long_footer = "F".repeat(200);
        let rendered = Panel::new().footer(&long_footer).render(50);
        let p = plain(&rendered);
        // Footer now emits: top(0) + separator(1) + footer-text(2) + bottom(3)
        let footer_line = p.lines().nth(2).expect("should have footer line");
        assert_eq!(
            footer_line.chars().count(),
            50,
            "footer line should be 50 chars: '{footer_line}'"
        );
        assert!(
            footer_line.contains('…'),
            "long footer should be truncated: '{footer_line}'"
        );
    }

    #[test]
    fn kv_long_value_is_truncated() {
        let long_val = "V".repeat(200);
        let rendered = Panel::new().kv("Key", &long_val).render(50);
        let p = plain(&rendered);
        let content_line = p.lines().nth(1).expect("should have content line");
        assert_eq!(
            content_line.chars().count(),
            50,
            "kv line should be 50 chars: '{content_line}'"
        );
        assert!(
            content_line.contains('…'),
            "long kv should be truncated: '{content_line}'"
        );
    }

    // ── 13. Multiple mixed rows ──

    #[test]
    fn multiple_mixed_rows_render_correctly() {
        let rendered = Panel::titled("Summary")
            .line("Overview of results")
            .separator()
            .kv("Files", "12")
            .kv("Rules", "48")
            .kv_annotated("Status", "ok", "(3.2s)")
            .separator()
            .footer("Done in 3.2s")
            .render(60);
        let p = plain(&rendered);
        let lines: Vec<&str> = p.lines().collect();

        // Expected: top + line + sep + 3 kvs + sep + footer-sep + footer-text + bottom = 10 lines
        // (footer() now emits a separator row + a muted text row)
        assert_eq!(lines.len(), 10, "expected 10 lines");

        // All lines should be exactly 60 chars
        for (i, line) in lines.iter().enumerate() {
            assert_eq!(
                line.chars().count(),
                60,
                "line {i} should be 60 chars: '{line}'"
            );
        }

        // Verify content
        assert!(p.contains("Summary"), "should contain title");
        assert!(
            p.contains("Overview of results"),
            "should contain line content"
        );
        assert!(p.contains("Files: 12"), "should contain Files kv");
        assert!(p.contains("Rules: 48"), "should contain Rules kv");
        assert!(p.contains("Status: ok"), "should contain Status kv");
        assert!(p.contains("(3.2s)"), "should contain annotation");
        assert!(p.contains("Done in 3.2s"), "should contain footer");
    }

    // ── 14. Wrapped rows ──

    /// The content rows of a rendered panel, borders and padding stripped.
    fn wrapped_content(p: &str) -> Vec<&str> {
        p.lines()
            .filter(|l| l.starts_with("│ "))
            .map(|l| l.trim_start_matches("│ ").trim_end_matches('│').trim_end())
            .collect()
    }

    #[test]
    fn wrapped_text_breaks_at_spaces_and_keeps_every_word() {
        let text = "Token exchange failed (HTTP 500 Internal Server Error): \
                    server_error: Failed to process token request";
        let p = plain(&Panel::new().wrapped(text).render(50));

        for line in p.lines() {
            assert_eq!(
                line.chars().count(),
                50,
                "line should be 50 chars: '{line}'"
            );
            assert!(
                !line.contains('…'),
                "wrapped text is never truncated: '{line}'"
            );
        }
        let content = wrapped_content(&p);
        assert!(content.len() > 1, "text should take several lines: {p}");
        assert_eq!(content.join(" "), text);
    }

    #[test]
    fn wrapped_word_longer_than_a_line_breaks_mid_word() {
        let word = "A".repeat(100);
        let p = plain(&Panel::new().wrapped(&word).render(40));

        // 36 columns inside the borders: 36 + 36 + 28.
        assert_eq!(
            wrapped_content(&p),
            ["A".repeat(36), "A".repeat(36), "A".repeat(28)]
        );
        for line in p.lines() {
            assert_eq!(
                line.chars().count(),
                40,
                "line should be 40 chars: '{line}'"
            );
        }
    }

    #[test]
    fn wrapped_text_breaks_at_newlines_inside_the_box() {
        let p = plain(&Panel::new().wrapped("first\nsecond").render(40));
        let lines: Vec<&str> = p.lines().collect();

        assert_eq!(lines.len(), 4, "top, two content lines, bottom: {p}");
        assert_eq!(wrapped_content(&p), ["first", "second"]);
        for line in &lines[1..3] {
            assert!(
                line.ends_with('│'),
                "newline should not break the border: '{line}'"
            );
        }
    }

    #[test]
    fn wrapped_text_that_fits_is_one_line_and_keeps_its_indent() {
        let p = plain(&Panel::new().wrapped("  indented text").render(40));
        let lines: Vec<&str> = p.lines().collect();

        assert_eq!(lines.len(), 3, "top, one content line, bottom: {p}");
        assert!(lines[1].starts_with("│   indented text "), "'{}'", lines[1]);
    }

    #[test]
    fn wrapped_styled_text_keeps_its_style_and_the_box_aligned() {
        let styled = console::style("one two three four five six seven eight nine ten eleven")
            .cyan()
            .force_styling(true)
            .to_string();
        assert!(
            styled.ends_with(ANSI_RESET),
            "console closes spans with ANSI_RESET"
        );
        let rendered = Panel::new().wrapped(&styled).render(40);
        let p = plain(&rendered);

        assert_eq!(wrapped_content(&p).len(), 2, "{p}");
        for line in p.lines() {
            assert_eq!(
                line.chars().count(),
                40,
                "line should be 40 chars: '{line}'"
            );
        }
        for line in rendered.lines().filter(|l| l.contains("│ ")) {
            assert!(
                line.contains("\x1b[36m"),
                "each wrapped line is cyan: {line:?}"
            );
        }
    }

    #[test]
    fn wrap_closes_and_reopens_a_style_across_a_break() {
        let cyan = "\x1b[36m";
        let lines = Panel::wrap(&format!("Fix: {cyan}one two three{ANSI_RESET}"), 12);

        assert_eq!(
            lines,
            [
                format!("Fix: {cyan}one two{ANSI_RESET}"),
                format!("{cyan}three{ANSI_RESET}"),
            ]
        );
    }

    #[test]
    fn wrap_carries_a_style_through_a_word_broken_mid_word() {
        let cyan = "\x1b[36m";
        let lines = Panel::wrap(&format!("{cyan}abcdefgh{ANSI_RESET}"), 3);

        assert_eq!(
            lines,
            [
                format!("{cyan}abc{ANSI_RESET}"),
                format!("{cyan}def{ANSI_RESET}"),
                format!("{cyan}gh{ANSI_RESET}"),
            ]
        );
    }

    #[test]
    fn wrap_measures_wide_characters_by_their_columns() {
        // Each of these takes two columns, so five columns hold two of them.
        assert_eq!(
            Panel::wrap("日本語テキスト", 5),
            ["日本", "語テ", "キス", "ト"]
        );
    }

    #[test]
    fn wrap_keeps_an_empty_row() {
        assert_eq!(Panel::wrap("", 10), [""]);
    }

    #[test]
    fn plain_text_wrapped_row_prints_unwrapped() {
        let text = "a line long enough that the terminal wraps it on its own";
        let rendered = Panel::titled("Error").wrapped(text).render(30);

        assert!(!rendered.contains('│'), "plain mode should not have │");
        assert!(rendered.contains(text), "plain mode prints the whole text");
    }

    #[test]
    fn line_still_truncates_where_wrapped_does_not() {
        let text = "B".repeat(60);
        let p = plain(&Panel::new().line(&text).wrapped(&text).render(40));
        let content: Vec<&str> = p.lines().filter(|l| l.starts_with("│ ")).collect();

        assert_eq!(
            content.len(),
            3,
            "one truncated line, two wrapped lines: {p}"
        );
        assert!(content[0].contains('…'), "line() truncates: {p}");
        assert!(
            !content[1].contains('…') && !content[2].contains('…'),
            "wrapped() does not: {p}"
        );
    }

    #[test]
    fn wrapped_indented_starts_every_line_at_the_indent() {
        let text = "The plan keeps the orders service's data in MongoDB, so order records \
                    sit outside Postgres and outside the joins the other services rely on.";
        for width in [40, 80] {
            let p = plain(&Panel::new().wrapped_indented(6, text).render(width));
            let content = wrapped_content(&p);

            assert!(content.len() > 1, "text should take several lines: {p}");
            for line in p.lines() {
                assert_eq!(
                    line.chars().count(),
                    width,
                    "line should be {width} chars: '{line}'"
                );
                assert!(
                    !line.contains('…'),
                    "wrapped text is never truncated: '{line}'"
                );
            }
            for line in &content {
                assert!(
                    line.starts_with("      ") && !line.starts_with("       "),
                    "every line starts six columns in: '{line}'"
                );
            }
            let words: Vec<&str> = content.iter().map(|line| line.trim_start()).collect();
            assert_eq!(words.join(" "), text);
        }
    }

    #[test]
    fn wrapped_indent_as_wide_as_the_box_still_leaves_a_column() {
        let p = plain(&Panel::new().wrapped_indented(100, "abc").render(40));

        // 36 columns inside the borders: a 35-column indent and one for the text.
        let indent = " ".repeat(35);
        assert_eq!(
            wrapped_content(&p),
            [
                format!("{indent}a"),
                format!("{indent}b"),
                format!("{indent}c")
            ]
        );
        for line in p.lines() {
            assert_eq!(
                line.chars().count(),
                40,
                "line should be 40 chars: '{line}'"
            );
        }
    }

    #[test]
    fn plain_text_wrapped_indented_row_keeps_its_indent() {
        let text = "a line long enough that the terminal wraps it on its own";
        let rendered = Panel::new().wrapped_indented(6, text).render(30);

        assert_eq!(rendered, format!("      {text}\n"));
    }
}
