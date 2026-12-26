//! The setup checklist's check of who can read the storage repository. It holds every crate's files, so per-crate
//! read limits hold only while its admins alone can read it. GitHub grants that read, not PrivateCrates, so the
//! step warns an admin and holds nothing back: it is `Done` or `Unchecked`, never to do.

use serde_json::{Value, json};

use super::{Status, Step};
use crate::{
    github::{Collaborators, GitHub, GitHubError},
    log_chain::LogChain,
};

/// Who can read the storage repository, as far as the checklist asked.
pub(super) enum StorageReaders {
    /// The storage App sees no single repository yet, so there is none to ask about.
    Unknown,
    /// Only an admin is told who can read it.
    NotAdmin,
    Read(Result<Collaborators, GitHubError>),
}

impl StorageReaders {
    /// Lists who can read `repo` with the storage App's installation token, or the error getting that token. The
    /// error is logged here, as by each other read that needed the token.
    pub(super) async fn read(gh: &GitHub, token: Result<String, GitHubError>, repo: &str) -> Self {
        let listed = match token {
            Ok(token) => gh.repository_collaborators(&token, repo).await,
            Err(e) => Err(e),
        };
        if let Err(e) = &listed {
            log::warn!(error:% = LogChain(e); "could not list the storage repository's collaborators");
        }
        Self::Read(listed)
    }

    /// The registry view's `storage_readers`: how many accounts that are not admins can read the storage
    /// repository, and whether more than were listed can; null when none can, or it was not listed.
    pub(super) fn json(&self) -> Value {
        match self {
            Self::Read(Ok(readers)) if readers.non_admins() > 0 || readers.truncated => json!({
                "non_admins": readers.non_admins(),
                "truncated": readers.truncated,
            }),
            _ => Value::Null,
        }
    }
}

/// `github` is GitHub's web root without a trailing slash; `repo` the storage repository's `owner/name`, when the
/// checklist knows it.
pub(super) fn storage_access_step(
    github: &str,
    personal: bool,
    repo: Option<&str>,
    readers: &StorageReaders,
) -> Step {
    let name = repo.unwrap_or("the storage repository");
    let fix = if personal {
        "Remove them as collaborators there."
    } else {
        "Give them no access there, and set the organisation's base permission to No permission."
    };
    let (status, warning, detail) = match readers {
        StorageReaders::Unknown => (
            Status::Unchecked,
            None,
            "Only the storage repository's admins should be able to read it: it holds every crate's files, so \
             per-crate read limits hold only while nobody else can. This is checked once the storage App sees it."
                .to_owned(),
        ),
        StorageReaders::NotAdmin => (
            Status::Unchecked,
            None,
            format!("Only admins are shown who can read {name}."),
        ),
        StorageReaders::Read(Err(e)) => (
            Status::Unchecked,
            None,
            format!("Could not check who can read {name}: {e}."),
        ),
        StorageReaders::Read(Ok(readers)) => {
            let who = match readers.non_admins() {
                _ if readers.truncated => "More than 1000 accounts, not all of them checked, can read".to_owned(),
                0 => return Step::new("storage_access", true, "").action_for(github, repo),
                1 => "1 account that is not an admin can read".to_owned(),
                n => format!("{n} accounts that are not admins can read"),
            };
            (
                Status::Unchecked,
                Some(format!("{who} {name}, which holds every crate's files.")),
                fix.to_owned(),
            )
        }
    };
    Step {
        id: "storage_access",
        status,
        warning,
        detail: Some(detail),
        action_url: None,
    }
    .action_for(github, repo)
}

