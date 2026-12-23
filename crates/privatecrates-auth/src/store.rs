//! Where a developer's tokens are kept: the operating system's keyring, or, where there is none, a file readable
//! only by the user (as the GitHub CLI does).

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
};

use keyring_core::CredentialStore;
use serde::{Deserialize, Serialize};

use crate::Error;

const SERVICE: &str = "privatecrates";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Stored {
    pub access_token: String,
    pub expires_at: i64,
    pub refresh_token: Option<String>,
    pub refresh_expires_at: Option<i64>,
}

pub enum Store {
    Keyring,
    File(PathBuf),
}

impl Store {
    /// The keyring when available. `PRIVATECRATES_CREDENTIAL_STORE=file` forces the file store.
    pub fn open() -> Result<Self, Error> {
        let file = || Ok(Self::File(config_dir()?.join("credentials.json")));
        match std::env::var("PRIVATECRATES_CREDENTIAL_STORE").as_deref() {
            Ok("file") => file(),
            Ok("keyring") => Ok(Self::Keyring),
            Ok(other) => Err(Error::CredentialStoreSetting {
                value: other.to_owned(),
            }),
            Err(_) if KEYRING.is_ok() => Ok(Self::Keyring),
            Err(_) => {
                eprintln!(
                    "note: no system keyring is available, so the PrivateCrates token is stored in a file readable \
                     only by you"
                );
                file()
            }
        }
    }

    pub fn load(&self, base: &str) -> Result<Option<Stored>, Error> {
        let text = match self {
            Self::Keyring => match entry(base)?.get_password() {
                Ok(text) => text,
                Err(keyring_core::Error::NoEntry) => return Ok(None),
                Err(error) => return Err(Error::Keyring { error }),
            },
            Self::File(path) => match read_file(path)?.remove(base) {
                Some(stored) => return Ok(Some(stored)),
                None => return Ok(None),
            },
        };
        // An unreadable entry is treated as absent: the user signs in again.
        Ok(serde_json::from_str(&text).ok())
    }

    pub fn save(&self, base: &str, stored: &Stored) -> Result<(), Error> {
        match self {
            Self::Keyring => entry(base)?
                .set_password(
                    &serde_json::to_string(stored).map_err(|error| Error::Serialise { error })?,
                )
                .map_err(|error| Error::Keyring { error }),
            Self::File(path) => {
                let mut all = read_file(path)?;
                all.insert(base.to_owned(), stored.clone());
                write_file(path, &all)
            }
        }
    }

    pub fn delete(&self, base: &str) -> Result<(), Error> {
        match self {
            Self::Keyring => match entry(base)?.delete_credential() {
                Ok(()) | Err(keyring_core::Error::NoEntry) => Ok(()),
                Err(error) => Err(Error::Keyring { error }),
            },
            Self::File(path) => {
                let mut all = read_file(path)?;
                if all.remove(base).is_some() {
                    write_file(path, &all)?;
                }
                Ok(())
            }
        }
    }
}

/// Whether the platform's keyring could be opened, done once: it is then the default store of every entry.
static KEYRING: LazyLock<keyring_core::Result<()>> =
    LazyLock::new(|| native_store().map(keyring_core::set_default_store));

#[cfg(target_os = "macos")]
fn native_store() -> keyring_core::Result<Arc<CredentialStore>> {
    Ok(apple_native_keyring_store::keychain::Store::new()?)
}

#[cfg(target_os = "windows")]
fn native_store() -> keyring_core::Result<Arc<CredentialStore>> {
    Ok(windows_native_keyring_store::Store::new()?)
}

/// The Secret Service, which keeps tokens across reboots. Its items carry the same attributes (`service`, `username`)
/// as those keyring 4's zbus store wrote, so tokens saved before are still found.
#[cfg(all(
    unix,
    not(any(target_os = "macos", target_os = "ios", target_os = "android"))
))]
fn native_store() -> keyring_core::Result<Arc<CredentialStore>> {
    Ok(dbus_secret_service_keyring_store::Store::new()?)
}

#[cfg(not(any(windows, all(unix, not(any(target_os = "ios", target_os = "android"))))))]
fn native_store() -> keyring_core::Result<Arc<CredentialStore>> {
    Err(keyring_core::Error::NoDefaultStore)
}

