//! The public keys committed in `release-keys/`, built into the tool so it
//! checks every signature against exactly what the repository publishes.
//! Each product has its own keys: actual-cli's in `release-keys/`, the
//! plugin's in `release-keys/plugin/`.

use anyhow::{Context, Result};

use crate::minisign::{PublicKey, TrustedKey};
use crate::release::Product;

const CLI: [(&str, &str); 2] = [
    (
        "release-keys/primary.pub",
        include_str!("../../../release-keys/primary.pub"),
    ),
    (
        "release-keys/spare.pub",
        include_str!("../../../release-keys/spare.pub"),
    ),
];

const PLUGIN: [(&str, &str); 2] = [
    (
        "release-keys/plugin/primary.pub",
        include_str!("../../../release-keys/plugin/primary.pub"),
    ),
    (
        "release-keys/plugin/spare.pub",
        include_str!("../../../release-keys/plugin/spare.pub"),
    ),
];

fn files(product: Product) -> &'static [(&'static str, &'static str)] {
    match product {
        Product::Cli => &CLI,
        Product::Plugin => &PLUGIN,
    }
}

/// The keys a signature for `product` must verify against, named "primary" and "spare".
pub fn committed(product: Product) -> Result<Vec<TrustedKey>> {
    parse_all(files(product))
}

fn parse_all(files: &[(&str, &str)]) -> Result<Vec<TrustedKey>> {
    files
        .iter()
        .map(|(path, text)| {
            let name = path.rsplit('/').next().unwrap_or(path).trim_end_matches(".pub");
            let key = PublicKey::parse(text).with_context(|| {
                format!("{path} can't be used (the one-time setup of the signing keys, in the team's internal docs, writes it)")
            })?;
            Ok(TrustedKey {
                name: name.to_owned(),
                key,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_placeholder_key_names_the_file_and_the_setup() {
        let err = parse_all(&[(
            "release-keys/plugin/primary.pub",
            "untrusted comment: placeholder\n",
        )])
        .unwrap_err();
        let text = format!("{err:#}");
        assert!(
            text.contains("release-keys/plugin/primary.pub")
                && text.contains(
                    "the one-time setup of the signing keys, in the team's internal docs"
                ),
            "{text}"
        );
    }

    #[test]
    fn real_keys_parse_in_order() {
        let primary = PublicKey {
            key_id: [1; 8],
            key: [2; 32],
        };
        let spare = PublicKey {
            key_id: [3; 8],
            key: [4; 32],
        };
        let files = [
            ("release-keys/primary.pub", primary.to_file_contents()),
            ("release-keys/spare.pub", spare.to_file_contents()),
        ];
        let borrowed: Vec<(&str, &str)> = files.iter().map(|(n, t)| (*n, t.as_str())).collect();
        let keys = parse_all(&borrowed).unwrap();
        assert_eq!(keys[0].name, "primary");
        assert_eq!(keys[0].key, primary);
        assert_eq!(keys[1].key, spare);
    }

    #[test]
    fn the_committed_files_are_placeholders_or_real_keys() {
        for (path, text) in CLI.iter().chain(&PLUGIN) {
            let first = text.lines().next().unwrap_or_default();
            assert!(first.starts_with("untrusted comment:"), "{path}");
            if text.lines().count() > 1 {
                PublicKey::parse(text).unwrap();
            }
        }
    }

    /// A plugin signature must never pass as a CLI one, or the reverse: the
    /// two products read different files, and no key is in both.
    #[test]
    fn each_product_trusts_only_its_own_keys() {
        let paths = |p| files(p).iter().map(|(path, _)| *path).collect::<Vec<_>>();
        assert_eq!(
            paths(Product::Cli),
            ["release-keys/primary.pub", "release-keys/spare.pub"]
        );
        assert_eq!(
            paths(Product::Plugin),
            [
                "release-keys/plugin/primary.pub",
                "release-keys/plugin/spare.pub"
            ]
        );
        let cli: Vec<PublicKey> = CLI
            .iter()
            .filter_map(|(_, t)| PublicKey::parse(t).ok())
            .collect();
        for (path, text) in PLUGIN {
            if let Ok(key) = PublicKey::parse(text) {
                assert!(
                    cli.iter()
                        .all(|c| c.key != key.key && c.key_id != key.key_id),
                    "{path} repeats a CLI key"
                );
            }
        }
    }
}
