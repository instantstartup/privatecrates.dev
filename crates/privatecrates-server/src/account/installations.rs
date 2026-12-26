//! What each of our Apps' installations on an account can reach, shown to the account's admins: the repositories,
//! a link to change them on GitHub, and a warning when the storage App reaches other than the storage repository
//! alone. Nothing here changes an installation; the admin does that on GitHub.

use serde::Serialize;
use serde_json::{Value, json};

use super::storage_step::installation_settings_url;
use crate::{
    github::{InstallationRepos, InstallationReposPage, Organization, RepositorySelection},
    tenant::{StorageSelectionError, storage_repo},
};

/// The file whose presence at a repository's root makes it look like a crate's code rather than the storage
/// repository.
pub(super) const CARGO_TOML: &str = "Cargo.toml";

/// The first page of an App installation's repositories.
pub(super) struct Installation {
    pub(super) id: u64,
    /// How the repositories were chosen, and at most one page of them.
    pub(super) listing: InstallationRepos,
    /// How many repositories it reaches in all.
    pub(super) total: usize,
    /// Whether the storage App's one repository holds [`CARGO_TOML`] at its root; false for any other installation.
    pub(super) root_cargo_toml: bool,
}

impl Installation {
    pub(super) fn new(id: u64, page: InstallationReposPage) -> Self {
        Self {
            id,
            listing: InstallationRepos {
                selection: page.selection,
                repos: page.repos,
            },
            total: page.total,
            root_cargo_toml: false,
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
pub(super) fn storage_flag(inst: &Installation) -> Option<StorageFlag> {
    match storage_repo(&inst.listing) {
        Err(StorageSelectionError::AllRepositories) => Some(StorageFlag::AllRepositories),
        Err(StorageSelectionError::Repositories { count: 0 }) => Some(StorageFlag::NoRepository),
        Err(StorageSelectionError::Repositories { .. }) => Some(StorageFlag::SeveralRepositories),
        Ok(_) if inst.root_cargo_toml => Some(StorageFlag::CodeRepository),
        Ok(_) => None,
    }
}

/// `{ "reader": <app>, "storage": <app> }`, each `null` when not installed (docs/website-api.md). `github` is GitHub's
/// web root, without a trailing slash.
pub(super) fn installations_json(
    github: &str,
    org: &Organization,
    personal: bool,
    inst: &Installations,
) -> Value {
    let app = |inst: &Installation, flag: Option<StorageFlag>| {
        let (selection, repositories): (_, Vec<&str>) = match inst.listing.selection {
            RepositorySelection::All => ("all", Vec::new()),
            RepositorySelection::Selected => (
                "selected",
                inst.listing
                    .repos
                    .iter()
                    .map(|r| r.full_name.as_str())
                    .collect(),
            ),
        };
        json!({
            "selection": selection,
            "repositories": repositories,
            "total": inst.total,
            "configure_url": installation_settings_url(github, org, personal, inst.id),
            "flag": flag,
        })
    };
    json!({
        "reader": inst.reader.as_ref().map(|i| app(i, None)),
        "storage": inst.storage.as_ref().map(|i| app(i, storage_flag(i))),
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
        Installation {
            id: 42,
            listing: InstallationRepos { selection, repos },
            total,
            root_cargo_toml: false,
        }
    }

    #[test]
    fn storage_flag_follows_the_storage_repository_rule() {
        let code = Installation {
            root_cargo_toml: true,
            ..installation(Selected, 1, 1)
        };
        let cases = [
            (installation(All, 1, 1), Some(StorageFlag::AllRepositories)),
            (
                installation(Selected, 0, 0),
                Some(StorageFlag::NoRepository),
            ),
            (
                installation(Selected, 2, 2),
                Some(StorageFlag::SeveralRepositories),
            ),
            (code, Some(StorageFlag::CodeRepository)),
            (installation(Selected, 1, 1), None),
        ];
        for (inst, flag) in cases {
            assert_eq!(storage_flag(&inst), flag, "{:?}", inst.listing);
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
