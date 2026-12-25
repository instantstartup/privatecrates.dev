//! `privatecrates.toml`, a registry's settings (SPEC §5), as the service reads them: a file this refuses is one the
//! registry is not served from.

use std::collections::BTreeMap;

use serde::Deserialize;

use crate::{
    slug_is_valid,
    storage::{RepositorySettings, manual_publish_allowed},
    storage_file::{StorageFile, StorageFileError, parse_storage_toml},
};

/// Subdomains of the base domain that are never tenants (docs/website-api.md).
pub const RESERVED_SLUGS: &[&str] = &[
    "www", "dev", "api", "app", "docs", "status", "mail", "admin", "billing", "login", "static",
    "assets",
];

pub fn is_reserved(slug: &str) -> bool {
    RESERVED_SLUGS.contains(&slug)
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub slug: String,
    #[serde(default)]
    pub name_clash: NameClash,
    #[serde(default)]
    pub ci_read: CiRead,
    /// The default for every repository: may its crates also be published from a developer's machine, first
    /// versions included (SPEC §6.4)?
    #[serde(default)]
    pub allow_manual_publish: bool,
    /// Per-repository settings, by repository name (`tools`, or `acme/tools`), overriding the defaults above.
    #[serde(default)]
    pub repositories: BTreeMap<String, RepositorySettings>,
}

impl Settings {
    /// Whether crates in a repository may be published from a developer's machine, by its names (`owner/name`):
    /// its current name first, then the one recorded at its crates' first publish.
    pub fn allows_manual_publish(&self, names: &[&str]) -> bool {
        manual_publish_allowed(self.allow_manual_publish, &self.repositories, names)
    }

    /// Whether any repository may publish from a developer's machine: otherwise there is nothing to look up.
    pub fn any_manual_publish(&self) -> bool {
        self.allow_manual_publish
            || self
                .repositories
                .values()
                .any(|r| r.allow_manual_publish == Some(true))
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum NameClash {
    #[default]
    Refuse,
    Warn,
}

/// What a GitHub Actions workflow may read with a registry token (SPEC §6.4).
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum CiRead {
    /// A crate whose owning repository is the workflow's own, or one the run's actor can read.
    #[default]
    #[serde(rename = "same-access")]
    SameAccess,
    /// Any workflow in the organisation reads every crate: an Actions OIDC token from any of its repositories.
    Organisation,
}

/// Reads `privatecrates.toml`, refusing a file the registry can't be served from.
pub fn parse_settings(content: &[u8]) -> Result<Settings, StorageFileError> {
    let settings: Settings = parse_storage_toml(StorageFile::Settings, content)?;
    if !slug_is_valid(&settings.slug) {
        return Err(StorageFileError::InvalidSettings {
            reason: "slug must be 1 to 63 lowercase letters, digits or hyphens",
        });
    }
    if is_reserved(&settings.slug) {
        return Err(StorageFileError::InvalidSettings {
            reason: "the slug is reserved",
        });
    }
    Ok(settings)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings() {
        let s = parse_settings(b"slug = \"acme\"\n").unwrap();
        assert_eq!(s.name_clash, NameClash::Refuse);
        assert_eq!(s.ci_read, CiRead::SameAccess);
        assert!(!s.allow_manual_publish);
        assert!(
            parse_settings(b"slug = \"acme\"\nallow_manual_publish = true\n")
                .unwrap()
                .allow_manual_publish
        );
        let s = parse_settings(
            b"slug = \"acme\"\n\n[repositories.tools]\nallow_manual_publish = true\n\n\
              [repositories.\"acme/Core\"]\nallow_manual_publish = false\n",
        )
        .unwrap();
        assert!(s.allows_manual_publish(&["acme/tools"]));
        assert!(!s.allows_manual_publish(&["acme/core"]));
        assert!(!s.allows_manual_publish(&["acme/other"]));
        // The current name decides; an earlier one counts only when the current has no setting.
        assert!(!s.allows_manual_publish(&["acme/core", "acme/tools"]));
        assert!(s.allows_manual_publish(&["acme/renamed", "acme/tools"]));
        assert!(s.any_manual_publish());
        let s = parse_settings(
            b"slug = \"acme\"\nallow_manual_publish = true\n[repositories.core]\nallow_manual_publish = false\n",
        )
        .unwrap();
        assert!(s.allows_manual_publish(&["acme/tools"]));
        assert!(!s.allows_manual_publish(&["acme/core"]));
        assert!(parse_settings(b"slug = \"acme\"\n[repositories.core]\nunknown = 1\n").is_err());
        let s = parse_settings(b"slug = \"acme-2\"\nname_clash = \"warn\"\n").unwrap();
        assert_eq!(s.name_clash, NameClash::Warn);
        assert!(parse_settings(b"slug = \"Acme\"").is_err());
        assert!(parse_settings(b"slug = \"a.b\"").is_err());
        assert!(parse_settings(b"slug = \"acme\"\nunknown = 1").is_err());
        assert!(parse_settings(b"slug = \"www\"").is_err());
    }

    #[test]
    fn ci_read_takes_same_access_or_organisation() {
        for (line, read) in [
            ("ci_read = \"same-access\"", Some(CiRead::SameAccess)),
            ("ci_read = \"organisation\"", Some(CiRead::Organisation)),
            ("ci_read = \"sameaccess\"", None),
            ("ci_read = \"same_access\"", None),
        ] {
            let parsed = parse_settings(format!("slug = \"acme\"\n{line}\n").as_bytes());
            assert_eq!(parsed.ok().map(|s| s.ci_read), read, "{line}");
        }
    }

    #[test]
    fn an_invalid_settings_file_is_named_by_its_kind_and_line() {
        for (error, shown) in [
            (
                parse_settings(b"slug = \"sentinel\"\nunknown = \"sentinel\"\n").unwrap_err(),
                "privatecrates.toml is invalid at line 2",
            ),
            (
                parse_settings(b"slug = \"www\"").unwrap_err(),
                "privatecrates.toml is invalid: the slug is reserved",
            ),
        ] {
            assert_eq!(error.to_string(), shown);
            assert!(!format!("{error:?}").contains("sentinel"), "{error:?}");
        }
    }
}
