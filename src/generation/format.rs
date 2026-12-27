use serde::{Deserialize, Serialize};

/// The filename (basename only) for the Cursor rules output file.
pub const CURSOR_RULES_FILENAME: &str = "actual-policies.mdc";

/// The parent directory path (relative to project root) where Cursor rules live.
pub const CURSOR_RULES_DIR: &str = ".cursor/rules";

/// The full relative path for the Cursor rules output file.
pub const CURSOR_RULES_PATH: &str = ".cursor/rules/actual-policies.mdc";

/// Legacy context file inspected by status.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OutputFormat {
    /// Inspect `CLAUDE.md` (default).
    #[default]
    ClaudeMd,
    /// Inspect `AGENTS.md` (for Codex CLI and other tools that read AGENTS.md).
    AgentsMd,
    /// Inspect `.cursor/rules/actual-policies.mdc` (for Cursor IDE).
    ///
    /// The file uses YAML frontmatter (`alwaysApply: true`) followed by
    /// markdown content inside the standard managed-section markers.
    CursorRules,
}

impl OutputFormat {
    /// The filename (basename) for this format.
    ///
    /// For `CursorRules` this returns the full relative path
    /// `.cursor/rules/actual-policies.mdc` so callers that compare against the
    /// path suffix work correctly.
    pub fn filename(&self) -> &str {
        match self {
            OutputFormat::ClaudeMd => "CLAUDE.md",
            OutputFormat::AgentsMd => "AGENTS.md",
            OutputFormat::CursorRules => CURSOR_RULES_PATH,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generation::markers::{END_MARKER, START_MARKER};

    #[test]
    fn test_claude_md_filename() {
        assert_eq!(OutputFormat::ClaudeMd.filename(), "CLAUDE.md");
    }

    #[test]
    fn test_agents_md_filename() {
        assert_eq!(OutputFormat::AgentsMd.filename(), "AGENTS.md");
    }

    #[test]
    fn test_cursor_rules_filename() {
        assert_eq!(
            OutputFormat::CursorRules.filename(),
            ".cursor/rules/actual-policies.mdc"
        );
    }

    #[test]
    fn test_cursor_rules_filename_matches_constant() {
        assert_eq!(OutputFormat::CursorRules.filename(), CURSOR_RULES_PATH);
    }

    #[test]
    fn test_start_marker_constant() {
        assert!(START_MARKER.starts_with("<!--"));
    }

    #[test]
    fn test_end_marker_constant() {
        assert!(END_MARKER.starts_with("<!--"));
    }

    #[test]
    fn test_serde_claude_md_roundtrip() {
        let json = serde_json::to_string(&OutputFormat::ClaudeMd).unwrap();
        assert_eq!(json, "\"claude-md\"");
        let back: OutputFormat = serde_json::from_str(&json).unwrap();
        assert_eq!(back, OutputFormat::ClaudeMd);
    }

    #[test]
    fn test_serde_agents_md_roundtrip() {
        let json = serde_json::to_string(&OutputFormat::AgentsMd).unwrap();
        assert_eq!(json, "\"agents-md\"");
        let back: OutputFormat = serde_json::from_str(&json).unwrap();
        assert_eq!(back, OutputFormat::AgentsMd);
    }

    #[test]
    fn test_serde_cursor_rules_roundtrip() {
        let json = serde_json::to_string(&OutputFormat::CursorRules).unwrap();
        assert_eq!(json, "\"cursor-rules\"");
        let back: OutputFormat = serde_json::from_str(&json).unwrap();
        assert_eq!(back, OutputFormat::CursorRules);
    }

    #[test]
    fn test_default_is_claude_md() {
        assert_eq!(OutputFormat::default(), OutputFormat::ClaudeMd);
    }

    #[test]
    fn test_cursor_rules_path_constant() {
        assert_eq!(CURSOR_RULES_PATH, ".cursor/rules/actual-policies.mdc");
    }

    #[test]
    fn test_cursor_rules_dir_constant() {
        assert_eq!(CURSOR_RULES_DIR, ".cursor/rules");
    }

    #[test]
    fn test_cursor_rules_filename_constant() {
        assert_eq!(CURSOR_RULES_FILENAME, "actual-policies.mdc");
    }
}
