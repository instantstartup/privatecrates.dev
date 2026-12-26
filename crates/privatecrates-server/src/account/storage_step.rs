//! The setup checklist's storage App step. The App has write access to every repository its installation can see,
//! so it must see the storage repository alone; when it sees none or several, the step says so and how to fix it.

use super::{STORAGE_REPO_NAME, Step, with_state};
use crate::{
    github::{InstallationRepos, Organization, Repo},
    records::StoredRepo,
    tenant::{StorageSelectionError, storage_repo},
};

/// The most repositories whose root is read to find one holding `privatecrates.toml`, one GitHub call each, on
/// every view of the checklist. An App that sees more is matched by repository name alone.
pub(super) const LOOKALIKE_ROOT_CHECKS: usize = 10;

/// The storage App, as the checklist knows it.
pub(super) enum StorageApp {
    /// The registry exists, so the App was set up; GitHub is not asked again.
    Registered,
    NotInstalled,
    Installed(Box<StorageSeen>),
}

impl StorageApp {
    /// Whether the App sees the storage repository alone.
    pub(super) fn ready(&self) -> bool {
        match self {
            Self::Registered => true,
            Self::NotInstalled => false,
            Self::Installed(seen) => seen.ready(),
        }
    }
}

impl StorageSeen {
    /// The storage repository, when the installation was given one selected repository, as discovery decides it.
    pub(super) fn repo(&self) -> Option<&Repo> {
        storage_repo(&self.listing).ok()
    }

    /// Whether the App sees the storage repository alone.
    pub(super) fn ready(&self) -> bool {
        self.moved_from.is_none() && self.repo().is_some()
    }
}

/// What the storage App's installation can see.
pub(super) struct StorageSeen {
    pub(super) installation_id: u64,
    pub(super) listing: InstallationRepos,
    /// The repository holding the registry's crates, `owner/name`, when the App sees another or none in its place.
    pub(super) moved_from: Option<String>,
    /// When it is not ready, the only one among them that looks like the storage repository (see [`lookalike`]).
    pub(super) lookalike: Option<Repo>,
}

/// Where GitHub links to: `github` is its web root, without a trailing slash.
pub(super) struct Links<'a> {
    pub(super) github: &'a str,
    pub(super) storage_app_slug: &'a str,
}

pub(super) fn storage_app_step(
    links: &Links<'_>,
    org: &Organization,
    personal: bool,
    app: &StorageApp,
    suggested: Option<&Repo>,
    recorded: Option<&StoredRepo>,
) -> Step {
    let Links {
        github,
        storage_app_slug: slug,
    } = links;
    // The repository holding the registry's crates is the one to install on; until there is one, the one found.
    let preselect = recorded.map(|r| r.repo_id).or(suggested.map(|r| r.id));
    let install = with_state(
        &match preselect {
            // Pre-selects the organisation and the storage repository on GitHub's install page.
            Some(id) => format!(
                "{github}/apps/{slug}/installations/new/permissions?suggested_target_id={}&repository_ids[]={id}",
                org.id
            ),
            None => format!("{github}/apps/{slug}/installations/new"),
        },
        &org.login,
    );
    let seen = match app {
        StorageApp::Registered => return Step::new("storage_app", true, "").action(install),
        StorageApp::NotInstalled => {
            let detail = match recorded {
                Some(stored) => format!(
                    "Install the storage App on {} only: it holds this registry's crates.",
                    stored.full_name
                ),
                None => "Install the storage App on the storage repository only.".to_owned(),
            };
            return Step::new("storage_app", false, detail).action(install);
        }
        StorageApp::Installed(seen) => seen,
    };
    let settings = installation_settings_url(github, org, personal, seen.installation_id);
    // Repository names stay in the detail, which a member's checklist replaces: one can name a private repository.
    if let Some(old) = &seen.moved_from {
        return Step::new(
            "storage_app",
            false,
            format!(
                "Put the storage App back on {old} only: it holds this registry's crates. To give the storage \
                 repository another name, rename {old} on GitHub: the registry follows it."
            ),
        )
        .warning("The storage App no longer sees the repository holding this registry's crates.".to_owned())
        .action(settings);
    }
    let fix = "Open the installation's settings, choose Repository access → Only select repositories, and select";
    let only = || match &seen.lookalike {
        Some(repo) => format!("{fix} only {}.", repo.full_name),
        None => format!("{fix} only the storage repository."),
    };
    let (warning, detail) = match storage_repo(&seen.listing) {
        Err(StorageSelectionError::AllRepositories) => (
            "The storage App is installed on all repositories. It has write access, so it must see the storage \
             repository alone."
                .to_owned(),
            only(),
        ),
        Ok(_) => return Step::new("storage_app", true, "").action(install),
        Err(StorageSelectionError::Repositories { count: 0 }) => (
            "The storage App is installed but can see no repository. It needs the storage repository, and only that \
             one."
                .to_owned(),
            format!("{fix} the storage repository."),
        ),
        Err(StorageSelectionError::Repositories { count }) => (
            format!(
                "The storage App can see {count} repositories. It has write access, so it must see the storage \
                 repository alone."
            ),
            only(),
        ),
    };
    Step::new("storage_app", false, detail)
        .warning(warning)
        .action(settings)
}