fn entry(base: &str) -> Result<keyring_core::Entry, Error> {
    if let Err(e) = &*KEYRING {
        return Err(Error::KeyringUnavailable {
            reason: e.to_string(),
        });
    }
    keyring_core::Entry::new(SERVICE, base).map_err(|error| Error::Keyring { error })
}

/// Where PrivateCrates keeps its files: `PRIVATECRATES_CONFIG_DIR`, or the platform's configuration directory.
pub fn config_dir() -> Result<PathBuf, Error> {
    if let Some(dir) = std::env::var_os("PRIVATECRATES_CONFIG_DIR") {
        return Ok(PathBuf::from(dir));
    }
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME") {
        return Ok(PathBuf::from(dir).join("privatecrates"));
    }
    if let Some(dir) = std::env::var_os("APPDATA") {
        return Ok(PathBuf::from(dir).join("privatecrates"));
    }
    std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join(".config/privatecrates"))
        .ok_or(Error::NoConfigDir)
}

fn read_file(path: &Path) -> Result<BTreeMap<String, Stored>, Error> {
    match fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).map_err(|error| Error::ParseStore {
            path: path.to_owned(),
            error,
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(Error::ReadStore {
            path: path.to_owned(),
            error,
        }),
    }
}

fn write_file(path: &Path, all: &BTreeMap<String, Stored>) -> Result<(), Error> {
    let fail = |error: std::io::Error| Error::WriteStore {
        path: path.to_owned(),
        error,
    };
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(fail)?;
    }
    let text = serde_json::to_string_pretty(all).map_err(|error| Error::Serialise { error })?;
    // Write to a new file readable only by the user, then rename over the old one.
    let tmp = path.with_extension("json.tmp");
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&tmp).map_err(fail)?;
    // The mode above applies only to a new file: tighten one left behind too.
    #[cfg(unix)]
    file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))
        .map_err(fail)?;
    std::io::Write::write_all(&mut file, text.as_bytes()).map_err(fail)?;
    fs::rename(&tmp, path).map_err(fail)
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use super::{Store, Stored};
    use crate::Error;

    /// A fresh directory of this test's own, so tests run side by side without sharing a file.
    fn dir(test: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("privatecrates-auth-{}-{test}", std::process::id()));
        match fs::remove_dir_all(&dir) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => panic!("{}: {e}", dir.display()),
            _ => {}
        }
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn stored() -> Stored {
        Stored {
            access_token: "token".into(),
            expires_at: 100,
            refresh_token: None,
            refresh_expires_at: None,
        }
    }

    #[test]
    fn corrupt_file_is_an_error_and_never_overwritten() {
        let dir = dir("corrupt-untouched");
        let path = dir.join("credentials.json");
        fs::write(&path, "{not json").unwrap();
        let store = Store::File(path.clone());
        let saved = store.save("https://a", &stored());
        assert!(matches!(saved, Err(Error::ParseStore { .. })), "{saved:?}");
        assert_eq!(fs::read(&path).unwrap(), b"{not json");
        let deleted = store.delete("https://a");
        assert!(
            matches!(deleted, Err(Error::ParseStore { .. })),
            "{deleted:?}"
        );
        assert_eq!(fs::read(&path).unwrap(), b"{not json");
        let loaded = store.load("https://a");
        assert!(
            matches!(loaded, Err(Error::ParseStore { .. })),
            "{loaded:?}"
        );
        assert_eq!(fs::read(&path).unwrap(), b"{not json");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn corrupt_file_message_names_path_and_the_way_out() {
        let dir = dir("corrupt-message");
        let path = dir.join("credentials.json");
        fs::write(&path, "{not json").unwrap();
        let error = Store::File(path.clone()).load("https://a").unwrap_err();
        assert!(matches!(error, Error::ParseStore { .. }), "{error:?}");
        let message = error.to_string();
        assert!(message.contains(&path.display().to_string()), "{message}");
        assert!(message.contains("sign in again"), "{message}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_file_reads_as_empty() {
        let dir = dir("missing");
        let path = dir.join("credentials.json");
        let store = Store::File(path.clone());
        assert!(store.load("https://a").unwrap().is_none());
        store.save("https://a", &stored()).unwrap();
        assert!(path.exists());
        assert_eq!(
            store.load("https://a").unwrap().unwrap().access_token,
            "token"
        );
        fs::remove_dir_all(&dir).unwrap();
    }
}
