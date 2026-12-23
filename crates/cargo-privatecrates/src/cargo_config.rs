//! Cargo's configuration as Cargo reads it for a directory
//! (<https://doc.rust-lang.org/cargo/reference/config.html#hierarchical-structure>): the registries in it that use
//! the credential provider.
//!
//! Not read, so a registry configured only there is not found: `CARGO_REGISTRIES_<NAME>_*` environment variables,
//! `--config` arguments, and `registry.global-credential-providers`.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use privatecrates_common::audience;
use toml_edit::{DocumentMut, Value};

use crate::init::is_privatecrates_provider;

/// A registry configured with the credential provider.
#[derive(Debug)]
pub struct Registry {
    pub name: String,
    /// The base URL, e.g. `https://acme.privatecrates.dev`.
    pub base: Option<String>,
    /// The provider command, when it names a path rather than a program on `PATH`.
    pub provider_path: Option<PathBuf>,
    /// The file whose `credential-provider` names the provider.
    pub source: PathBuf,
}

/// The configuration files Cargo reads when run in `dir`, closest first, so in precedence order: `.cargo/config.toml`
/// in `dir` and in each of its ancestors, then `config.toml` in `cargo_home`. A file is listed once, though
/// `cargo_home` may be an ancestor's `.cargo`. Where a directory holds both the legacy `config` and `config.toml`,
/// Cargo reads `config`, and so does this.
pub fn config_files(dir: &Path, cargo_home: Option<&Path>) -> Vec<PathBuf> {
    let dirs = dir
        .ancestors()
        .map(|d| d.join(".cargo"))
        .chain(cargo_home.map(Path::to_path_buf));
    let mut files: Vec<PathBuf> = Vec::new();
    for dir in dirs {
        let file = ["config", "config.toml"]
            .into_iter()
            .map(|name| dir.join(name))
            .find(|p| p.is_file());
        if let Some(file) = file
            && !files.contains(&file)
        {
            files.push(file);
        }
    }
    files
}

/// A registry's keys, each as the closest file setting it gives it.
#[derive(Default)]
struct Merged {
    index: Option<String>,
    provider: Option<(Value, PathBuf)>,
}

