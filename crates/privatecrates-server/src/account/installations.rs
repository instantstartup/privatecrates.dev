//! What each of our Apps' installations on an account can reach, shown to the account's admins: the repositories,
//! a link to change them on GitHub, and a warning when the storage App reaches other than the storage repository
//! alone. Nothing here changes an installation; the admin does that on GitHub.

use serde::Serialize;
use serde_json::{Value, json};

use super::storage_step::installation_settings_url;
use crate::{
    github::{
        GitHubError, InstallationRepos, InstallationReposPage, Organization, RepositorySelection,
    },
    log_chain::LogChain,
    records::StoredRepo,
    tenant::{StorageSelectionError, storage_repo},
};

/// The file whose presence at a repository's root makes it look like a crate's code rather than the storage
/// repository.
pub(super) const CARGO_TOML: &str = "Cargo.toml";

/// An App's installation, and what it reaches or why that could not be read. A failed read leaves the rest of the
/// checklist to load: only admins are shown it.
pub(super) struct Installation {
    pub(super) id: u64,
    pub(super) reach: Result<Reach, GitHubError>,
}

/// The first page of an App installation's repositories.
pub(super) struct Reach {
    /// How the repositories were chosen, and at most one page of them.
    pub(super) listing: InstallationRepos,
    /// How many repositories it reaches in all.
    pub(super) total: usize,
    /// Whether the storage App's one repository holds [`CARGO_TOML`] at its root; false for any other installation.
    pub(super) root_cargo_toml: bool,
}

impl Installation {
    /// Installation `id` with its first page of repositories, or the error reading it, which is logged here. A failed
    /// installation token is that error too, so it is logged by each read that needed the token.
    pub(super) fn listed(id: u64, page: Result<InstallationReposPage, GitHubError>) -> Self {
        if let Err(e) = &page {
            log::warn!(error:% = LogChain(e); "could not list an App installation's repositories");
        }
        Self {
            id,
            reach: page.map(|page| Reach {
                listing: InstallationRepos {
                    selection: page.selection,
                    repos: page.repos,
                },
                total: page.total,
                root_cargo_toml: false,
            }),
        }
    }
}

/// The reader and storage Apps' installations on an account; `None` where one is not installed.
pub(super) struct Installations {
    pub(super) reader: Option<Installation>,
    pub(super) storage: Option<Installation>,
}

/// Why the storage App's installation is not what it should be: the storage repository alone, holding crates and no
/// crate's code.
#[derive(Serialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum StorageFlag {
    AllRepositories,
    NoRepository,
    SeveralRepositories,
    CodeRepository,
}

/// What is wrong with the storage App's installation, by the rule discovery takes its storage repository by.
pub(super) fn storage_flag(reach: &Reach) -> Option<StorageFlag> {
    match storage_repo(&reach.listing) {
        Err(StorageSelectionError::AllRepositories) => Some(StorageFlag::AllRepositories),
        Err(StorageSelectionError::Repositories { count: 0 }) => Some(StorageFlag::NoRepository),
        Err(StorageSelectionError::Repositories { .. }) => Some(StorageFlag::SeveralRepositories),
        Ok(_) if reach.root_cargo_toml => Some(StorageFlag::CodeRepository),
        Ok(_) => None,
    }
}

/// `{ "reader": <app>, "storage": <app> }`, each `null` when not installed, and `{ "error", "configure_url" }` when
/// its repositories could not be listed (docs/website-api.md). `github` is GitHub's web root, without a trailing slash.
pub(super) fn installations_json(
    github: &str,
    org: &Organization,
    personal: bool,
    inst: &Installations,
) -> Value {
    let app = |inst: &Installation, storage: bool| {
        let configure_url = installation_settings_url(github, org, personal, inst.id);
        let reach = match &inst.reach {
            Ok(reach) => reach,
            Err(e) => {
                return json!({
                    "error": format!("Could not list the repositories it can reach: {e}."),
                    "configure_url": configure_url,
                });
            }
        };
        let (selection, repositories): (_, Vec<&str>) = match reach.listing.selection {
            RepositorySelection::All => ("all", Vec::new()),
            RepositorySelection::Selected => (
                "selected",
                reach
                    .listing
                    .repos
                    .iter()
                    .map(|r| r.full_name.as_str())
                    .collect(),
            ),
        };
        json!({
            "selection": selection,
            "repositories": repositories,
            "total": reach.total,
            "configure_url": configure_url,
            "flag": if storage { storage_flag(reach) } else { None },
        })
    };
    json!({
        "reader": inst.reader.as_ref().map(|i| app(i, false)),
        "storage": inst.storage.as_ref().map(|i| app(i, true)),
    })
}

