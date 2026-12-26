//! Tenants and their storage repositories (SPEC §2.1, §5).
//!
//! Tenants come from our Apps' installations; each tenant's settings, owners and index come from its storage
//! repository, and which organisation has each registry name from our records (see `slugs`). The repository's tree is
//! refreshed with conditional requests, and blobs are cached by repository and sha forever, because a git blob sha
//! names its content.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::{Arc, RwLock},
    time::Duration,
};

use apollo_errors::Error;
use bytes::Bytes;
use futures_util::{StreamExt, TryStreamExt};
use miette::Diagnostic;
use privatecrates_common::{
    settings::{CiRead, NameClash, Settings, parse_settings},
    storage_file::{Line, StorageFile, StorageFileError, parse_owners_file},
};
use time::OffsetDateTime;
use tokio::sync::{Mutex, watch};

use crate::github::{
    AppKind, Conditional, GitHub, GitHubError, InstallationRepos, Repo, RepositorySelection,
};
use crate::records::{Records, RecordsError, StoredRepo};

mod slugs;
use privatecrates_common::storage::INDEX_DIR;
pub use privatecrates_common::storage::{
    OWNERS_DIR, Owner, SETTINGS_PATH, index_path, owner_name, owner_path,
};
use slugs::{Assigned, Claimant};

pub use privatecrates_common::slug_is_valid;

/// What we know of a storage repository's current commit.
#[derive(Default)]
struct Snapshot {
    etag: Option<String>,
    /// Path → blob sha, for every file.
    files: HashMap<String, String>,
    /// Lowercase crate name → owner.
    owners: HashMap<String, Owner>,
}

pub struct Tenant {
    pub slug: String,
    pub org_login: String,
    pub org_id: u64,
    pub reader_installation: u64,
    pub storage_installation: u64,
    /// `owner/name` of the storage repository.
    pub storage_repo: String,
    pub storage_repo_id: u64,
    pub branch: String,
    pub settings: Settings,
    snapshot: RwLock<Snapshot>,
    /// Serialises writes to the storage repository from this instance.
    pub write_lock: Mutex<()>,
    /// A stand-in for a name with no registry: no organisation, no crates, and nobody can use it (SPEC §6.7).
    pub is_phantom: bool,
    /// A person's own account rather than an organisation: they are its only admin, and it is always free.
    pub personal: bool,
}

/// How many organisations load or refresh at once. Each spends its own installations' allowances, so they load wide,
/// and start-up takes about (organisations / this) x one organisation's calls in a row (docs/load-test.md). 32
/// because it keeps loads' outgoing GitHub requests (32 x [`BLOB_CONCURRENCY`] = 256) at half the 512 the server
/// takes in at once.
pub const TENANT_CONCURRENCY: usize = 32;
/// How many of one registry's files are fetched at once.
const BLOB_CONCURRENCY: usize = 8;

/// Blobs by storage repository ID and sha. A blob sha is a hash of the content, so entries never go stale. Keyed by
/// repository, not by sha alone, because requests missing one key share one fetch and its error: a fetch made with
/// one tenant's installation must not fail another tenant's request.
pub type BlobCache = moka::future::Cache<BlobKey, Bytes>;
pub type BlobKey = (u64, String);

pub fn blob_cache() -> BlobCache {
    moka::future::Cache::builder()
        .weigher(|_: &BlobKey, v: &Bytes| u32::try_from(v.len()).unwrap_or(u32::MAX))
        .max_capacity(256 * 1024 * 1024)
        .build()
}

#[derive(Debug, Error, Diagnostic)]
pub enum TenantError {
    #[error("a call to GitHub failed")]
    #[diagnostic(code(tenant::github))]
    GitHub {
        #[from]
        source: GitHubError,
    },
    #[error("the storage App must be installed on exactly one repository, not {count}")]
    #[diagnostic(code(tenant::storage_repositories))]
    StorageRepositories { count: usize },
    #[error(
        "the storage App is installed on all repositories; it must be installed on selected repositories, the \
         storage repository alone"
    )]
    #[diagnostic(code(tenant::storage_all_repositories))]
    StorageAllRepositories,
    /// Names the repositories by ID: a repository's name holds its organisation's.
    #[error(
        "the storage App now selects repository {selected}, not repository {recorded}, which holds this registry's \
         crates"
    )]
    #[diagnostic(code(tenant::storage_moved))]
    StorageMoved { recorded: u64, selected: u64 },
    #[error("privatecrates.toml is missing from the storage repository")]
    #[diagnostic(code(tenant::no_settings))]
    NoSettings,
    /// Names the file by its kind and the line, never its path or text: an owners file's path names its crate, and
    /// a parser's message quotes the file.
    #[error("{file} is invalid {line}")]
    #[diagnostic(code(tenant::invalid_file))]
    Invalid { file: StorageFile, line: Line },
    #[error("{file} is not UTF-8 at line {line}")]
    #[diagnostic(code(tenant::file_not_utf8))]
    NotUtf8 { file: StorageFile, line: usize },
    #[error("privatecrates.toml is invalid: {reason}")]
    #[diagnostic(code(tenant::invalid_settings))]
    InvalidSettings { reason: &'static str },
    #[error(
        "an owners file lists a bot in publish_bots by its login alone {line}; write it as {{ login = \"<login>\", \
         id = <id> }}, and run `gh api users/<login> --jq .id` for the id"
    )]
    #[diagnostic(code(tenant::owners_bot_without_id))]
    BotWithoutId { line: Line },
    #[error("the storage repository could not be read")]
    #[diagnostic(code(tenant::refresh))]
    Refresh {
        #[from]
        source: RefreshError,
    },
}

/// Why a storage App installation does not give the storage repository alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StorageSelectionError {
    /// Installed on all repositories, whatever their number: it also covers every repository created later.
    AllRepositories,
    /// Installed on selected repositories, but not on exactly one.
    Repositories { count: usize },
}

impl From<StorageSelectionError> for TenantError {
    fn from(error: StorageSelectionError) -> Self {
        match error {
            StorageSelectionError::AllRepositories => Self::StorageAllRepositories,
            StorageSelectionError::Repositories { count } => Self::StorageRepositories { count },
        }
    }
}

