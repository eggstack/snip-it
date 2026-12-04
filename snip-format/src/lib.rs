//! The snip-it snippet record and its TOML dialect: types and validation only.
//!
//! This crate exists so more than one program can share one definition of a
//! snippet. It deliberately owns nothing else:
//!
//! - no file I/O and no atomic writes;
//! - no TOML parser dependency, so it cannot force a TOML major on a consumer;
//! - no ID repair, no library registry, no backups, no transaction gate.
//!
//! A consumer parses and serialises with its own `toml` version. The contract
//! between consumers is a semantic round trip, not byte-identical output.
//!
//! The record is pet-compatible: the container is `[[snippets]]` (also accepted
//! as `[[Snippets]]`), the description, command, output and tag fields accept
//! their pet spellings, and an unknown key is ignored rather than fatal.
//!
//! # Minimum supported Rust version
//!
//! `rust-version = "1.89"` and `edition = "2021"`, both deliberately lower than
//! the snip-it workspace's own 1.94 / edition-2024 policy. A consumer outside
//! this workspace builds on 1.89; do not raise either value without checking it.

use serde::{Deserialize, Serialize};
use std::fmt;

/// Container for a collection of snippets.
///
/// Wraps a list of [`Snippet`] items and optional folder structure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Snippets {
    // `snippets` is pet's canonical table name. Keep `Snippets` as an alias so
    // existing snp libraries and premade collections continue to load.
    #[serde(rename = "snippets", alias = "Snippets", default)]
    pub snippets: Vec<Snippet>,
    #[serde(default = "Vec::new", skip_serializing_if = "Vec::is_empty")]
    pub folders: Vec<String>,
}

/// Individual snippet with metadata.
///
/// A snippet contains a command to execute along with optional description,
/// tags, and sync-related fields. The command may include variables using
/// `<name>` or `<name=default>` syntax; this crate stores them verbatim and
/// never expands them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Snippet {
    #[serde(rename = "id", alias = "Id", alias = "ID", default)]
    pub id: String,
    #[serde(alias = "Description", alias = "name", default)]
    pub description: String,
    #[serde(rename = "output", alias = "Output", default)]
    pub output: String,
    #[serde(
        rename = "tag",
        alias = "Tag",
        alias = "Tags",
        alias = "tags",
        default,
        skip_serializing_if = "Vec::is_empty"
    )]
    pub tags: Vec<String>,
    #[serde(alias = "Command", alias = "cmd", default)]
    pub command: String,
    #[serde(default = "Vec::new", skip_serializing_if = "Vec::is_empty")]
    pub folders: Vec<String>,
    #[serde(default)]
    pub favorite: bool,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default)]
    pub device_id: String,
    #[serde(default)]
    pub deleted: bool,
}

/// Why a snippet could not be constructed.
///
/// The variants carry no payload: each names one rejected field, and
/// [`Self::title`] and [`Self::detail`] carry the wording a caller's own error
/// type should render, so a user-visible message does not depend on which crate
/// raised it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnippetError {
    /// The command was empty or whitespace only.
    EmptyCommand,
    /// The description was empty or whitespace only.
    EmptyDescription,
}

impl SnippetError {
    /// The short message a caller renders as the error's title.
    pub fn title(self) -> &'static str {
        match self {
            Self::EmptyCommand => "Empty command",
            Self::EmptyDescription => "Empty description",
        }
    }

    /// The explanatory sentence a caller renders beside the title.
    pub fn detail(self) -> &'static str {
        match self {
            Self::EmptyCommand => "Snippet command cannot be empty",
            Self::EmptyDescription => "Snippet description cannot be empty",
        }
    }
}

impl fmt::Display for SnippetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.title(), self.detail())
    }
}

impl std::error::Error for SnippetError {}

impl Snippet {
    /// Creates a new snippet with the given description, command, and tags.
    ///
    /// Returns an error if the command or description is empty or whitespace.
    /// The new record has an empty `id`, which the store assigns: this crate
    /// never mints an identity, because id policy belongs to the store.
    pub fn new(
        description: String,
        command: String,
        tags: Vec<String>,
    ) -> Result<Self, SnippetError> {
        if command.trim().is_empty() {
            return Err(SnippetError::EmptyCommand);
        }
        if description.trim().is_empty() {
            return Err(SnippetError::EmptyDescription);
        }
        let now = unix_now();
        Ok(Self {
            id: String::new(),
            description,
            command,
            tags,
            output: String::new(),
            folders: Vec::new(),
            favorite: false,
            created_at: now,
            updated_at: now,
            device_id: String::new(),
            deleted: false,
        })
    }
}

/// Seconds since the Unix epoch, or zero if the clock predates it.
///
/// A pre-epoch clock is not an error here: a timestamp is metadata, and a
/// snippet with a zero timestamp still loads.
fn unix_now() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(elapsed) => elapsed.as_secs() as i64,
        Err(_) => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PET_FILE: &str = r#"
