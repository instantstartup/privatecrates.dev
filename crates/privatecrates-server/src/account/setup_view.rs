//! What the set-up checklist learns from GitHub about an account. Reading it takes up to about fifteen GitHub calls, so
//! it is kept in [`AppState::setup_views`] and shared by every member's view of the checklist.

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
use futures_util::future::try_join_all;

use super::{
    STORAGE_REPO_NAME, Storage,
    installations::{CARGO_TOML, Installation, Installations},
    storage,
    storage_access_step::StorageReaders,
    storage_step::{StorageApp, StorageSeen, lookalike, settings_checks},
};
use crate::{
    AppState,
    error::ApiError,
    github::{AppKind, GitHubError, InstallationRepos, Organization, PER_PAGE, Repo, TreeEntry},
    tenant::{SETTINGS_PATH, Tenant, storage_repo},
};

/// What GitHub holds about an account's set-up, whoever asks: the collaborator list is read with the storage App's
/// token, and only shown to admins.
pub(super) struct SetupView {
    /// Whether the reader App is installed.
    pub(super) reader: bool,
    pub(super) storage_app: StorageApp,
    /// The storage repository's `owner/name` and its settings file, when it holds one and there is no registry yet.
    pub(super) existing_settings: Option<(String, Bytes)>,
    /// The repository the reader App sees by the storage repository's conventional name, looked for until the
    /// storage App is installed.
    pub(super) suggested_repo: Option<Repo>,
    pub(super) storage_readers: StorageReaders,
    /// What each App's installation reaches, shown to admins only.
    pub(super) installations: Installations,
}

/// How many generations accounts are counted in. Accounts share one by their ID's remainder, so forgetting one account
/// can make another read GitHub again early, never late.
const GENERATIONS: u64 = 4096;

/// The set-up checklist's reads of GitHub, shared by every view of an account's checklist for 30 seconds.
pub(crate) struct SetupViews {
    /// By account, whether it has a registry, and the account's generation when the read started. A read still under
    /// way when its account is forgotten lands under a generation no view asks for again.
    views: moka::future::Cache<(u64, bool, u64), Arc<SetupView>>,
    generations: Box<[AtomicU64]>,
}

impl Default for SetupViews {
    fn default() -> Self {
        Self {
            views: moka::future::Cache::builder()
                .max_capacity(10_000)
                .time_to_live(Duration::from_secs(30))
                .build(),
            generations: (0..GENERATIONS).map(|_| AtomicU64::new(0)).collect(),
        }
    }
}

impl SetupViews {
    fn generation(&self, account: u64) -> &AtomicU64 {
        let index =
            usize::try_from(account % GENERATIONS).expect("a remainder of 4096 fits a usize");
        &self.generations[index]
    }

    /// Makes the next view of `account`'s checklist read GitHub again, with a registry or without, even when a read
    /// is under way.
    pub(crate) fn forget(&self, account: u64) {
        self.generation(account).fetch_add(1, Ordering::Relaxed);
    }

    /// The account's view, and whether `read` made it just now. Views asked for at once share one `read`; an error
    /// is not kept.
    pub(super) async fn get(
        &self,
        account: u64,
        registry: bool,
        read: impl Future<Output = Result<SetupView, ApiError>>,
    ) -> Result<(Arc<SetupView>, bool), ApiError> {
        let generation = self.generation(account).load(Ordering::Relaxed);
        let entry = self
            .views
            .entry((account, registry, generation))
            .or_try_insert_with(async { read.await.map(Arc::new) })
            .await
            .map_err(Arc::unwrap_or_clone)?;
        let fresh = entry.is_fresh();
        Ok((entry.into_value(), fresh))
    }
}