/// GitHub's settings page of an App's installation `id` on an organisation or personal account, where its admin
/// chooses the repositories it can reach. `github` is GitHub's web root, without a trailing slash.
pub(super) fn installation_settings_url(
    github: &str,
    org: &Organization,
    personal: bool,
    id: u64,
) -> String {
    if personal {
        format!("{github}/settings/installations/{id}")
    } else {
        format!(
            "{github}/organizations/{}/settings/installations/{id}",
            org.login
        )
    }
}

fn named_storage(repo: &Repo) -> bool {
    repo.name.eq_ignore_ascii_case(STORAGE_REPO_NAME)
}

/// The repositories whose root to read for [`lookalike`]: none past [`LOOKALIKE_ROOT_CHECKS`], and none already
/// named like the storage repository.
pub(super) fn settings_checks(repos: &[Repo]) -> Vec<&Repo> {
    if repos.len() > LOOKALIKE_ROOT_CHECKS {
        return Vec::new();
    }
    repos.iter().filter(|repo| !named_storage(repo)).collect()
}

/// The one repository that looks like the storage repository, named `crates-store` or holding `privatecrates.toml`;
/// none when no repository does, or several do.
pub(super) fn lookalike(repos: &[Repo], has_settings: impl Fn(&Repo) -> bool) -> Option<&Repo> {
    let mut matches = repos
        .iter()
        .filter(|repo| named_storage(repo) || has_settings(repo));
    match (matches.next(), matches.next()) {
        (Some(repo), None) => Some(repo),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::github::{Account, RepositorySelection};

    const GITHUB: &str = "https://github.example";
    const LINKS: Links<'static> = Links {
        github: GITHUB,
        storage_app_slug: "privatecrates-storage",
    };

    fn org() -> Organization {
        Organization {
            id: 7,
            login: "acme".into(),
            avatar_url: None,
        }
    }

    fn repo(id: u64, name: &str) -> Repo {
        Repo {
            id,
            name: name.into(),
            full_name: format!("acme/{name}"),
            owner: Account {
                login: "acme".into(),
                id: 7,
                kind: None,
            },
            default_branch: "main".into(),
            permissions: None,
        }
    }

    fn installed(
        selection: RepositorySelection,
        names: &[&str],
        lookalike: Option<&str>,
    ) -> StorageApp {
        StorageApp::Installed(Box::new(StorageSeen {
            installation_id: 42,
            listing: InstallationRepos {
                selection,
                repos: (0..).zip(names).map(|(id, name)| repo(id, name)).collect(),
            },
            moved_from: None,
            lookalike: lookalike.map(|name| repo(99, name)),
        }))
    }

    fn step(personal: bool, app: &StorageApp, suggested: Option<&Repo>) -> Value {
        serde_json::to_value(storage_app_step(
            &LINKS,
            &org(),
            personal,
            app,
            suggested,
            None,
        ))
        .unwrap()
    }

    const SETTINGS: &str = "https://github.example/organizations/acme/settings/installations/42";
    const INSTALL: &str = "https://github.example/apps/privatecrates-storage/installations/new";
    const INSTALL_ACME: &str =
        "https://github.example/apps/privatecrates-storage/installations/new?state=acme";
    const NONE_WARNING: &str = "The storage App is installed but can see no repository. It needs the storage repository, and only that one.";
    const NONE_DETAIL: &str = "Open the installation's settings, choose Repository access → Only select repositories, \
                               and select the storage repository.";
    const MANY_WARNING: &str = "The storage App can see 3 repositories. It has write access, so it must see the storage repository alone.";
    const ALL_WARNING: &str = "The storage App is installed on all repositories. It has write access, so it must see the storage repository alone.";

    #[test]
    fn the_step_names_what_the_app_sees_and_the_fix() {
        use RepositorySelection::{All, Selected};
        let suggested = repo(5, "crates-store");
        let all_of_one = installed(All, &["crates-store"], Some("crates-store"));
        assert!(!all_of_one.ready());
        assert!(installed(Selected, &["crates-store"], None).ready());
        let cases = [
            (
                "not installed",
                step(false, &StorageApp::NotInstalled, None),
                json!({
                    "id": "storage_app", "status": "todo",
                    "detail": "Install the storage App on the storage repository only.", "action_url": INSTALL_ACME,
                }),
            ),
            (
                "not installed, the storage repository found",
                step(false, &StorageApp::NotInstalled, Some(&suggested)),
                json!({
                    "id": "storage_app", "status": "todo",
                    "detail": "Install the storage App on the storage repository only.",
                    "action_url": format!("{INSTALL}/permissions?suggested_target_id=7&repository_ids[]=5&state=acme"),
                }),
            ),
            (
                "not installed, a repository holding crates",
                serde_json::to_value(storage_app_step(
                    &LINKS,
                    &org(),
                    false,
                    &StorageApp::NotInstalled,
                    Some(&suggested),
                    Some(&StoredRepo {
                        repo_id: 6,
                        full_name: "acme/old-store".into(),
                    }),
                ))
                .unwrap(),
                json!({
                    "id": "storage_app", "status": "todo",
                    "detail": "Install the storage App on acme/old-store only: it holds this registry's crates.",
                    "action_url": format!("{INSTALL}/permissions?suggested_target_id=7&repository_ids[]=6&state=acme"),
                }),
            ),
            (
                "no repository",
                step(false, &installed(Selected, &[], None), None),
                json!({
                    "id": "storage_app", "status": "todo", "warning": NONE_WARNING, "detail": NONE_DETAIL,
                    "action_url": SETTINGS,
                }),
            ),
            (
                "no repository, personal account",
                step(true, &installed(Selected, &[], None), None),
                json!({
                    "id": "storage_app", "status": "todo", "warning": NONE_WARNING, "detail": NONE_DETAIL,
                    "action_url": "https://github.example/settings/installations/42",
                }),
            ),
            (
                "one repository",
                step(false, &installed(Selected, &["crates-store"], None), None),
                json!({ "id": "storage_app", "status": "done", "action_url": INSTALL_ACME }),
            ),
            (
                "all repositories, the storage repository the only one",
                step(false, &all_of_one, None),
                json!({
                    "id": "storage_app", "status": "todo", "warning": ALL_WARNING,
                    "detail": "Open the installation's settings, choose Repository access → Only select repositories, \
                               and select only acme/crates-store.",
                    "action_url": SETTINGS,
                }),
            ),
            (
                "registered",
                step(false, &StorageApp::Registered, None),
                json!({ "id": "storage_app", "status": "done", "action_url": INSTALL_ACME }),
            ),
            (
                "three repositories",
                step(false, &installed(Selected, &["a", "b", "c"], None), None),
                json!({
                    "id": "storage_app", "status": "todo", "warning": MANY_WARNING,
                    "detail": "Open the installation's settings, choose Repository access → Only select repositories, \
                               and select only the storage repository.",
                    "action_url": SETTINGS,
                }),
            ),
            (
                "three repositories, one like the storage repository",
                step(
                    false,
                    &installed(Selected, &["a", "crates-store", "c"], Some("crates-store")),
                    None,
                ),
                json!({
                    "id": "storage_app", "status": "todo", "warning": MANY_WARNING,
                    "detail": "Open the installation's settings, choose Repository access → Only select repositories, \
                               and select only acme/crates-store.",
                    "action_url": SETTINGS,
                }),
            ),
        ];
        for (case, got, want) in cases {
            assert_eq!(got, want, "{case}");
        }
    }

    #[test]
    fn a_moved_storage_app_names_the_old_repository_and_the_fix() {
        let moved = |names: &[&str]| {
            StorageApp::Installed(Box::new(StorageSeen {
                installation_id: 42,
                listing: InstallationRepos {
                    selection: RepositorySelection::Selected,
                    repos: (0..).zip(names).map(|(id, name)| repo(id, name)).collect(),
                },
                moved_from: Some("acme/crates-store".into()),
                lookalike: None,
            }))
        };
        let detail = "Put the storage App back on acme/crates-store only: it holds this registry's crates. To give the \
                      storage repository another name, rename acme/crates-store on GitHub: the registry follows it.";
        let warning =
            "The storage App no longer sees the repository holding this registry's crates.";
        for names in [&["new-store"][..], &[][..], &["a", "b"][..]] {
            let app = moved(names);
            assert!(!app.ready(), "{names:?}");
            assert_eq!(
                step(false, &app, None),
                json!({
                    "id": "storage_app", "status": "todo", "warning": warning, "detail": detail,
                    "action_url": SETTINGS,
                }),
                "{names:?}"
            );
        }
    }

    #[test]
    fn a_lookalike_is_the_one_repository_named_or_holding_the_settings() {
        // (case, repository names, ids holding the settings, the lookalike's id)
        type Case<'a> = (&'a str, &'a [&'a str], &'a [u64], Option<u64>);
        let cases: [Case; 6] = [
            ("named, in any case", &["web", "Crates-Store"], &[], Some(1)),
            ("holding the settings", &["web", "old-store"], &[1], Some(1)),
            (
                "named, and another holds the settings",
                &["web", "crates-store", "old-store"],
                &[2],
                None,
            ),
            (
                "two hold the settings",
                &["web", "old-store"],
                &[0, 1],
                None,
            ),
            ("none", &["web", "api"], &[], None),
            ("no repository", &[], &[], None),
        ];
        for (case, names, with_settings, want) in cases {
            let repos: Vec<Repo> = (0..).zip(names).map(|(id, name)| repo(id, name)).collect();
            let found = lookalike(&repos, |repo| with_settings.contains(&repo.id));
            assert_eq!(found.map(|r| r.id), want, "{case}");
        }
    }

    #[test]
    fn roots_are_read_for_at_most_ten_repositories_not_named_like_storage() {
        let names = |n: u64| -> Vec<Repo> {
            (0..n)
                .map(|id| repo(id, if id == 0 { "crates-store" } else { "other" }))
                .collect()
        };
        let ten = names(LOOKALIKE_ROOT_CHECKS as u64);
        let checked: Vec<u64> = settings_checks(&ten).iter().map(|r| r.id).collect();
        assert_eq!(checked, (1..10).collect::<Vec<_>>());
        assert!(settings_checks(&names(LOOKALIKE_ROOT_CHECKS as u64 + 1)).is_empty());
    }
}
