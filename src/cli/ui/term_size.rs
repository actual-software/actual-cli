//! Central terminal-size resolver.
//!
//! Replaces the scattered `console::Term::stdout/stderr().size_checked()` call
//! sites with a single, consistent helper backed by crossterm.

use std::io;

/// Query the current terminal width in columns.
///
/// Falls back to 80 if the terminal size cannot be determined (non-TTY,
/// piped, CI, etc.). Does NOT apply any maximum cap — callers are responsible
/// for capping to their own layout constraints.
pub fn terminal_width() -> usize {
    terminal_size().1 as usize
}

/// Normalize a crossterm `(cols, rows)` result into `(rows, cols)`, falling
/// back to `(24, 80)` on error.
fn normalize_size(raw: Result<(u16, u16), io::Error>) -> (u16, u16) {
    match raw {
        Ok((cols, rows)) => (rows, cols),
        Err(_) => (24, 80),
    }
}

/// Query the current terminal size as (rows, cols).
///
/// Falls back to (24, 80) if the size cannot be determined.
pub fn terminal_size() -> (u16, u16) {
    normalize_size(crossterm::terminal::size())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_size_swaps_cols_rows_on_success() {
        // crossterm returns (cols, rows); normalize_size must return (rows, cols).
        let ok: Result<(u16, u16), io::Error> = Ok((80, 24));
        assert_eq!(normalize_size(ok), (24, 80));

        let ok2: Result<(u16, u16), io::Error> = Ok((120, 40));
        assert_eq!(normalize_size(ok2), (40, 120));
    }

    #[test]
    fn normalize_size_keeps_narrow_and_wide_widths() {
        // No minimum or maximum: a 1- or 39-column terminal reports exactly that.
        for cols in [1, 39, 200] {
            assert_eq!(normalize_size(Ok((cols, 30))), (30, cols));
        }
    }

    #[test]
    fn normalize_size_returns_fallback_on_error() {
        let err: Result<(u16, u16), io::Error> = Err(io::Error::other("no tty"));
        assert_eq!(normalize_size(err), (24, 80));
    }
}