[[snippets]]
description = "Show listening ports"
command = "lsof -iTCP -sTCP:LISTEN"
tag = ["network"]
output = ""
"#;

    #[test]
    fn a_pet_file_loads() {
        let parsed: Snippets = toml::from_str(PET_FILE).expect("pet file parses");
        assert_eq!(parsed.snippets.len(), 1);
        assert_eq!(parsed.snippets[0].description, "Show listening ports");
        assert_eq!(parsed.snippets[0].command, "lsof -iTCP -sTCP:LISTEN");
        assert_eq!(parsed.snippets[0].tags, vec!["network".to_string()]);
        assert_eq!(parsed.snippets[0].output, "");
    }

    #[test]
    fn capitalised_container_and_fields_load() {
        let parsed: Snippets = toml::from_str(
            r#"
[[Snippets]]
Description = "Capitalised"
Command = "echo hi"
Tag = ["t"]
Output = "note"
"#,
        )
        .expect("capitalised spellings parse");
        assert_eq!(parsed.snippets[0].description, "Capitalised");
        assert_eq!(parsed.snippets[0].command, "echo hi");
        assert_eq!(parsed.snippets[0].tags, vec!["t".to_string()]);
        assert_eq!(parsed.snippets[0].output, "note");
    }

    #[test]
    fn lowercase_field_aliases_load() {
        let parsed: Snippets = toml::from_str(
            r#"
[[snippets]]
name = "Aliased"
cmd = "echo hi"
tags = ["a", "b"]
"#,
        )
        .expect("lowercase aliases parse");
        assert_eq!(parsed.snippets[0].description, "Aliased");
        assert_eq!(parsed.snippets[0].command, "echo hi");
        assert_eq!(
            parsed.snippets[0].tags,
            vec!["a".to_string(), "b".to_string()]
        );
    }

    #[test]
    fn unknown_keys_are_ignored_rather_than_fatal() {
        let parsed: Snippets = toml::from_str(
            r#"
mystery_top_level = 1

[[snippets]]
description = "Has extras"
command = "echo hi"
mystery_field = "ignored"
"#,
        )
        .expect("unknown keys do not fail the load");
        assert_eq!(parsed.snippets.len(), 1);
        assert_eq!(parsed.snippets[0].command, "echo hi");
    }

    #[test]
    fn a_record_with_only_a_description_and_command_loads() {
        let parsed: Snippets = toml::from_str(
            r#"[[snippets]]
description = "minimal"
command = "echo hi"
"#,
        )
        .expect("minimal record parses");
        let record = &parsed.snippets[0];
        assert_eq!(record.id, "");
        assert!(record.tags.is_empty());
        assert!(record.folders.is_empty());
        assert!(!record.favorite);
        assert!(!record.deleted);
        assert_eq!(record.created_at, 0);
        assert_eq!(record.updated_at, 0);
    }

    #[test]
    fn tag_is_the_serialisation_key() {
        let snippets = Snippets {
            snippets: vec![Snippet {
                description: "d".to_string(),
                command: "c".to_string(),
                tags: vec!["one".to_string(), "two".to_string()],
                ..Snippet::default()
            }],
            folders: Vec::new(),
        };
        let text = toml::to_string(&snippets).expect("serialises");
        assert!(
            text.contains("tag = ["),
            "expected the singular tag key, got: {text}"
        );
        assert!(
            !text.contains("tags = ["),
            "plural key must not be written: {text}"
        );
        assert!(
            !text.contains("folders = ["),
            "an empty folders list is omitted: {text}"
        );
    }

    #[test]
    fn every_field_survives_a_round_trip() {
        let original = Snippets {
            snippets: vec![Snippet {
                id: "legacy-0123456789abcdef".to_string(),
                description: "round trip".to_string(),
                output: "local note".to_string(),
                tags: vec!["a".to_string(), "b".to_string()],
                command: "Review <path=src> for defects".to_string(),
                folders: vec!["work".to_string()],
                favorite: true,
                created_at: 1_700_000_000,
                updated_at: 1_700_000_100,
                device_id: "device-alpha".to_string(),
                deleted: true,
            }],
            folders: vec!["work".to_string()],
        };
        let text = toml::to_string_pretty(&original).expect("serialises");
        let parsed: Snippets = toml::from_str(&text).expect("re-parses");
        assert_eq!(parsed, original);
    }

    #[test]
    fn a_file_mixing_container_spellings_is_rejected() {
        let mixed = r#"[[Snippets]]
description = "one"
command = "a"

[[snippets]]
description = "two"
command = "b"
"#;
        assert!(
            toml::from_str::<Snippets>(mixed).is_err(),
            "one container spelling per file; mixing them must not silently parse"
        );
    }

    #[test]
    fn new_rejects_a_whitespace_command() {
        let error = Snippet::new("desc".to_string(), "  ".to_string(), Vec::new())
            .expect_err("whitespace command is refused");
        assert_eq!(error, SnippetError::EmptyCommand);
        assert!(error.to_string().contains("Empty command"));
    }

    #[test]
    fn new_rejects_a_whitespace_description() {
        let error = Snippet::new("  ".to_string(), "echo hi".to_string(), Vec::new())
            .expect_err("whitespace description is refused");
        assert_eq!(error, SnippetError::EmptyDescription);
        assert!(error.to_string().contains("Empty description"));
    }

    #[test]
    fn new_stamps_timestamps_and_leaves_the_id_empty() {
        let snippet = Snippet::new(
            "desc".to_string(),
            "echo hi".to_string(),
            vec!["t".to_string()],
        )
        .expect("valid construction");
        assert_eq!(snippet.id, "");
        assert_eq!(snippet.description, "desc");
        assert_eq!(snippet.command, "echo hi");
        assert_eq!(snippet.tags, vec!["t".to_string()]);
        assert!(snippet.created_at > 0);
        assert_eq!(snippet.created_at, snippet.updated_at);
        assert!(!snippet.deleted);
        assert!(!snippet.favorite);
    }
}