impl From<StorageFileError> for TenantError {
    fn from(error: StorageFileError) -> Self {
        match error {
            StorageFileError::Invalid { file, line } => Self::Invalid { file, line },
            StorageFileError::NotUtf8 { file, line } => Self::NotUtf8 { file, line },
            StorageFileError::InvalidSettings { reason } => Self::InvalidSettings { reason },
            StorageFileError::BotWithoutId { line } => Self::BotWithoutId { line },
        }
    }
}

impl TenantError {
    /// Whether GitHub could not be read, which passes, rather than the organisation's own configuration being wrong,
    /// which stays until the organisation changes it.
    fn is_passing(&self) -> bool {
        match self {
            Self::GitHub { .. } | Self::Refresh { .. } => true,
            Self::StorageRepositories { .. }
            | Self::StorageAllRepositories
            | Self::StorageMoved { .. }
            | Self::NoSettings
            | Self::Invalid { .. }
            | Self::NotUtf8 { .. }
            | Self::InvalidSettings { .. }
            | Self::BotWithoutId { .. } => false,
        }
    }
}

/// Why a storage repository's tree could not be read again. A file that doesn't parse is never one: a bad owners
/// file is skipped, and settings are read only when a tenant is loaded.
#[derive(Debug, Error, Diagnostic)]
pub enum RefreshError {
    #[error("a call to GitHub failed")]
    #[diagnostic(code(tenant::github))]
    GitHub {
        #[from]
        source: GitHubError,
    },
    #[error("the storage repository's tree is too large to list")]
    #[diagnostic(code(tenant::tree_truncated))]
    Truncated,
    /// Its reader's error is left out: it can name a path in the archive, and an owners file's path names its crate.
    #[error("the storage repository's archive is not a readable tar.gz ({kind})")]
    #[diagnostic(code(tenant::archive_unreadable))]
    ArchiveUnreadable { kind: std::io::ErrorKind },
}

/// Above this many owners files missing from the blob cache, a refresh reads them from one archive of the storage
/// repository rather than one blob each: a cold load then costs the same few calls whatever the number of crates,
/// while a refresh after a push, with a few changed files, downloads nothing more.
const ARCHIVE_ABOVE: usize = 32;

/// How a refresh reads the owners files it doesn't hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OwnersFetch {
    PerBlob,
    Archive,
}

fn owners_fetch(missing: usize) -> OwnersFetch {
    if missing > ARCHIVE_ABOVE {
        OwnersFetch::Archive
    } else {
        OwnersFetch::PerBlob
    }
}

impl Tenant {
    /// The stand-in served for a well-formed name with no registry (SPEC §6.7).
    pub fn phantom(slug: String) -> Self {
        Tenant {
            slug: slug.clone(),
            org_login: String::new(),
            org_id: 0,
            reader_installation: 0,
            storage_installation: 0,
            storage_repo: String::new(),
            storage_repo_id: 0,
            branch: "main".into(),
            settings: Settings {
                slug,
                name_clash: Default::default(),
                ci_read: Default::default(),
                allow_manual_publish: false,
                repositories: BTreeMap::new(),
            },
            snapshot: RwLock::new(Snapshot::default()),
            write_lock: Mutex::new(()),
            is_phantom: true,
            personal: false,
        }
    }

    pub async fn storage_token(&self, gh: &GitHub) -> Result<String, GitHubError> {
        gh.installation_token(AppKind::Storage, self.storage_installation)
            .await
    }

    pub fn owner(&self, name: &str) -> Option<Owner> {
        self.snapshot
            .read()
            .expect("snapshot lock")
            .owners
            .get(&name.to_ascii_lowercase())
            .cloned()
    }

    /// The published crate whose name Cargo takes for `name`'s: the same once ASCII case is ignored and `-` and `_`
    /// are taken for one another. Answers its name as its owners file has it, and its owner.
    pub fn owner_of_same_crate(&self, name: &str) -> Option<(String, Owner)> {
        let folded = fold_crate_name(name);
        self.snapshot
            .read()
            .expect("snapshot lock")
            .owners
            .iter()
            .find(|(existing, _)| fold_crate_name(existing) == folded)
            .map(|(existing, owner)| (existing.clone(), owner.clone()))
    }

