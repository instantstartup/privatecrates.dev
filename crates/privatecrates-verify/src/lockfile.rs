//! Checks what a build took from the registry: every package a Cargo.lock has from it must be in the storage
//! repository's index with the same checksum (SPEC §10.3). The history check reads only the storage repository, so it
//! cannot see a version the service hands to a build without writing it there; this check can.

use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
};

use privatecrates_common::{audience, index::IndexFile, name::CrateName, storage::index_path};
use serde::Deserialize;

use crate::{Finding, Severity};

#[derive(Debug, thiserror::Error)]
pub enum LockfileError {
    /// The file's text is left out: a Cargo.lock names private crates.
    #[error("{path} is not a valid Cargo.lock; give --lockfile the Cargo.lock your build used")]
    Invalid { path: String },
    /// Holds the cause's text rather than a `source()`, so `{e}` prints the whole error, as the CLI's other errors do.
    #[error("could not read {path}: {reason}")]
    Read { path: String, reason: String },
}

/// Checks each Cargo.lock in `lockfiles` against the index in `clone`, a checkout of the storage repository, read at
/// its working tree. It needs no network and keeps no state.
pub fn verify_lockfiles(
    clone: &Path,
    lockfiles: &[PathBuf],
    registry: &str,
) -> Result<Vec<Finding>, LockfileError> {
    let read_index = |path: &str| match std::fs::read(clone.join(path)) {
        Ok(content) => Ok(Some(content)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    };
    let mut findings = Vec::new();
    for lockfile in lockfiles {
        let path = lockfile.display().to_string();
        let text = std::fs::read_to_string(lockfile).map_err(|e| LockfileError::Read {
            path: path.clone(),
            reason: e.to_string(),
        })?;
        findings.extend(check_lockfile(&path, &text, registry, read_index)?);
    }
    Ok(findings)
}

#[derive(Deserialize)]
struct Lock {
    #[serde(default)]
    package: Vec<Package>,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    version: String,
    source: Option<String>,
    checksum: Option<String>,
}

/// What the storage repository's index holds for one version.
enum Indexed {
    Checksum(String),
    Missing,
    Unreadable(std::io::Error),
    Invalid,
}

/// The findings for one Cargo.lock, `lockfile` its text and `path_label` how findings name it. `registry` is the
/// registry's base URL; only packages whose `source` is its sparse index are checked. `index` answers an index path,
/// such as `index/st/or/story_engine`, with that file's content in the storage repository, `None` when it has none.
pub fn check_lockfile(
    path_label: &str,
    lockfile: &str,
    registry: &str,
    index: impl Fn(&str) -> std::io::Result<Option<Vec<u8>>>,
) -> Result<Vec<Finding>, LockfileError> {
    let lock: Lock = toml::from_str(lockfile).map_err(|_| LockfileError::Invalid {
        path: path_label.to_owned(),
    })?;
    let source = audience::index_url(registry);
    // `index_url` trims a trailing slash itself; the messages name the registry the same way.
    let shown = registry.trim_end_matches('/');
    let mut findings = Vec::new();
    let mut checked = false;
    for package in lock
        .package
        .iter()
        .filter(|p| p.source.as_deref() == Some(source.as_str()))
    {
        checked = true;
        let message = match (&package.checksum, indexed(package, &index)) {
            (None, _) => "Cargo.lock has no checksum for it".to_owned(),
            (Some(lock), Indexed::Checksum(index)) if *lock == index => continue,
            (Some(lock), Indexed::Checksum(index)) => format!(
                "Cargo.lock's checksum {lock} differs from the storage repository's index ({index})"
            ),
            (Some(_), Indexed::Missing) => format!(
                "Cargo.lock ({path_label}) has it from {shown}, but the storage repository's index does not"
            ),
            (Some(_), Indexed::Unreadable(e)) => {
                format!("the storage repository's index file for it could not be read: {e}")
            }
            (Some(_), Indexed::Invalid) => {
                "the storage repository's index file for it is not valid".to_owned()
            }
        };
        findings.push(Finding {
            severity: Severity::Error,
            subject: format!("{} {}", package.name, package.version),
            message,
        });
    }
    if !checked {
        findings.push(Finding {
            severity: Severity::Warning,
            subject: path_label.to_owned(),
            message: format!("no package in {path_label} comes from {shown}"),
        });
    }
    Ok(findings)
}

fn indexed(
    package: &Package,
    index: &impl Fn(&str) -> std::io::Result<Option<Vec<u8>>>,
) -> Indexed {
    // A name that is not a crate name was never published, and its index path could lead out of the index.
    if CrateName::parse(&package.name).is_err() {
        return Indexed::Missing;
    }
    let content = match index(&index_path(&package.name)) {
        Ok(Some(content)) => content,
        Ok(None) => return Indexed::Missing,
        Err(e) => return Indexed::Unreadable(e),
    };
    let Some(file) = std::str::from_utf8(&content)
        .ok()
        .and_then(|text| IndexFile::parse(text).ok())
    else {
        return Indexed::Invalid;
    };
    let field = |line: &serde_json::Value, key: &str| line.get(key)?.as_str().map(str::to_owned);
    let Some(line) = file.lines().iter().find(|line| {
        field(line, "name").as_deref() == Some(package.name.as_str())
            && field(line, "vers").as_deref() == Some(package.version.as_str())
    }) else {
        return Indexed::Missing;
    };
    match field(line, "cksum") {
        Some(cksum) => Indexed::Checksum(cksum),
        None => Indexed::Invalid,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    const REGISTRY: &str = "https://acme.privatecrates.dev";
    const SOURCE: &str = "sparse+https://acme.privatecrates.dev/index/";
    const CRATES_IO: &str = "registry+https://github.com/rust-lang/crates.io-index";
    const MISSING: &str =
        "has it from https://acme.privatecrates.dev, but the storage repository's index does not";

    fn line(name: &str, version: &str, cksum: &str, yanked: bool) -> String {
        format!(
            r#"{{"name":"{name}","vers":"{version}","deps":[],"cksum":"{cksum}","features":{{}},"yanked":{yanked},"links":null}}"#
        )
    }

    /// `story_engine` 0.1.0 and a yanked 0.2.0.
    fn index() -> BTreeMap<String, Vec<u8>> {
        let text = format!(
            "{}\n{}\n",
            line("story_engine", "0.1.0", "aa", false),
            line("story_engine", "0.2.0", "bb", true)
        );
        BTreeMap::from([(index_path("story_engine"), text.into_bytes())])
    }

    /// A Cargo.lock of `(name, version, source, checksum)`.
    fn lock(packages: &[(&str, &str, Option<&str>, Option<&str>)]) -> String {
        let mut text = "version = 4\n".to_owned();
        for (name, version, source, checksum) in packages {
            text += &format!("\n[[package]]\nname = \"{name}\"\nversion = \"{version}\"\n");
            if let Some(source) = source {
                text += &format!("source = \"{source}\"\n");
            }
            if let Some(checksum) = checksum {
                text += &format!("checksum = \"{checksum}\"\n");
            }
        }
        text
    }

    fn check(
        lockfile: &str,
        registry: &str,
        index: &BTreeMap<String, Vec<u8>>,
    ) -> Result<Vec<String>, LockfileError> {
        let findings = check_lockfile("Cargo.lock", lockfile, registry, |path| {
            Ok(index.get(path).cloned())
        })?;
        Ok(findings
            .iter()
            .map(|f| format!("{:?} {}: {}", f.severity, f.subject, f.message))
            .collect())
    }

    #[test]
    fn each_registry_package_must_be_in_the_index_with_its_checksum() {
        let ours = Some(SOURCE);
        let cases: &[(&str, &str, String, &[&str])] = &[
            (
                "all match, a yanked line included",
                REGISTRY,
                lock(&[
                    ("story_engine", "0.1.0", ours, Some("aa")),
                    ("story_engine", "0.2.0", ours, Some("bb")),
                ]),
                &[],
            ),
            (
                "a registry given with a trailing slash",
                "https://acme.privatecrates.dev/",
                lock(&[("story_engine", "0.1.0", ours, Some("aa"))]),
                &[],
            ),
            (
                "other sources are skipped",
                REGISTRY,
                lock(&[
                    ("story_engine", "0.1.0", ours, Some("aa")),
                    ("serde", "1.0.0", Some(CRATES_IO), Some("ff")),
                    (
                        "tale",
                        "9.0.0",
                        Some("sparse+https://other.privatecrates.dev/index/"),
                        Some("ff"),
                    ),
                    (
                        "plot",
                        "0.1.0",
                        Some("git+https://github.com/acme/plot#abc"),
                        None,
                    ),
                    ("app", "0.1.0", None, None),
                ]),
                &[],
            ),
            (
                "a version missing from the index",
                REGISTRY,
                lock(&[("story_engine", "0.3.0", ours, Some("cc"))]),
                &[
                    "Error story_engine 0.3.0: Cargo.lock (Cargo.lock) has it from https://acme.privatecrates.dev, but the storage repository's index does not",
                ],
            ),
            (
                "a checksum that differs",
                REGISTRY,
                lock(&[("story_engine", "0.1.0", ours, Some("cc"))]),
                &[
                    "Error story_engine 0.1.0: Cargo.lock's checksum cc differs from the storage repository's index (aa)",
                ],
            ),
            (
                "no checksum in Cargo.lock",
                REGISTRY,
                lock(&[("story_engine", "0.1.0", ours, None)]),
                &["Error story_engine 0.1.0: Cargo.lock has no checksum for it"],
            ),
            (
                "no package from the registry",
                REGISTRY,
                lock(&[("serde", "1.0.0", Some(CRATES_IO), Some("ff"))]),
                &[
                    "Warning Cargo.lock: no package in Cargo.lock comes from https://acme.privatecrates.dev",
                ],
            ),
        ];
        for (case, registry, lockfile, expected) in cases {
            assert_eq!(
                &check(lockfile, registry, &index()).unwrap(),
                expected,
                "{case}"
            );
        }
    }

    #[test]
    fn a_crate_without_an_index_file_or_a_name_that_cannot_be_published_is_missing() {
        for name in ["tale", "../../escape", "std"] {
            let lockfile = lock(&[(name, "0.1.0", Some(SOURCE), Some("aa"))]);
            let findings = check(&lockfile, REGISTRY, &index()).unwrap();
            assert_eq!(findings.len(), 1, "{name}: {findings:?}");
            assert!(findings[0].ends_with(MISSING), "{name}: {findings:?}");
        }
    }

    #[test]
    fn an_index_file_that_is_not_valid_or_cannot_be_read_is_an_error() {
        let lockfile = lock(&[("story_engine", "0.1.0", Some(SOURCE), Some("aa"))]);
        let path = index_path("story_engine");
        let invalid =
            "Error story_engine 0.1.0: the storage repository's index file for it is not valid";
        for content in [
            b"not json\n".to_vec(),
            vec![0xff, b'\n'],
            b"{\"name\":\"story_engine\",\"vers\":\"0.1.0\"}\n".to_vec(),
        ] {
            let index = BTreeMap::from([(path.clone(), content)]);
            assert_eq!(check(&lockfile, REGISTRY, &index).unwrap(), [invalid]);
        }
        let findings = check_lockfile("Cargo.lock", &lockfile, REGISTRY, |_| {
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        })
        .unwrap();
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].severity, Severity::Error);
        assert!(
            findings[0]
                .message
                .starts_with("the storage repository's index file for it could not be read: "),
            "{findings:?}"
        );
    }

    #[test]
    fn a_lockfile_that_does_not_parse_is_refused_without_quoting_it() {
        let err = check("[[package]]\nname = \"secret_crate\"\n", REGISTRY, &index()).unwrap_err();
        assert!(matches!(&err, LockfileError::Invalid { path } if path == "Cargo.lock"));
        assert!(!err.to_string().contains("secret_crate"), "{err}");
        assert!(check("not toml [", REGISTRY, &index()).is_err());
    }
}
