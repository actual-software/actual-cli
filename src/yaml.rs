//! YAML reading and writing, with the parser options kept in one place.

use serde::de::DeserializeOwned;
use serde::Serialize;

/// Parses YAML the CLI wrote itself: its config file, stored credentials and
/// caches.
///
/// The parse budget is off because the analysis and tailoring cache files are
/// each allowed up to
/// [`CACHE_MAX_SIZE_BYTES`](crate::config::types::CACHE_MAX_SIZE_BYTES)
/// serialized, which can pass serde-saphyr's default node and event limits.
/// Snippets are off because these files hold tokens and API keys, and a
/// snippet quotes the lines around an error into its message. Non-finite
/// floats parse as written instead of failing the whole document.
pub(crate) fn from_str<T: DeserializeOwned>(input: &str) -> Result<T, serde_saphyr::Error> {
    serde_saphyr::from_str_with_options(
        input,
        serde_saphyr::options! {
            budget: None,
            with_snippet: false,
            non_finite_float_policy: serde_saphyr::NonFiniteFloatPolicy::PassThrough,
        },
    )
}

/// Serializes a value as YAML, keeping every scalar on its key's line.
///
/// Block scalars are off because `actual config show` redacts secrets line by
/// line, and a long API key written as a folded block would carry its value
/// onto the next line, past the redaction.
pub(crate) fn to_string<T: Serialize>(value: &T) -> Result<String, serde_saphyr::SerializeError> {
    serde_saphyr::to_string_with_options(
        value,
        serde_saphyr::ser_options! {
            prefer_block_scalars: false,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// More nodes than serde-saphyr's default budget allows (250,000).
    fn over_default_budget() -> String {
        to_string(&vec![0u8; 300_000]).expect("serialize")
    }

    #[test]
    fn test_own_files_parse_past_the_default_budget() {
        let parsed: Vec<u8> = from_str(&over_default_budget()).expect("no budget on own files");
        assert_eq!(parsed.len(), 300_000);
    }

    #[test]
    fn test_errors_do_not_quote_neighbouring_lines() {
        let yaml = "access_token: secret-access-value\norganization_id: [1, 2]\n";
        let own = from_str::<crate::auth::store::StoredCredentials>(yaml).unwrap_err();
        let err = own.to_string();
        assert!(
            !err.contains("secret-access-value"),
            "error quotes a secret: {err}"
        );
    }

    #[test]
    fn test_non_finite_floats_reach_json_values_as_null() {
        let value: serde_json::Value = from_str("a: .nan\nb: .inf\nc: 1.5\n").expect("parse");
        assert_eq!(value, serde_json::json!({ "a": null, "b": null, "c": 1.5 }));
    }

    #[test]
    fn test_scalars_stay_on_one_line() {
        let long = "x".repeat(300);
        let value =
            std::collections::BTreeMap::from([("long", long.as_str()), ("multi", "a\nb\n")]);
        let yaml = to_string(&value).expect("serialize");
        assert_eq!(yaml.lines().count(), 2, "got:\n{yaml}");
        let back: std::collections::BTreeMap<String, String> = from_str(&yaml).expect("parse");
        assert_eq!(back["long"], long);
        assert_eq!(back["multi"], "a\nb\n");
    }

    #[test]
    fn test_round_trip() {
        let value = std::collections::BTreeMap::from([("key", vec!["a", "b: c"])]);
        let yaml = to_string(&value).expect("serialize");
        let back: std::collections::BTreeMap<String, Vec<String>> = from_str(&yaml).expect("parse");
        assert_eq!(back["key"], ["a", "b: c"]);
    }
}