    pub fn owners(&self) -> Vec<(String, Owner)> {
        self.snapshot
            .read()
            .expect("snapshot lock")
            .owners
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// The paths of the storage repository's files that start with `prefix`, sorted.
    pub fn paths(&self, prefix: &str) -> Vec<String> {
        let mut paths: Vec<String> = self
            .snapshot
            .read()
            .expect("snapshot lock")
            .files
            .keys()
            .filter(|p| p.starts_with(prefix))
            .cloned()
            .collect();
        paths.sort();
        paths
    }

    /// Whether the storage repository holds any file whose path starts with `prefix`. It stops at the first.
    pub fn has_path(&self, prefix: &str) -> bool {
        self.snapshot
            .read()
            .expect("snapshot lock")
            .files
            .keys()
            .any(|p| p.starts_with(prefix))
    }

    /// The blob sha of a file in the storage repository, if it exists.
    pub fn file_sha(&self, path: &str) -> Option<String> {
        self.snapshot
            .read()
            .expect("snapshot lock")
            .files
            .get(path)
            .cloned()
    }

    /// A file's content and blob sha, if it exists.
    pub async fn file(
        &self,
        gh: &GitHub,
        blobs: &BlobCache,
        path: &str,
    ) -> Result<Option<(String, Bytes)>, GitHubError> {
        let Some(sha) = self.file_sha(path) else {
            return Ok(None);
        };
        let content = blob(self, gh, blobs, &sha).await?;
        Ok(Some((sha, content)))
    }

    /// A blob's content by its sha.
    pub async fn blob(
        &self,
        gh: &GitHub,
        blobs: &BlobCache,
        sha: &str,
    ) -> Result<Bytes, GitHubError> {
        blob(self, gh, blobs, sha).await
    }

    fn blob_key(&self, sha: &str) -> BlobKey {
        (self.storage_repo_id, sha.to_owned())
    }

    /// Records a write we made, so reads see it without waiting for the next refresh.
    pub async fn record_write(&self, blobs: &BlobCache, path: &str, sha: String, content: Bytes) {
        if let Some(name) = owner_name(path)
            && let Ok(owner) = parse_owner(&content)
        {
            self.snapshot
                .write()
                .expect("snapshot lock")
                .owners
                .insert(name, owner);
        }
        blobs.insert(self.blob_key(&sha), content).await;
        let mut snapshot = self.snapshot.write().expect("snapshot lock");
        snapshot.files.insert(path.to_owned(), sha);
        // Our own commit changed the tree, so the next conditional refresh must not be skipped.
        snapshot.etag = None;
    }

    /// Re-reads the storage repository's tree, if it changed. Cheap when nothing changed: a conditional request.
    pub async fn refresh(&self, gh: &GitHub, blobs: &BlobCache) -> Result<(), RefreshError> {
        let token = self.storage_token(gh).await?;
        let etag = self.snapshot.read().expect("snapshot lock").etag.clone();
        let (tree, etag) = match gh
            .tree(&token, &self.storage_repo, &self.branch, etag.as_deref())
            .await?
        {
            Conditional::NotModified => return Ok(()),
            Conditional::Modified { value, etag } => (value, etag),
        };
        if tree.truncated {
            return Err(RefreshError::Truncated);
        }
        let files: HashMap<String, String> = tree
            .tree
            .into_iter()
            .filter(|e| e.kind == "blob")
            .map(|e| (e.path, e.sha))
            .collect();
        let missing = files
            .iter()
            .filter(|(path, sha)| {
                owner_name(path).is_some() && !blobs.contains_key(&self.blob_key(sha))
            })
            .count();
        if owners_fetch(missing) == OwnersFetch::Archive {
            self.fill_from_archive(gh, blobs, &files).await?;
        }
        // What the archive left out, or every one without it, fetched several at a time.
        let fetches: Vec<_> = files
            .iter()
            .filter_map(|(path, sha)| Some((owner_name(path)?, sha)))
            .map(|(name, sha)| async move {
                Ok::<_, GitHubError>((name, blob(self, gh, blobs, sha).await?))
            })
            .collect();
        let contents: Vec<(String, Bytes)> = futures_util::stream::iter(fetches)
            .buffer_unordered(BLOB_CONCURRENCY)
            .try_collect()
            .await?;
        let mut owners = HashMap::new();
        for (name, content) in contents {
            match parse_owner(&content) {
                Ok(owner) => {
                    owners.insert(name, owner);
                }
                // One bad owners file must not take the whole tenant down; its crate becomes unreadable.
                Err(e) => {
                    log::warn!(org_id = self.org_id, error:% = crate::log_chain::LogChain(&e); "ignoring owners file")
                }
            }
        }
        *self.snapshot.write().expect("snapshot lock") = Snapshot {
            etag,
            files,
            owners,
        };
        Ok(())
    }

    /// Puts the owners and settings files of `files` (path → blob sha) in the blob cache from one archive of the
    /// storage repository, each only when it is the blob `files` names; the rest are left to per-blob reads.
    async fn fill_from_archive(
        &self,
        gh: &GitHub,
        blobs: &BlobCache,
        files: &HashMap<String, String>,
    ) -> Result<(), RefreshError> {
        let token = self.storage_token(gh).await?;
        let mut archive = gh.archive(&token, &self.storage_repo, &self.branch).await?;
        let files = files.clone();
        // Off the async workers: decompressing a repository takes a while, and the download is read as it comes.
        let (verified, archive) = tokio::task::spawn_blocking(move || {
            let verified = crate::storage_archive::verified_files(&mut archive, &files);
            (verified, archive)
        })
        .await
        .unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()));
        let verified = verified.map_err(|e| match archive.into_error() {
            Some(download) => RefreshError::from(download),
            None => RefreshError::ArchiveUnreadable { kind: e.kind() },
        })?;
        for (sha, content) in verified {
            blobs.insert(self.blob_key(&sha), content).await;
        }
        Ok(())
    }
}

/// A crate name as Cargo compares names: ASCII lowercase, with `-` and `_` alike.
pub(crate) fn fold_crate_name(name: &str) -> String {
    name.to_ascii_lowercase().replace('-', "_")
}

async fn blob(
    tenant: &Tenant,
    gh: &GitHub,
    blobs: &BlobCache,
    sha: &str,
) -> Result<Bytes, GitHubError> {
    blobs
        .try_get_with(tenant.blob_key(sha), async {
            let token = tenant.storage_token(gh).await?;
            gh.blob(&token, &tenant.storage_repo, sha).await
        })
        .await
        .map_err(Arc::unwrap_or_clone)
}

fn parse_owner(content: &[u8]) -> Result<Owner, TenantError> {
    Ok(parse_owners_file(content)?)
}

/// No discovery has succeeded since the server started, so nothing is known about any organisation or slug: not
/// even that it has no registry. Callers refuse rather than read it as "no such tenant"; only `/healthz` tells why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotDiscovered {
    /// No discovery has finished yet.
    Discovering,
    /// No discovery has succeeded, and the last one failed because GitHub refused this App.
    Refused(AppKind),
    /// No discovery has succeeded, and the last one failed another way: GitHub did not answer in time, limited our
    /// rate, or answered with an error. The log says which.
    Failed,
}

impl From<&DiscoveryError> for NotDiscovered {
    fn from(error: &DiscoveryError) -> Self {
        match error {
            DiscoveryError::GitHub {
                source: GitHubError::AppRefused { app },
            } => NotDiscovered::Refused(*app),
            _ => NotDiscovered::Failed,
        }
    }
}

/// Why a discovery failed as a whole. An organisation whose own load fails is no failure of discovery.
///
/// Clone, so that every request waiting on one run gets its error: the source that is not Clone is shared.
#[derive(Debug, Clone, Error, Diagnostic)]
pub enum DiscoveryError {
    #[error("a call to GitHub failed")]
    #[diagnostic(code(tenant::github))]
    GitHub {
        #[from]
        source: GitHubError,
    },
    /// Without the recorded holders no slug can be given to anyone, so nothing is decided.
    #[error("reading or recording which organisation holds each registry name failed")]
    #[diagnostic(code(tenant::slug_holders))]
    Records {
        #[source]
        source: Arc<RecordsError>,
    },
}

impl From<RecordsError> for DiscoveryError {
    fn from(source: RecordsError) -> Self {
        Self::Records {
            source: Arc::new(source),
        }
    }
}

/// The organisations a discovery loads afresh. A tenant outside it whose two installations GitHub still lists
/// unchanged stays as the last discovery loaded it, at no GitHub call; one newly listed, or with another installation,
/// loads whatever the scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    All,
    Orgs(BTreeSet<u64>),
}