/// `{ "full_name", "holds_crates", "settings_url" }`: the repository recorded as holding the registry's crates, which
/// can't change, or until there is one, the one repository the `storage` App's installation sees; `null` when neither
/// is known (docs/website-api.md).
pub(super) fn storage_repository_json(
    github: &str,
    stored: Option<&StoredRepo>,
    storage: Option<&Installation>,
) -> Value {
    let seen = || {
        let reach = storage?.reach.as_ref().ok()?;
        storage_repo(&reach.listing)
            .ok()
            .map(|repo| repo.full_name.as_str())
    };
    let Some(full_name) = stored.map(|s| s.full_name.as_str()).or_else(seen) else {
        return Value::Null;
    };
    json!({
        "full_name": full_name,
        "holds_crates": stored.is_some(),
        "settings_url": format!("{github}/{full_name}/settings"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::{Account, Repo};
    use RepositorySelection::{All, Selected};

    const GITHUB: &str = "https://github.example";

    fn org() -> Organization {
        Organization {
            id: 7,
            login: "acme".into(),
            avatar_url: None,
        }
    }

    fn installation(selection: RepositorySelection, listed: u64, total: usize) -> Installation {
        Installation {
            id: 42,
            reach: Ok(reach(selection, listed, total)),
        }
    }

    fn reach(selection: RepositorySelection, listed: u64, total: usize) -> Reach {
        let repos = (0..listed)
            .map(|id| Repo {
                id,
                name: format!("r{id}"),
                full_name: format!("acme/r{id}"),
                owner: Account {
                    login: "acme".into(),
                    id: 7,
                    kind: None,
                },
                default_branch: "main".into(),
                permissions: None,
            })
            .collect();
        Reach {
            listing: InstallationRepos { selection, repos },
            total,
            root_cargo_toml: false,
        }
    }

    #[test]
    fn storage_flag_follows_the_storage_repository_rule() {
        let code = Reach {
            root_cargo_toml: true,
            ..reach(Selected, 1, 1)
        };
        let cases = [
            (reach(All, 1, 1), Some(StorageFlag::AllRepositories)),
            (reach(Selected, 0, 0), Some(StorageFlag::NoRepository)),
            (
                reach(Selected, 2, 2),
                Some(StorageFlag::SeveralRepositories),
            ),
            (code, Some(StorageFlag::CodeRepository)),
            (reach(Selected, 1, 1), None),
        ];
        for (reach, flag) in cases {
            assert_eq!(storage_flag(&reach), flag, "{:?}", reach.listing);
        }
    }

    #[test]
    fn the_storage_repository_is_the_recorded_one_else_the_one_seen() {
        let stored = StoredRepo {
            repo_id: 9,
            full_name: "acme/crates-store".into(),
        };
        let doc = |name: &str, holds_crates| {
            json!({
                "full_name": name,
                "holds_crates": holds_crates,
                "settings_url": format!("{GITHUB}/{name}/settings"),
            })
        };
        let one = installation(Selected, 1, 1);
        let several = installation(Selected, 2, 2);
        let unlisted = Installation {
            id: 42,
            reach: Err(GitHubError::NotFound),
        };
        // (the recorded repository, the storage App's installation, the answer)
        let cases = [
            (Some(&stored), Some(&one), doc("acme/crates-store", true)),
            (Some(&stored), None, doc("acme/crates-store", true)),
            (None, Some(&one), doc("acme/r0", false)),
            (None, Some(&several), Value::Null),
            (None, Some(&unlisted), Value::Null),
            (None, None, Value::Null),
        ];
        for (i, (stored, storage, want)) in cases.into_iter().enumerate() {
            assert_eq!(
                storage_repository_json(GITHUB, stored, storage),
                want,
                "case {i}"
            );
        }
    }

    #[test]
    fn reader_on_all_repositories_lists_none() {
        let doc = installations_json(
            GITHUB,
            &org(),
            false,
            &Installations {
                reader: Some(installation(All, 3, 3)),
                storage: None,
            },
        );
        assert_eq!(
            doc,
            json!({
                "reader": {
                    "selection": "all",
                    "repositories": [],
                    "total": 3,
                    "configure_url": "https://github.example/organizations/acme/settings/installations/42",
                    "flag": null,
                },
                "storage": null,
            })
        );
    }

    #[test]
    fn selected_repositories_keep_the_total() {
        let doc = installations_json(
            GITHUB,
            &org(),
            false,
            &Installations {
                reader: None,
                storage: Some(installation(Selected, 100, 250)),
            },
        );
        let storage = &doc["storage"];
        assert_eq!(storage["selection"], "selected");
        assert_eq!(storage["repositories"].as_array().unwrap().len(), 100);
        assert_eq!(storage["repositories"][99], "acme/r99");
        assert_eq!(storage["total"], 250);
        assert_eq!(storage["flag"], "several_repositories");
    }

    #[test]
    fn configure_url_for_organisation_and_personal() {
        let url = |personal| {
            let inst = Installations {
                reader: Some(installation(Selected, 1, 1)),
                storage: None,
            };
            installations_json(GITHUB, &org(), personal, &inst)["reader"]["configure_url"].clone()
        };
        assert_eq!(
            url(false),
            "https://github.example/organizations/acme/settings/installations/42"
        );
        assert_eq!(
            url(true),
            "https://github.example/settings/installations/42"
        );
    }
}
