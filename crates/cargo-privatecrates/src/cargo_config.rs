//! Cargo's configuration files: the registries in them that use the credential provider.

use std::path::{Path, PathBuf};

use privatecrates_common::audience;
use toml_edit::DocumentMut;

use crate::init::is_privatecrates_provider;

/// A registry configured with the credential provider.
pub struct Registry {
    pub name: String,
    /// The base URL, e.g. `https://acme.privatecrates.dev`.
    pub base: Option<String>,
    /// The provider command, when it names a path rather than a program on `PATH`.
    pub provider_path: Option<PathBuf>,
}

/// The registries in `.cargo/config.toml` that use the credential provider.
pub fn read_config(path: &Path) -> Result<Vec<Registry>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    let doc: DocumentMut = text
        .parse()
        .map_err(|e| format!("{} is not valid TOML: {e}", path.display()))?;
    let Some(registries) = doc.get("registries").and_then(|r| r.as_table_like()) else {
        return Ok(Vec::new());
    };
    Ok(registries
        .iter()
        .filter_map(|(name, entry)| {
            let entry = entry.as_table_like()?;
            let provider = entry.get("credential-provider")?.as_value();
            if !is_privatecrates_provider(provider) {
                return None;
            }
            let command = provider
                .and_then(|p| p.as_array())
                .and_then(|a| a.get(0))
                .and_then(|v| v.as_str());
            Some(Registry {
                name: name.to_owned(),
                base: entry
                    .get("index")
                    .and_then(|i| i.as_str())
                    .and_then(audience::base_url_from_index),
                provider_path: command
                    .filter(|c| c.contains(['/', '\\']))
                    .map(PathBuf::from),
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_registries_using_the_provider() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[registries.acme]\nindex = \"sparse+https://acme.privatecrates.dev/index/\"\n\
             credential-provider = [\"cargo-credential-privatecrates\"]\n\n\
             [registries.local]\nindex = \"sparse+http://acme.localhost:8080/index/\"\n\
             credential-provider = [\"/opt/bin/cargo-credential-privatecrates\"]\n\n\
             [registries.other]\nindex = \"sparse+https://other.example/index/\"\n\
             credential-provider = \"cargo:token\"\n",
        )
        .unwrap();
        let registries = read_config(&path).unwrap();
        let names: Vec<_> = registries.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["acme", "local"]);
        assert_eq!(
            registries[0].base.as_deref(),
            Some("https://acme.privatecrates.dev")
        );
        assert_eq!(registries[0].provider_path, None);
        assert_eq!(
            registries[1].provider_path.as_deref(),
            Some(Path::new("/opt/bin/cargo-credential-privatecrates"))
        );
        assert!(
            read_config(&dir.path().join("missing.toml"))
                .unwrap()
                .is_empty()
        );
        std::fs::write(&path, "[registries").unwrap();
        assert!(read_config(&path).is_err());
    }
}