/// Whether a discovery of `scope` keeps `earlier` as the last discovery loaded it, at no GitHub call, now that GitHub
/// lists its organisation's installations as `reader` and `storage`.
fn kept_unloaded(earlier: &Tenant, scope: &Scope, reader: u64, storage: u64) -> bool {
    !scope.covers(earlier.org_id)
        && earlier.reader_installation == reader
        && earlier.storage_installation == storage
}

impl Scope {
    pub fn org(org_id: u64) -> Self {
        Self::Orgs(BTreeSet::from([org_id]))
    }

    /// The scope that loads what either does.
    pub fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Orgs(mut a), Self::Orgs(b)) => {
                a.extend(b);
                Self::Orgs(a)
            }
            _ => Self::All,
        }
    }

    fn covers(&self, org_id: u64) -> bool {
        match self {
            Self::All => true,
            Self::Orgs(orgs) => orgs.contains(&org_id),
        }
    }
}

/// What a successful [`Tenants::discover`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Discovered {
    /// How many tenants it found.
    pub tenants: usize,
    /// How many registry names are recorded as held once it ended.
    pub slug_holders: usize,
    /// Whether tenants became known with it: no discovery had succeeded before.
    pub first: bool,
}

/// What a successful discovery found. Replaced whole, so that the tenants served and the names held always come from
/// the same discovery.
#[derive(Default)]
struct Known {
    /// The tenant serving each slug.
    served: HashMap<String, Arc<Tenant>>,
    /// The organisation holding each slug, served or not: our records as that discovery left them.
    holders: HashMap<String, u64>,
}

/// All tenants, by slug, and who holds each slug, or why they are not known: unknown until the first discovery
/// succeeds, then the last successful discovery's, also while later discoveries fail. The one record of whether
/// tenants are known, for lookups and `/healthz` alike. A watch channel, so that a request can wait for the first
/// discovery's outcome.
pub struct Tenants {
    known: watch::Sender<Result<Known, NotDiscovered>>,
    /// How many [`Tenants::first_discovery`] calls are waiting now.
    waiting: watch::Sender<usize>,
}

impl Default for Tenants {
    fn default() -> Self {
        Self {
            known: watch::Sender::new(Err(NotDiscovered::Discovering)),
            waiting: watch::Sender::new(0),
        }
    }
}

/// Counts one waiter in [`Tenants::waiting`] for as long as it lives, so a waiter cancelled mid-wait is counted out.
struct Waiting<'a>(&'a watch::Sender<usize>);

impl<'a> Waiting<'a> {
    fn start(waiting: &'a watch::Sender<usize>) -> Self {
        waiting.send_modify(|n| *n += 1);
        Self(waiting)
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n -= 1);
    }
}

impl Tenants {
    fn read<T>(&self, f: impl FnOnce(&Known) -> T) -> Result<T, NotDiscovered> {
        match &*self.known.borrow() {
            Ok(known) => Ok(f(known)),
            Err(reason) => Err(*reason),
        }
    }

    /// `Ok` once tenants are known, else why not.
    pub fn status(&self) -> Result<(), NotDiscovered> {
        self.read(|_| ())
    }

    pub fn get(&self, slug: &str) -> Result<Option<Arc<Tenant>>, NotDiscovered> {
        self.read(|known| known.served.get(slug).cloned())
    }

    /// Whether `slug` is taken for the organisation `org_id`: another organisation serves it, or holds it while nobody
    /// serves it. An organisation's own name is never taken for it.
    pub fn taken_for(&self, slug: &str, org_id: u64) -> Result<bool, NotDiscovered> {
        self.read(|known| {
            let server = known.served.get(slug).map(|t| t.org_id);
            let holder = known.holders.get(slug).copied();
            [server, holder]
                .into_iter()
                .flatten()
                .any(|id| id != org_id)
        })
    }

    pub fn by_org(&self, org_id: u64) -> Result<Option<Arc<Tenant>>, NotDiscovered> {
        self.read(|known| known.served.values().find(|t| t.org_id == org_id).cloned())
    }

    pub fn all(&self) -> Result<Vec<Arc<Tenant>>, NotDiscovered> {
        self.read(|known| known.served.values().cloned().collect())
    }

    /// Waits, at most `within`, for the first discovery to end, either way; returns at once when it has. Lookups after
    /// it still refuse when the wait ran out. Only requests wait: a background task never should.
    pub async fn first_discovery(&self, within: Duration) {
        let discovering = matches!(*self.known.borrow(), Err(NotDiscovered::Discovering));
        if !discovering {
            return;
        }
        let mut outcome = self.known.subscribe();
        let _waiting = Waiting::start(&self.waiting);
        let ended = outcome.wait_for(|s| !matches!(s, Err(NotDiscovered::Discovering)));
        // Neither ending is an error: past `within` the lookups refuse with `Discovering`, and the channel can't close
        // while `self` holds its sender.
        let _ = tokio::time::timeout(within, ended).await;
    }

    /// How many requests are waiting in [`Self::first_discovery`], as it changes: a test waits on it to know that
    /// requests are held by the wait rather than still on their way.
    pub fn waiting(&self) -> watch::Receiver<usize> {
        self.waiting.subscribe()
    }

    /// Rebuilds the tenant list from our Apps' installations and the slug holders in `records`, loading the tenants
    /// `scope` names, and records the outcome: a failure keeps the last known tenants, or before any success records
    /// why they are unknown. Each discovery starts from the one before's outcome, so two at once could record over a
    /// later state: the server's one caller is [`crate::discovery::keep_discovering`], which runs one at a time.
    pub async fn discover(
        &self,
        gh: &GitHub,
        blobs: &BlobCache,
        records: &dyn Records,
        now: OffsetDateTime,
        scope: &Scope,
    ) -> Result<Discovered, DiscoveryError> {
        match self.assign(gh, blobs, records, now, scope).await {
            Ok(Assigned {
                served, holders, ..
            }) => {
                let (tenants, slug_holders) = (served.len(), holders.len());
                let first = self.record(Ok(Known { served, holders }));
                Ok(Discovered {
                    tenants,
                    slug_holders,
                    first,
                })
            }
            Err(error) => {
                self.record(Err(&error));
                Err(error)
            }
        }
    }