/// The registries that use the credential provider, from `files` in precedence order (as [`config_files`] gives
/// them): each key of a registry is taken from the first file that sets it, as Cargo merges them. An unreadable or
/// invalid file is an error naming it.
pub fn read_configs(files: &[PathBuf]) -> Result<Vec<Registry>, String> {
    let mut merged: BTreeMap<String, Merged> = BTreeMap::new();
    for path in files {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let doc: DocumentMut = text
            .parse()
            .map_err(|e| format!("{} is not valid TOML: {e}", path.display()))?;
        let Some(registries) = doc.get("registries").and_then(|r| r.as_table_like()) else {
            continue;
        };
        for (name, entry) in registries.iter() {
            let Some(entry) = entry.as_table_like() else {
                continue;
            };
            let registry = merged.entry(name.to_owned()).or_default();
            if registry.index.is_none() {
                registry.index = entry
                    .get("index")
                    .and_then(|i| i.as_str())
                    .map(str::to_owned);
            }
            if registry.provider.is_none() {
                registry.provider = entry
                    .get("credential-provider")
                    .and_then(|p| p.as_value())
                    .map(|p| (p.clone(), path.clone()));
            }
        }
    }
    Ok(merged
        .into_iter()
        .filter_map(|(name, registry)| {
            let (provider, source) = registry.provider?;
            if !is_privatecrates_provider(Some(&provider)) {
                return None;
            }
            let command = provider
                .as_array()
                .and_then(|a| a.get(0))
                .and_then(|v| v.as_str());
            Some(Registry {
                name,
                base: registry
                    .index
                    .as_deref()
                    .and_then(audience::base_url_from_index),
                provider_path: command
                    .filter(|c| c.contains(['/', '\\']))
                    .map(PathBuf::from),
                source,
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) -> PathBuf {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
        path.to_owned()
    }

    /// The files under `root`: an ancestor of the temporary directory may hold a configuration of its own.
    fn under(root: &Path, files: Vec<PathBuf>) -> Vec<PathBuf> {
        files.into_iter().filter(|f| f.starts_with(root)).collect()
    }

    const ACME: &str = "[registries.acme]\nindex = \"sparse+https://acme.privatecrates.dev/index/\"\n\
                        credential-provider = [\"cargo-credential-privatecrates\"]\n";

    #[test]
    fn finds_the_registries_using_the_provider() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(
            &dir.path().join("config.toml"),
            "[registries.acme]\nindex = \"sparse+https://acme.privatecrates.dev/index/\"\n\
             credential-provider = [\"cargo-credential-privatecrates\"]\n\n\
             [registries.local]\nindex = \"sparse+http://acme.localhost:8080/index/\"\n\
             credential-provider = [\"/opt/bin/cargo-credential-privatecrates\"]\n\n\
             [registries.other]\nindex = \"sparse+https://other.example/index/\"\n\
             credential-provider = \"cargo:token\"\n",
        );
        let registries = read_configs(std::slice::from_ref(&path)).unwrap();
        let names: Vec<_> = registries.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["acme", "local"]);
        assert_eq!(
            registries[0].base.as_deref(),
            Some("https://acme.privatecrates.dev")
        );
        assert_eq!(registries[0].provider_path, None);
        assert_eq!(registries[0].source, path);
        assert_eq!(
            registries[1].provider_path.as_deref(),
            Some(Path::new("/opt/bin/cargo-credential-privatecrates"))
        );
        assert!(read_configs(&[]).unwrap().is_empty());
        std::fs::write(&path, "[registries").unwrap();
        let error = read_configs(std::slice::from_ref(&path)).unwrap_err();
        assert!(error.contains(&path.display().to_string()), "{error}");
        let missing = dir.path().join("missing.toml");
        let error = read_configs(std::slice::from_ref(&missing)).unwrap_err();
        assert!(error.contains(&missing.display().to_string()), "{error}");
    }

    #[test]
    fn config_files_walk_up_then_cargo_home() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let c = root.join("a/b/c");
        std::fs::create_dir_all(&c).unwrap();
        let expected = vec![
            write(&c.join(".cargo/config"), ""),
            write(&root.join("a/b/.cargo/config.toml"), ""),
            write(&root.join("a/.cargo/config.toml"), ""),
            write(&root.join("home/config.toml"), ""),
        ];
        let files = config_files(&c, Some(&root.join("home")));
        assert_eq!(under(root, files), expected);
        // No CARGO_HOME, or none with a file: the walk alone.
        let files = config_files(&c, Some(&root.join("nowhere")));
        assert_eq!(under(root, files), expected[..3]);
        assert_eq!(under(root, config_files(&c, None)), expected[..3]);
    }

    #[test]
    fn legacy_config_is_read_when_both_exist() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let legacy = write(&root.join(".cargo/config"), "");
        write(&root.join(".cargo/config.toml"), "");
        assert_eq!(under(root, config_files(root, None)), [legacy]);
    }

    #[test]
    fn cargo_home_inside_the_walk_is_read_once() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let file = write(&root.join(".cargo/config.toml"), "");
        let project = root.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let files = config_files(&project, Some(&root.join(".cargo")));
        assert_eq!(under(root, files), [file]);
    }

    #[test]
    fn the_closest_file_wins_per_key() {
        let dir = tempfile::tempdir().unwrap();
        let project = write(
            &dir.path().join("project/.cargo/config.toml"),
            "[registries.acme]\ncredential-provider = [\"cargo-credential-privatecrates\"]\n",
        );
        let home = write(
            &dir.path().join("home/config.toml"),
            "[registries.acme]\nindex = \"sparse+https://acme.privatecrates.dev/index/\"\n\
             credential-provider = \"cargo:token\"\n",
        );
        let registries = read_configs(&[project.clone(), home.clone()]).unwrap();
        assert_eq!(registries.len(), 1);
        assert_eq!(
            registries[0].base.as_deref(),
            Some("https://acme.privatecrates.dev")
        );
        assert_eq!(registries[0].source, project);
        // The other way round, CARGO_HOME's `cargo:token` wins: not ours.
        assert!(read_configs(&[home, project]).unwrap().is_empty());
    }

    #[test]
    fn a_registry_only_in_cargo_home_is_found() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let home = write(&dir.path().join("home/config.toml"), ACME);
        let files = under(
            dir.path(),
            config_files(&project, Some(&dir.path().join("home"))),
        );
        let registries = read_configs(&files).unwrap();
        assert_eq!(registries.len(), 1);
        assert_eq!(registries[0].name, "acme");
        assert_eq!(registries[0].source, home);
    }
}