impl Step {
    /// Links to the repository's Collaborators and teams settings, when the repository is known.
    fn action_for(self, github: &str, repo: Option<&str>) -> Self {
        Self {
            action_url: repo.map(|repo| format!("{github}/{repo}/settings/access")),
            ..self
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::{Collaborator, Permissions};

    const GITHUB: &str = "https://github.example";
    const REPO: &str = "acme/crates-store";
    const ACCESS: &str = "https://github.example/acme/crates-store/settings/access";
    const ORG_FIX: &str =
        "Give them no access there, and set the organisation's base permission to No permission.";

    fn listed(admins: usize, others: usize, truncated: bool) -> StorageReaders {
        let account = |n: usize, admin: bool| Collaborator {
            login: format!("user{n}"),
            permissions: Permissions {
                pull: true,
                push: admin,
                admin,
            },
        };
        StorageReaders::Read(Ok(Collaborators {
            accounts: (0..admins + others)
                .map(|n| account(n, n < admins))
                .collect(),
            truncated,
        }))
    }

    fn step(personal: bool, repo: Option<&str>, readers: &StorageReaders) -> Value {
        serde_json::to_value(storage_access_step(GITHUB, personal, repo, readers)).unwrap()
    }

    #[test]
    fn the_step_is_done_only_when_admins_alone_can_read() {
        let cases = [
            (
                "admins alone",
                step(false, Some(REPO), &listed(2, 0, false)),
                json!({ "id": "storage_access", "status": "done", "action_url": ACCESS }),
            ),
            (
                "one reader not an admin",
                step(false, Some(REPO), &listed(1, 1, false)),
                json!({
                    "id": "storage_access", "status": "unchecked",
                    "warning": "1 account that is not an admin can read acme/crates-store, which holds every crate's files.",
                    "detail": ORG_FIX, "action_url": ACCESS,
                }),
            ),
            (
                "several",
                step(false, Some(REPO), &listed(1, 12, false)),
                json!({
                    "id": "storage_access", "status": "unchecked",
                    "warning": "12 accounts that are not admins can read acme/crates-store, which holds every crate's files.",
                    "detail": ORG_FIX, "action_url": ACCESS,
                }),
            ),
            (
                "more than were listed",
                step(false, Some(REPO), &listed(1000, 0, true)),
                json!({
                    "id": "storage_access", "status": "unchecked",
                    "warning": "More than 1000 accounts, not all of them checked, can read acme/crates-store, which holds every crate's files.",
                    "detail": ORG_FIX, "action_url": ACCESS,
                }),
            ),
            (
                "a personal account",
                step(true, Some(REPO), &listed(1, 1, false)),
                json!({
                    "id": "storage_access", "status": "unchecked",
                    "warning": "1 account that is not an admin can read acme/crates-store, which holds every crate's files.",
                    "detail": "Remove them as collaborators there.", "action_url": ACCESS,
                }),
            ),
            (
                "the listing failed",
                step(
                    false,
                    Some(REPO),
                    &StorageReaders::Read(Err(GitHubError::Unauthorized)),
                ),
                json!({
                    "id": "storage_access", "status": "unchecked",
                    "detail": "Could not check who can read acme/crates-store: GitHub rejected the token.",
                    "action_url": ACCESS,
                }),
            ),
            (
                "not an admin",
                step(false, Some(REPO), &StorageReaders::NotAdmin),
                json!({
                    "id": "storage_access", "status": "unchecked",
                    "detail": "Only admins are shown who can read acme/crates-store.", "action_url": ACCESS,
                }),
            ),
            (
                "no storage repository yet",
                step(false, None, &StorageReaders::Unknown),
                json!({
                    "id": "storage_access", "status": "unchecked",
                    "detail": "Only the storage repository's admins should be able to read it: it holds every \
                               crate's files, so per-crate read limits hold only while nobody else can. This is \
                               checked once the storage App sees it.",
                }),
            ),
        ];
        for (case, got, want) in cases {
            assert_eq!(got, want, "{case}");
        }
    }

    #[test]
    fn the_registry_view_counts_readers_that_are_not_admins() {
        let cases = [
            ("admins alone", listed(2, 0, false), Value::Null),
            (
                "three others",
                listed(1, 3, false),
                json!({ "non_admins": 3, "truncated": false }),
            ),
            (
                "more than were listed",
                listed(1000, 0, true),
                json!({ "non_admins": 0, "truncated": true }),
            ),
            (
                "the listing failed",
                StorageReaders::Read(Err(GitHubError::NotFound)),
                Value::Null,
            ),
            ("not an admin", StorageReaders::NotAdmin, Value::Null),
            (
                "no storage repository",
                StorageReaders::Unknown,
                Value::Null,
            ),
        ];
        for (case, readers, want) in cases {
            assert_eq!(readers.json(), want, "{case}");
        }
    }
}