    /// Finds the tenants and which one serves each slug, recording the holders that change before any is served: those
    /// that stopped or started using PrivateCrates, the names freed 6 years after their holders stopped, the storage
    /// repositories that newly hold crates or were renamed, then the names that change hands. A crash between the
    /// writes leaves those before it, and the next discovery does the rest.
    async fn assign(
        &self,
        gh: &GitHub,
        blobs: &BlobCache,
        records: &dyn Records,
        now: OffsetDateTime,
        scope: &Scope,
    ) -> Result<Assigned, DiscoveryError> {
        let holders = records.slug_holders().await?;
        let recorded = records.storage_repositories().await?;
        let (claimants, present) = self.find(gh, blobs, scope, &recorded).await?;
        let lapse = slugs::lapse(&holders, &present, now);
        if !lapse.is_empty() {
            records.record_lapse(&lapse, now).await?;
            if !lapse.freed.is_empty() {
                log::info!(freed = lapse.freed.len(); "registry names freed 6 years after their holders stopped using PrivateCrates");
            }
        }
        let holders = slugs::kept(holders, &lapse.freed);
        let assigned = slugs::assign_slugs(&holders, claimants);
        for tenant in assigned.served.values() {
            if needs_recording(recorded.get(&tenant.org_id), tenant) {
                records
                    .record_storage_repository(
                        tenant.org_id,
                        tenant.storage_repo_id,
                        &tenant.storage_repo,
                    )
                    .await?;
            }
        }
        if !assigned.changes.is_empty() {
            records.set_slug_holders(&assigned.changes).await?;
        }
        Ok(assigned)
    }

    /// Records a discovery's outcome, and answers whether tenants became known with it. A failure after a success
    /// leaves the last known tenants serving.
    fn record(&self, outcome: Result<Known, &DiscoveryError>) -> bool {
        let mut first = false;
        // Only a change wakes a waiter, so a failure after a success wakes none.
        self.known.send_if_modified(|slot| {
            let was_known = slot.is_ok();
            let changed = match outcome {
                Ok(found) => {
                    *slot = Ok(found);
                    true
                }
                Err(error) if !was_known => {
                    *slot = Err(error.into());
                    true
                }
                Err(_) => false,
            };
            first = !was_known && slot.is_ok();
            changed
        });
        first
    }

    /// The tenants our Apps' installations make, each claiming the slug its settings name. An organisation is a tenant
    /// when it has installed both Apps, the storage App on exactly one repository with a valid settings file; one
    /// whose load fails stays the tenant it was at the last discovery, if it was one. Also answers the accounts that
    /// have installed either App, suspended or not: those still using PrivateCrates. Only tenants `scope` names, or
    /// whose installations changed, are loaded, each against its `recorded` storage repository.
    async fn find(
        &self,
        gh: &GitHub,
        blobs: &BlobCache,
        scope: &Scope,
        recorded: &HashMap<u64, StoredRepo>,
    ) -> Result<(Vec<Claimant>, HashSet<u64>), GitHubError> {
        let reader_installations = gh.installations(AppKind::Reader).await?;
        let storage_installations = gh.installations(AppKind::Storage).await?;
        let present: HashSet<u64> = reader_installations
            .iter()
            .chain(&storage_installations)
            .map(|i| i.account.id)
            .collect();
        let readers: HashMap<u64, u64> = reader_installations
            .into_iter()
            .filter(|i| i.suspended_at.is_none())
            .map(|i| (i.account.id, i.id))
            .collect();
        let candidates: Vec<_> = storage_installations
            .into_iter()
            .filter(|i| i.suspended_at.is_none())
            .filter_map(|storage| Some((*readers.get(&storage.account.id)?, storage)))
            .collect();
        // Before the first discovery there is no earlier tenant to reuse.
        let earlier = self.all().unwrap_or_default();
        let mut claimants = Vec::new();
        let mut to_load = Vec::new();
        for (reader, storage) in candidates {
            let existing = earlier
                .iter()
                .find(|t| t.org_id == storage.account.id)
                .cloned();
            match existing
                .clone()
                .filter(|t| kept_unloaded(t, scope, reader, storage.id))
            {
                Some(tenant) => claimants.push(Claimant {
                    tenant,
                    installed_at: storage.created_at,
                }),
                None => to_load.push((reader, storage, existing)),
            }
        }
        // Several organisations load at once: start-up takes a few GitHub calls per organisation, plus one per
        // crate, and one after another that grows with every customer.
        let loads: Vec<_> = to_load
            .into_iter()
            .map(|(reader, storage, existing)| async move {
                let result = load(
                    gh,
                    blobs,
                    reader,
                    storage.id,
                    &storage.account,
                    recorded.get(&storage.account.id),
                    existing.clone(),
                )
                .await;
                (storage, existing, result)
            })
            .collect();
        let loaded: Vec<_> = futures_util::stream::iter(loads)
            .buffer_unordered(TENANT_CONCURRENCY)
            .collect()
            .await;
        for (storage, existing, result) in loaded {
            let error = match result {
                Ok(tenant) => {
                    claimants.push(Claimant {
                        tenant,
                        installed_at: storage.created_at,
                    });
                    continue;
                }
                Err(e) => e,
            };
            // When GitHub can't be read for a moment, the organisation keeps serving what it served, as long as GitHub
            // still lists the same installation. A configuration error (its settings, or its storage App on other than
            // one repository) stops it being served until it is fixed: its last settings no longer decide anything.
            match existing.filter(|t| t.storage_installation == storage.id && error.is_passing()) {
                Some(tenant) => {
                    log::warn!(org_id = storage.account.id, error:% = crate::log_chain::LogChain(&error); "organisation's load failed; it keeps serving its last known state");
                    claimants.push(Claimant {
                        tenant,
                        installed_at: storage.created_at,
                    });
                }
                None => {
                    log::warn!(org_id = storage.account.id, error:% = crate::log_chain::LogChain(&error); "organisation is not a working tenant");
                }
            }
        }
        Ok((claimants, present))
    }

    /// Adds a tenant, making tenants known if they were not.
    #[cfg(test)]
    pub fn insert(&self, tenant: Tenant) {
        self.known.send_modify(|slot| {
            if slot.is_err() {
                *slot = Ok(Known::default());
            }
            if let Ok(known) = slot {
                known.served.insert(tenant.slug.clone(), Arc::new(tenant));
            }
        });
    }
}