/// Reads the account's set-up from GitHub: from the registry's storage repository when `tenant` is its registry, and
/// otherwise from the Apps' installations on it.
pub(super) async fn read(
    state: &AppState,
    org: &Organization,
    personal: bool,
    tenant: Option<&Tenant>,
) -> Result<SetupView, ApiError> {
    if let Some(tenant) = tenant {
        let storage_token = tenant.storage_token(&state.gh).await;
        let storage_readers =
            StorageReaders::read(&state.gh, storage_token.clone(), &tenant.storage_repo).await;
        let mut storage = Installation::new(
            tenant.storage_installation,
            state
                .gh
                .installation_repositories_page(&storage_token?, 1)
                .await?,
        );
        // The registry keeps a copy of its storage repository's tree, so its root is not read from GitHub again. A
        // repository other than the registry's is one discovery has yet to load, so nothing is known of it.
        storage.root_cargo_toml = storage_repo(&storage.listing)
            .is_ok_and(|repo| repo.id == tenant.storage_repo_id)
            && tenant.file_sha(CARGO_TOML).is_some();
        return Ok(SetupView {
            reader: true,
            storage_app: StorageApp::Registered,
            existing_settings: None,
            suggested_repo: None,
            storage_readers,
            installations: Installations {
                reader: Some(reader_installation(state, tenant.reader_installation).await?),
                storage: Some(storage),
            },
        });
    }
    let reader = state
        .gh
        .account_installation(AppKind::Reader, &org.login, personal)
        .await?;
    let reader_installed = match &reader {
        Some(installation) => Some(reader_installation(state, installation.id).await?),
        None => None,
    };
    let storage = storage(state, &org.login, personal).await?;
    let storage = match storage {
        Some(Storage {
            installation,
            token,
            listing,
        }) => Some((
            storage_seen(state, installation, &token, listing).await?,
            token,
        )),
        None => None,
    };
    let storage_installed = match &storage {
        Some((seen, token)) => Some(Installation {
            id: seen.installation_id,
            listing: InstallationRepos {
                selection: seen.listing.selection,
                repos: seen.listing.repos.iter().take(PER_PAGE).cloned().collect(),
            },
            total: seen.listing.repos.len(),
            root_cargo_toml: match seen.repo() {
                Some(repo) => root_entry(state, token, repo, CARGO_TOML).await?.is_some(),
                None => false,
            },
        }),
        None => None,
    };
    // The storage repository, once the step is ready; until then nothing is read from any repository as if it were
    // that one.
    let ready = storage
        .as_ref()
        .and_then(|(seen, token)| Some((token, seen.repo()?)));
    let existing_settings = match ready {
        Some((token, repo)) => settings_file(state, token, repo)
            .await?
            .map(|content| (repo.full_name.clone(), content)),
        None => None,
    };
    // Until the storage App is installed, look for the repository the pre-filled link creates: the reader App can see
    // it, so the checklist moves on by itself and the install link can pre-select it.
    let suggested_repo = match (&reader, &storage) {
        (Some(installation), None) => {
            let token = state
                .gh
                .installation_token(AppKind::Reader, installation.id)
                .await?;
            state
                .gh
                .repository(&token, &format!("{}/{STORAGE_REPO_NAME}", org.login))
                .await?
        }
        _ => None,
    };
    let storage_readers = match ready {
        Some((token, repo)) => {
            StorageReaders::read(&state.gh, Ok(token.clone()), &repo.full_name).await
        }
        None => StorageReaders::Unknown,
    };
    let storage_app = match storage {
        Some((seen, _)) => StorageApp::Installed(seen),
        None => StorageApp::NotInstalled,
    };
    Ok(SetupView {
        reader: reader.is_some(),
        storage_app,
        existing_settings,
        suggested_repo,
        storage_readers,
        installations: Installations {
            reader: reader_installed,
            storage: storage_installed,
        },
    })
}

/// The first page of the reader App's installation `id`'s repositories.
async fn reader_installation(state: &AppState, id: u64) -> Result<Installation, ApiError> {
    let token = state.gh.installation_token(AppKind::Reader, id).await?;
    let page = state.gh.installation_repositories_page(&token, 1).await?;
    Ok(Installation::new(id, page))
}

/// What the storage App sees: when it is not the storage repository alone, which repository looks like it.
async fn storage_seen(
    state: &AppState,
    installation_id: u64,
    token: &str,
    listing: InstallationRepos,
) -> Result<StorageSeen, ApiError> {
    let mut seen = StorageSeen {
        installation_id,
        listing,
        lookalike: None,
    };
    if !seen.ready() {
        let checks = settings_checks(&seen.listing.repos);
        let found = try_join_all(
            checks
                .iter()
                .map(|repo| root_entry(state, token, repo, SETTINGS_PATH)),
        )
        .await?;
        let with_settings: Vec<u64> = checks
            .iter()
            .zip(found)
            .filter_map(|(repo, found)| found.map(|_| repo.id))
            .collect();
        seen.lookalike =
            lookalike(&seen.listing.repos, |repo| with_settings.contains(&repo.id)).cloned();
    }
    Ok(seen)
}

/// The file `name` at a repository's root, when it holds one. It reads the root alone: the repository may be any of
/// the organisation's, however large.
async fn root_entry(
    state: &AppState,
    token: &str,
    repo: &Repo,
    name: &str,
) -> Result<Option<TreeEntry>, ApiError> {
    let root = match state
        .gh
        .root_entries(token, &repo.full_name, &repo.default_branch)
        .await
    {
        Ok(root) => root,
        Err(GitHubError::NotFound) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    Ok(root
        .into_iter()
        .find(|e| e.path == name && e.kind == "blob"))
}

/// The content of a repository's settings file, when it holds one at its root.
async fn settings_file(
    state: &AppState,
    token: &str,
    repo: &Repo,
) -> Result<Option<Bytes>, ApiError> {
    let Some(entry) = root_entry(state, token, repo, SETTINGS_PATH).await? else {
        return Ok(None);
    };
    Ok(Some(
        state.gh.blob(token, &repo.full_name, &entry.sha).await?,
    ))
}
