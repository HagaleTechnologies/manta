//! MAN-646: the one place manta's software identity string is built.
//!
//! Two forms, one version source (`CARGO_PKG_VERSION`, the workspace
//! version -- the build SHA stays in `manta --version` and the JSON
//! `decoderVersion`):
//!
//! - [`token`] -- `manta-<version>`, a single space-free word. It is token
//!   index 2 of greeting line 2 (`CW Skimmer manta-<version> is operated
//!   by ...`), which RBN Aggregator 6.7 forwards to RBN as the node's
//!   skimmer software (docs/DECISIONS/2026-12-18-man646-rbn-node-list-software-name.md).
//! - [`name_and_version`] -- `manta <version>`, the human-readable form that
//!   `sh/version` answers and PSK Reporter receives as its software string.

/// The workspace version this server was compiled as.
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// `manta-<version>`: the single-token form carried in the greeting banner.
pub fn token() -> String {
    format!("manta-{VERSION}")
}

/// `manta <version>`: the form `sh/version` and PSK Reporter report.
pub fn name_and_version() -> String {
    format!("manta {VERSION}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_is_manta_hyphen_workspace_version_with_no_whitespace() {
        assert_eq!(token(), format!("manta-{}", env!("CARGO_PKG_VERSION")));
        assert!(!token().contains(char::is_whitespace), "{}", token());
    }

    #[test]
    fn name_and_version_is_manta_space_workspace_version() {
        assert_eq!(
            name_and_version(),
            format!("manta {}", env!("CARGO_PKG_VERSION"))
        );
    }

    #[test]
    fn both_forms_carry_the_same_version() {
        assert_eq!(
            token().strip_prefix("manta-"),
            name_and_version().strip_prefix("manta ")
        );
    }
}