/// The storage repository a storage App installation was given: the one repository its admin selected. An installation
/// on all repositories is refused whatever their number, as it also covers every repository created later.
pub(crate) fn storage_repo(listing: &InstallationRepos) -> Result<&Repo, StorageSelectionError> {
    match (listing.selection, listing.repos.as_slice()) {
        (RepositorySelection::All, _) => Err(StorageSelectionError::AllRepositories),
        (RepositorySelection::Selected, [repo]) => Ok(repo),
        (RepositorySelection::Selected, repos) => {
            Err(StorageSelectionError::Repositories { count: repos.len() })
        }
    }
}

/// The recorded storage repository, holding the organisation's crates, when the storage App now sees `current` in its
/// place. A renamed repository keeps its ID, so it has not moved.
pub(crate) fn storage_moved<'a>(
    recorded: Option<&'a StoredRepo>,
    current: &Repo,
) -> Option<&'a StoredRepo> {
    recorded.filter(|stored| stored.repo_id != current.id)
}

/// Whether discovery records `tenant`'s storage repository: it holds crates, and is not recorded, or recorded under
/// another name.
fn needs_recording(recorded: Option<&StoredRepo>, tenant: &Tenant) -> bool {
    tenant.has_path(INDEX_DIR)
        && recorded.is_none_or(|stored| {
            stored.repo_id == tenant.storage_repo_id && stored.full_name != tenant.storage_repo
        })
}

/// Loads the organisation's tenant from its storage App's one repository, refused when that is not `recorded`, the
/// repository holding its crates.
async fn load(
    gh: &GitHub,
    blobs: &BlobCache,
    reader_installation: u64,
    storage_installation: u64,
    org: &crate::github::Account,
    recorded: Option<&StoredRepo>,
    existing: Option<Arc<Tenant>>,
) -> Result<Arc<Tenant>, TenantError> {
    let token = gh
        .installation_token(AppKind::Storage, storage_installation)
        .await?;
    let listing = gh.installation_repositories(&token).await?;
    let repo = storage_repo(&listing)?;
    if let Some(stored) = storage_moved(recorded, repo) {
        return Err(TenantError::StorageMoved {
            recorded: stored.repo_id,
            selected: repo.id,
        });
    }
    let tenant = Tenant {
        slug: String::new(),
        org_login: org.login.clone(),
        org_id: org.id,
        reader_installation,
        storage_installation,
        storage_repo: repo.full_name.clone(),
        storage_repo_id: repo.id,
        branch: repo.default_branch.clone(),
        settings: Settings {
            slug: String::new(),
            name_clash: NameClash::default(),
            ci_read: CiRead::default(),
            allow_manual_publish: false,
            repositories: BTreeMap::new(),
        },
        snapshot: RwLock::new(Snapshot::default()),
        write_lock: Mutex::new(()),
        is_phantom: false,
        personal: org.is_personal(),
    };
    // Keep what the previous instance of this tenant already knew, so a rediscovery costs a conditional request.
    if let Some(existing) = existing.filter(|t| t.storage_repo_id == repo.id) {
        let old = existing.snapshot.read().expect("snapshot lock");
        *tenant.snapshot.write().expect("snapshot lock") = Snapshot {
            etag: old.etag.clone(),
            files: old.files.clone(),
            owners: old.owners.clone(),
        };
    }
    tenant.refresh(gh, blobs).await?;
    let (_, settings) = tenant
        .file(gh, blobs, SETTINGS_PATH)
        .await?
        .ok_or(TenantError::NoSettings)?;
    let settings = parse_settings(&settings)?;
    Ok(Arc::new(Tenant {
        slug: settings.slug.clone(),
        settings,
        is_phantom: false,
        ..tenant
    }))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn tenant(slug: &str) -> Tenant {
        Tenant {
            slug: slug.into(),
            org_login: "acme".into(),
            org_id: 100,
            reader_installation: 1,
            storage_installation: 2,
            storage_repo: "acme/crates-store".into(),
            storage_repo_id: 200,
            branch: "main".into(),
            settings: Settings {
                slug: slug.into(),
                name_clash: NameClash::Refuse,
                ci_read: CiRead::Organisation,
                allow_manual_publish: false,
                repositories: BTreeMap::new(),
            },
            snapshot: RwLock::new(Snapshot::default()),
            write_lock: Mutex::new(()),
            is_phantom: false,
            personal: false,
        }
    }

    #[test]
    fn storage_repo_needs_one_selected_repository() {
        use RepositorySelection::{All, Selected};
        for selection in [All, Selected] {
            for count in 0..3_u64 {
                let repos = (0..count)
                    .map(|id| Repo {
                        id,
                        name: format!("repo-{id}"),
                        full_name: format!("acme/repo-{id}"),
                        owner: crate::github::Account {
                            login: "acme".into(),
                            id: 100,
                            kind: None,
                        },
                        default_branch: "main".into(),
                        permissions: None,
                    })
                    .collect();
                let listing = InstallationRepos { selection, repos };
                let got = storage_repo(&listing);
                match (selection, count, got) {
                    (Selected, 1, Ok(repo)) => assert_eq!(repo.id, 0),
                    (All, _, Err(StorageSelectionError::AllRepositories)) => {}
                    (Selected, 0 | 2, Err(StorageSelectionError::Repositories { count: seen }))
                        if seen as u64 == count => {}
                    (selection, count, got) => {
                        panic!("{selection:?} with {count} repositories gave {got:?}")
                    }
                }
            }
        }
    }

    #[test]
    fn storage_moved_only_when_the_recorded_id_differs() {
        let current = Repo {
            id: 200,
            name: "crates-store".into(),
            full_name: "acme/crates-store".into(),
            owner: crate::github::Account {
                login: "acme".into(),
                id: 100,
                kind: None,
            },
            default_branch: "main".into(),
            permissions: None,
        };
        let stored = |repo_id, name: &str| StoredRepo {
            repo_id,
            full_name: name.into(),
        };
        let renamed = stored(200, "acme/old-store");
        let other = stored(201, "acme/crates-store");
        assert_eq!(storage_moved(None, &current), None);
        assert_eq!(storage_moved(Some(&renamed), &current), None);
        assert_eq!(storage_moved(Some(&other), &current), Some(&other));
    }

    #[test]
    fn a_served_repository_is_recorded_once_it_holds_crates_and_again_when_renamed() {
        let stored = |repo_id, name: &str| StoredRepo {
            repo_id,
            full_name: name.into(),
        };
        // (holds an index file, the row, recorded)
        for (published, row, want) in [
            (false, None, false),
            (true, None, true),
            (true, Some(stored(200, "acme/crates-store")), false),
            (true, Some(stored(200, "acme/old-store")), true),
            (true, Some(stored(201, "acme/crates-store")), false),
        ] {
            let t = tenant("acme");
            if published {
                t.snapshot
                    .write()
                    .unwrap()
                    .files
                    .insert(index_path("serde"), "s1".into());
            }
            assert_eq!(
                needs_recording(row.as_ref(), &t),
                want,
                "{published} {row:?}"
            );
        }
    }

    #[test]
    fn owners_fetch_uses_the_archive_only_past_the_threshold() {
        for (missing, fetch) in [
            (0, OwnersFetch::PerBlob),
            (1, OwnersFetch::PerBlob),
            (32, OwnersFetch::PerBlob),
            (33, OwnersFetch::Archive),
            (5_000, OwnersFetch::Archive),
        ] {
            assert_eq!(owners_fetch(missing), fetch, "{missing} missing");
        }
        // Once past the threshold, every larger number stays past it.
        let first = (0..1_000)
            .position(|m| owners_fetch(m) == OwnersFetch::Archive)
            .unwrap();
        assert!((first..1_000).all(|m| owners_fetch(m) == OwnersFetch::Archive));
    }

    #[test]
    fn owner_files() {
        assert_eq!(
            owner_name("owners/story_engine.toml").as_deref(),
            Some("story_engine")
        );
        assert_eq!(owner_name("owners/x/y.toml"), None);
        assert_eq!(owner_name("index/st/or/story_engine"), None);
        let owner = parse_owner(
            b"repository_id = 5\nrepository = \"acme/a\"\npublish_workflows = [\"release.yml\"]\n",
        )
        .unwrap();
        assert_eq!(owner.repository_id, 5);
        assert!(!owner.allow_manual_publish);
        let rendered = toml::to_string(&owner).unwrap();
        assert_eq!(parse_owner(rendered.as_bytes()).unwrap(), owner);
    }

    /// How many outcomes [`outcome`] tells apart.
    const OUTCOMES: usize = 5;

    /// The outcomes that matter: a success finding one tenant, a refusal of either App, any other GitHub failure,
    /// and a failure of the records.
    fn outcome(i: usize) -> Option<DiscoveryError> {
        match i {
            0 => None,
            1 => Some(
                GitHubError::AppRefused {
                    app: AppKind::Reader,
                }
                .into(),
            ),
            2 => Some(
                GitHubError::AppRefused {
                    app: AppKind::Storage,
                }
                .into(),
            ),
            3 => Some(GitHubError::NotFound.into()),
            _ => Some(RecordsError::SlugHeld.into()),
        }
    }

    /// Every sequence of up to four discoveries, each of the outcomes.
    #[test]
    fn discovery_state_after_every_sequence_of_outcomes() {
        for len in 0..=4u32 {
            for sequence in 0..OUTCOMES.pow(len) {
                let tenants = Tenants::default();
                let mut succeeded = false;
                let mut rest = sequence;
                for _ in 0..len {
                    let error = outcome(rest % OUTCOMES);
                    rest /= OUTCOMES;
                    let first = tenants.record(match &error {
                        None => Ok(found_acme()),
                        Some(error) => Err(error),
                    });
                    let context = format!("sequence {sequence} of length {len}");
                    assert_eq!(first, error.is_none() && !succeeded, "{context}");
                    succeeded |= error.is_none();
                    let expected = match (succeeded, &error) {
                        (true, _) => Ok(()),
                        (
                            false,
                            Some(DiscoveryError::GitHub {
                                source: GitHubError::AppRefused { app },
                            }),
                        ) => Err(NotDiscovered::Refused(*app)),
                        (false, _) => Err(NotDiscovered::Failed),
                    };
                    assert_eq!(tenants.status(), expected, "{context}");
                    if succeeded {
                        let found = tenants.get("acme").unwrap().map(|t| t.slug.clone());
                        assert_eq!(found.as_deref(), Some("acme"), "{context}");
                    }
                }
                if len == 0 {
                    assert_eq!(tenants.status(), Err(NotDiscovered::Discovering));
                }
            }
        }
    }

    fn found_acme() -> Known {
        Known {
            served: HashMap::from([("acme".to_owned(), Arc::new(tenant("acme")))]),
            holders: HashMap::from([("acme".to_owned(), 100)]),
        }
    }

    /// The fixture is organisation 100, reader installation 1, storage installation 2.
    #[test]
    fn a_tenant_outside_the_scope_is_kept_unloaded_only_while_its_installations_are_unchanged() {
        let earlier = tenant("acme");
        let others = Scope::Orgs(BTreeSet::from([7, 8]));
        for (scope, reader, storage, kept) in [
            (&others, 1, 2, true),
            (&others, 3, 2, false),
            (&others, 1, 3, false),
            (&Scope::org(100), 1, 2, false),
            (&Scope::Orgs(BTreeSet::from([7, 100])), 1, 2, false),
            (&Scope::All, 1, 2, false),
        ] {
            assert_eq!(
                kept_unloaded(&earlier, scope, reader, storage),
                kept,
                "{scope:?}, reader {reader}, storage {storage}"
            );
        }
    }

    /// An organisation held a slug and served it; its next load failed on its configuration, so it made no claim.
    #[test]
    fn a_held_slug_stays_known_once_its_holder_stops_serving_it() {
        let tenants = Tenants::default();
        tenants.record(Ok(found_acme()));
        let held = slugs::assign_slugs(&HashMap::from([("acme".to_owned(), 100)]), Vec::new());
        tenants.record(Ok(Known {
            served: held.served,
            holders: held.holders,
        }));
        assert!(tenants.get("acme").unwrap().is_none());
        assert_eq!(tenants.taken_for("acme", 200), Ok(true));
        assert_eq!(tenants.taken_for("acme", 100), Ok(false));
    }

    #[test]
    fn a_slug_is_taken_for_any_organisation_but_the_one_serving_or_holding_it() {
        /// The case, the organisation serving the slug, the one holding it, the one asking, and whether it is taken.
        type Case = (&'static str, Option<u64>, Option<u64>, u64, bool);
        let cases: [Case; 6] = [
            ("free", None, None, 1, false),
            ("served and held by another", Some(2), Some(2), 1, true),
            ("held by another, served by nobody", None, Some(2), 1, true),
            ("served by another without a hold", Some(2), None, 1, true),
            ("served and held by itself", Some(1), Some(1), 1, false),
            ("held by itself, served by nobody", None, Some(1), 1, false),
        ];
        for (case, server, holder, asking, taken) in cases {
            let tenants = Tenants::default();
            let served = server.map(|org_id| {
                (
                    "a".to_owned(),
                    Arc::new(Tenant {
                        org_id,
                        ..tenant("a")
                    }),
                )
            });
            tenants.record(Ok(Known {
                served: served.into_iter().collect(),
                holders: holder
                    .map(|org_id| ("a".to_owned(), org_id))
                    .into_iter()
                    .collect(),
            }));
            assert_eq!(tenants.taken_for("a", asking), Ok(taken), "{case}");
        }
        assert_eq!(
            Tenants::default().taken_for("a", 1),
            Err(NotDiscovered::Discovering)
        );
    }

    const WAIT: Duration = Duration::from_secs(3);

    /// A request waiting for the first discovery, already waiting when this returns; it answers how long it waited.
    async fn waiter(tenants: &Arc<Tenants>) -> tokio::task::JoinHandle<Duration> {
        let mut waiting = tenants.waiting();
        let before = *waiting.borrow_and_update();
        let began = tokio::time::Instant::now();
        let waiter = tokio::spawn({
            let tenants = tenants.clone();
            async move {
                tenants.first_discovery(WAIT).await;
                began.elapsed()
            }
        });
        waiting.wait_for(|n| *n > before).await.unwrap();
        waiter
    }

    #[tokio::test(start_paused = true)]
    async fn first_discovery_returns_when_the_first_outcome_is_recorded() {
        let tenants = Arc::new(Tenants::default());
        let waiter = waiter(&tenants).await;
        tokio::time::advance(Duration::from_secs(1)).await;
        tenants.record(Ok(found_acme()));
        assert_eq!(waiter.await.unwrap(), Duration::from_secs(1));
        let found = tenants.get("acme").unwrap().map(|t| t.slug.clone());
        assert_eq!(found.as_deref(), Some("acme"));
    }

    #[tokio::test(start_paused = true)]
    async fn first_discovery_ends_on_a_failed_first_discovery() {
        let tenants = Arc::new(Tenants::default());
        let waiter = waiter(&tenants).await;
        tokio::time::advance(Duration::from_secs(1)).await;
        tenants.record(Err(&GitHubError::AppRefused {
            app: AppKind::Reader,
        }
        .into()));
        assert_eq!(waiter.await.unwrap(), Duration::from_secs(1));
        assert_eq!(
            tenants.status(),
            Err(NotDiscovered::Refused(AppKind::Reader))
        );
    }

    /// A waiter is counted while it waits, and counted out when it ends, by the outcome or cancelled.
    #[tokio::test(start_paused = true)]
    async fn waiting_counts_the_requests_waiting_now() {
        let tenants = Arc::new(Tenants::default());
        let waiting = tenants.waiting();
        let cancelled = waiter(&tenants).await;
        let ended = waiter(&tenants).await;
        assert_eq!(*waiting.borrow(), 2);
        cancelled.abort();
        assert!(cancelled.await.unwrap_err().is_cancelled());
        assert_eq!(*waiting.borrow(), 1);
        tenants.record(Ok(found_acme()));
        ended.await.unwrap();
        assert_eq!(*waiting.borrow(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn first_discovery_gives_up_at_the_bound() {
        let tenants = Arc::new(Tenants::default());
        let waiter = waiter(&tenants).await;
        assert_eq!(waiter.await.unwrap(), WAIT);
        assert_eq!(tenants.status(), Err(NotDiscovered::Discovering));
    }

    #[tokio::test(start_paused = true)]
    async fn first_discovery_does_not_wait_once_known() {
        let tenants = Tenants::default();
        let failed = DiscoveryError::from(GitHubError::NotFound);
        for outcome in [Ok(found_acme()), Err(&failed)] {
            tenants.record(outcome);
            let began = tokio::time::Instant::now();
            tenants.first_discovery(WAIT).await;
            assert_eq!(began.elapsed(), Duration::ZERO);
        }
    }

    #[test]
    fn inserting_a_tenant_makes_tenants_known() {
        let tenants = Tenants::default();
        assert_eq!(tenants.status(), Err(NotDiscovered::Discovering));
        assert!(tenants.get("acme").is_err());
        tenants.insert(tenant("acme"));
        assert_eq!(tenants.status(), Ok(()));
        let found = tenants.get("acme").unwrap().map(|t| t.slug.clone());
        assert_eq!(found.as_deref(), Some("acme"));
    }

    #[tokio::test]
    async fn recorded_writes_are_visible() {
        let t = tenant("acme");
        let blobs = blob_cache();
        t.record_write(
            &blobs,
            "owners/a.toml",
            "s1".into(),
            Bytes::from_static(b"repository_id = 5\nrepository = \"acme/a\"\n"),
        )
        .await;
        assert_eq!(t.owner("A").unwrap().repository_id, 5);
        assert_eq!(t.file_sha("owners/a.toml").as_deref(), Some("s1"));
    }

    #[tokio::test]
    async fn the_same_crate_is_found_whatever_its_dashes_and_case() {
        let t = tenant("acme");
        let blobs = blob_cache();
        let owner = Bytes::from_static(b"repository_id = 5\nrepository = \"acme/a\"\n");
        t.record_write(&blobs, "owners/foo-bar_baz.toml", "s1".into(), owner)
            .await;
        for (name, same) in [
            ("foo_bar-baz", Some("foo-bar_baz")),
            ("foo_bar_baz", Some("foo-bar_baz")),
            ("Foo-Bar-Baz", Some("foo-bar_baz")),
            ("foo-bar_baz", Some("foo-bar_baz")),
            ("foo-barbaz", None),
            ("foo-bar_baz2", None),
        ] {
            assert_eq!(
                t.owner_of_same_crate(name).map(|(n, _)| n).as_deref(),
                same,
                "{name}"
            );
        }
    }

    #[tokio::test]
    async fn blobs_are_cached_per_storage_repository() {
        let a = tenant("acme");
        let b = Tenant {
            storage_repo_id: 201,
            ..tenant("globex")
        };
        let blobs = blob_cache();
        a.record_write(&blobs, "index/a", "s1".into(), Bytes::from_static(b"a"))
            .await;
        assert!(blobs.contains_key(&a.blob_key("s1")));
        assert!(!blobs.contains_key(&b.blob_key("s1")));
    }
}
