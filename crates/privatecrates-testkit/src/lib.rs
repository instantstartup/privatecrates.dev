//! An in-process fake of the GitHub (and crates.io) endpoints PrivateCrates uses, for tests.
//!
//! It models what the design depends on: installation and user permissions, SAML SSO refusals, blob shas and
//! optimistic concurrency on file writes, draft and immutable releases with asset digests, signed download
//! redirects, Actions OIDC tokens, and GitHub's REST rate limits per installation and user token (see
//! [`ratelimit`]).

// Handlers return ready-made error responses; their size does not matter in a test fake.
#![allow(clippy::result_large_err)]

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    net::SocketAddr,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{delete, get, patch, post},
};
use base64::Engine;
use bytes::Bytes;
use hmac::{Hmac, KeyInit, Mac};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub mod kms;
mod messages;
pub mod ratelimit;
pub mod stripe;
#[cfg(test)]
mod tests;

pub use messages::{assert_next_steps, next_step};
use ratelimit::{Admit, RateLimits};

/// An RSA key generated for this test run: never written to disk or committed, so there is no key to leak or to
/// trip secret scanners.
struct TestKey {
    /// PKCS #8, PEM-encoded.
    pem: String,
    /// PKCS #8, DER-encoded.
    der: Vec<u8>,
    /// The public modulus, base64url without padding, as a JWK's `n`.
    modulus: String,
}

impl TestKey {
    fn generate() -> Self {
        use aws_lc_rs::{
            encoding::AsDer,
            rsa::{KeyPair, KeySize},
            signature::KeyPair as _,
        };
        let pair = KeyPair::generate(KeySize::Rsa2048).expect("generate a test RSA key");
        let der = pair.as_der().expect("encode the test key");
        let modulus = pair.public_key().modulus();
        Self {
            pem: pem("PRIVATE KEY", der.as_ref()),
            der: der.as_ref().to_vec(),
            modulus: base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(modulus.big_endian_without_leading_zero()),
        }
    }

    /// The public half, which checks what the key signed.
    fn public(&self) -> jsonwebtoken::DecodingKey {
        jsonwebtoken::DecodingKey::from_rsa_components(&self.modulus, "AQAB")
            .expect("a test key's public half")
    }
}

/// `der` PEM-encoded under `label`, such as `PRIVATE KEY`.
fn pem(label: &str, der: &[u8]) -> String {
    let body = base64::engine::general_purpose::STANDARD.encode(der);
    let lines: Vec<&str> = body
        .as_bytes()
        .chunks(64)
        .map(|line| std::str::from_utf8(line).expect("base64 is ASCII"))
        .collect();
    format!(
        "-----BEGIN {label}-----\n{}\n-----END {label}-----\n",
        lines.join("\n")
    )
}

static APP_KEY: std::sync::LazyLock<TestKey> = std::sync::LazyLock::new(TestKey::generate);
static OIDC_KEY: std::sync::LazyLock<TestKey> = std::sync::LazyLock::new(TestKey::generate);

/// The private key of the fake Apps, PEM-encoded; generated once per test run.
pub fn app_private_key() -> &'static str {
    &APP_KEY.pem
}

const OIDC_KID: &str = "fake-oidc-key";
/// The bearer token the fake Actions runtime expects when a job requests an OIDC token.
pub const ACTIONS_REQUEST_TOKEN: &str = "fake-actions-request-token";

pub const READER_APP_ID: u64 = 1;
/// The reader App's OAuth client ID, for the device flow.
pub const READER_CLIENT_ID: &str = "Iv1.fakereader";
/// The reader App's client secret, for the web sign-in flow.
pub const READER_CLIENT_SECRET: &str = "fake-reader-client-secret";
pub const STORAGE_APP_ID: u64 = 2;
/// The bot accounts the Apps' commits are attributed to.
pub const READER_APP_LOGIN: &str = "privatecrates-reader[bot]";
/// The user who starts the workflow runs of [`FakeGitHub::actions_claims`].
pub const ACTIONS_ACTOR: &str = "releaser";
pub const STORAGE_APP_LOGIN: &str = "privatecrates-storage[bot]";

#[derive(Clone, Debug)]
pub struct Org {
    pub id: u64,
    pub login: String,
    pub reader_installation: u64,
    pub storage_installation: u64,
    pub storage_repo: u64,
    /// A user's personal account rather than an organisation: its ID and login are the user's.
    pub personal: bool,
}

#[derive(Default)]
struct Repo {
    id: u64,
    owner_id: u64,
    owner: String,
    name: String,
    files: BTreeMap<String, String>,
    immutable_releases: bool,
    reserved_tags: HashSet<String>,
    commits: Vec<Commit>,
}

/// A commit, each changing one file: made through the Contents API, or directly as test setup.
#[derive(Clone, Debug, Default)]
pub struct Commit {
    pub sha: String,
    pub path: String,
    /// The blob the commit left at `path`.
    pub blob: String,
    pub message: String,
    pub by_installation: Option<u64>,
    /// The GitHub account the author is linked to: an App's bot for its installation's commits.
    pub author: Option<String>,
    /// Whether GitHub verified the signature, as it does for commits made through the API.
    pub verified: bool,
    /// Unix seconds.
    pub at: u64,
}

#[derive(Clone, Debug)]
struct Release {
    id: u64,
    repo: u64,
    tag: String,
    draft: bool,
    immutable: bool,
    body: String,
    assets: Vec<u64>,
}

#[derive(Clone, Debug)]
struct Asset {
    id: u64,
    name: String,
    content: Bytes,
}

#[derive(Clone, Debug)]
struct User {
    id: u64,
    login: String,
    /// Repository ID → can push.
    repos: HashMap<u64, bool>,
    /// Repository ID → the user's role there, when set by [`FakeGitHub::set_repo_role`]; otherwise `write` if they
    /// can push and `read` if not.
    roles: HashMap<u64, String>,
    /// The organisation enforces SSO and this token has not been authorised.
    sso_blocked: bool,
    /// The client ID of the GitHub App this user token (`ghu_`) was issued to; `None` for other tokens. An App user
    /// token can list installation repositories.
    app: Option<String>,
}

#[derive(Default)]
struct World {
    next_id: u64,
    /// Written by [`World::insert_org`] alone, which keeps the keys below with it.
    orgs: Vec<Org>,
    /// Organisation ID → its place in `orgs`.
    org_by_id: HashMap<u64, usize>,
    /// (personal account, lower-case login) → its place in `orgs`.
    org_by_login: HashMap<(bool, String), usize>,
    /// Installation ID → (App ID, its account's place in `orgs`).
    installations: HashMap<u64, (u64, usize)>,
    /// Written by [`World::insert_repo`], [`World::rename_repo`] and [`World::remove_repo`] alone, which keep the
    /// keys below with it; a transfer is a removal and an insertion.
    repos: HashMap<u64, Repo>,
    /// (owner login, name) → repository ID.
    repo_by_name: HashMap<(String, String), u64>,
    /// Owner ID → its repositories' IDs.
    repos_by_owner: HashMap<u64, BTreeSet<u64>>,
    blobs: HashMap<String, String>,
    users: HashMap<String, User>,
    /// Installation token → installation ID.
    installation_tokens: HashMap<String, u64>,
    releases: HashMap<u64, Release>,
    assets: HashMap<u64, Asset>,
    crates_io: HashSet<String>,
    /// Whether crates.io answers with errors.
    crates_io_down: bool,
    /// Claims the fake Actions runtime puts in the OIDC tokens it issues.
    actions_claims: Value,
    /// How many of the next OIDC token requests fail with 504, as GitHub's endpoint sometimes does.
    actions_token_failures: u32,
    /// The user token the device flow hands out once approved.
    device_flow_token: Option<String>,
    /// Device code → polls so far.
    device_codes: HashMap<String, u32>,
    /// Refresh token → user token.
    refresh_tokens: HashMap<String, String>,
    web: Web,
    calls: Vec<String>,
    /// Answers to give instead of the real ones, to requests whose path contains the pattern: the first matching fault
    /// answers, until its count runs out or [`FakeGitHub::clear_faults`].
    faults: Vec<Fault>,
    /// How far tests have moved the fake's clock past the time since it started.
    clock_offset: Duration,
    /// Requests whose path contains the pattern take this long to answer, as large uploads do.
    delays: Vec<(String, std::time::Duration)>,
    /// Apps whose JWTs are refused, as GitHub refuses a JWT signed with the wrong key or for the wrong App ID.
    refused_apps: HashSet<u64>,
    /// The requests since [`FakeGitHub::clear_calls`], and those still in flight, by when they began: see
    /// [`FakeGitHub::peak_in_flight`].
    flights: BTreeMap<u64, Flight>,
    /// Orders every request's start and end, so that each key of `flights` is unique and survives a clear.
    flight_clock: u64,
    /// Gates set with [`FakeGitHub::hold`]; a released one holds nothing more.
    holds: Vec<std::sync::Arc<HoldGate>>,
    /// Whether a user token's list of an installation's repositories leaves out each one's `permissions`.
    omit_repository_permissions: bool,
}

struct HoldGate {
    path_part: String,
    /// How many requests have reached the gate.
    held: tokio::sync::watch::Sender<usize>,
    released: tokio::sync::watch::Sender<bool>,
}

impl HoldGate {
    fn is_released(&self) -> bool {
        *self.released.borrow()
    }
}

/// Requests whose path contains a part, kept waiting at the fake until [`Hold::release`] or the hold is dropped, so a
/// test makes them overlap by events rather than by time. Made by [`FakeGitHub::hold`].
pub struct Hold(std::sync::Arc<HoldGate>);

impl Hold {
    /// Waits until at least `requests` requests are held at once: none passes the gate before it is released.
    pub async fn until_held(&self, requests: usize) {
        let mut held = self.0.held.subscribe();
        // The gate keeps its sender, so the channel can't close while `self` lives.
        drop(
            held.wait_for(|&n| n >= requests)
                .await
                .expect("the hold's gate lives"),
        );
    }

    /// Lets every request held go on, and every later one pass.
    pub fn release(&self) {
        self.0.released.send_replace(true);
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        self.release();
    }
}

struct Flight {
    path: String,
    /// When it was answered, or its caller went away, on `flight_clock`; `None` while in flight.
    ended: Option<u64>,
}

/// Records its request's end when dropped, so that a request its caller gave up on ends too.
struct InFlight<'f> {
    fake: &'f FakeGitHub,
    began: u64,
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        let mut w = self.fake.world();
        let ended = w.flight_clock;
        w.flight_clock += 1;
        // A request in flight is never cleared, so its entry is there.
        if let Some(flight) = w.flights.get_mut(&self.began) {
            flight.ended = Some(ended);
        }
    }
}

#[derive(Clone)]
struct Fault {
    path_part: String,
    status: StatusCode,
    headers: Vec<(String, String)>,
    body: String,
    /// The requests it still answers; `None` answers every one until the faults are cleared.
    count: Option<u32>,
}

impl Fault {
    fn new(
        path_part: &str,
        status: u16,
        headers: &[(&str, &str)],
        body: &str,
        count: Option<u32>,
    ) -> Self {
        Self {
            path_part: path_part.into(),
            status: StatusCode::from_u16(status).expect("a status"),
            headers: headers
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            body: body.into(),
            count,
        }
    }
}

/// The fault answering a request to `path`, if any, spending one of its count: one whose count reaches zero is
/// removed.
fn take_fault(faults: &mut Vec<Fault>, path: &str) -> Option<Fault> {
    let at = faults.iter().position(|f| path.contains(&f.path_part))?;
    match &mut faults[at].count {
        Some(1) => Some(faults.remove(at)),
        Some(n) => {
            *n -= 1;
            Some(faults[at].clone())
        }
        None => Some(faults[at].clone()),
    }
}

impl World {
    fn id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn insert_org(&mut self, org: Org) {
        let at = self.orgs.len();
        self.org_by_id.insert(org.id, at);
        self.org_by_login
            .insert((org.personal, org.login.to_ascii_lowercase()), at);
        self.installations
            .insert(org.reader_installation, (READER_APP_ID, at));
        self.installations
            .insert(org.storage_installation, (STORAGE_APP_ID, at));
        self.orgs.push(org);
    }

    fn org(&self, id: u64) -> Option<&Org> {
        self.org_by_id.get(&id).map(|&at| &self.orgs[at])
    }

    fn insert_repo(&mut self, repo: Repo) {
        self.repo_by_name
            .insert((repo.owner.clone(), repo.name.clone()), repo.id);
        self.repos_by_owner
            .entry(repo.owner_id)
            .or_default()
            .insert(repo.id);
        self.repos.insert(repo.id, repo);
    }

    fn rename_repo(&mut self, id: u64, name: &str) {
        let repo = self.repos.get_mut(&id).expect("known repository");
        let old = (
            repo.owner.clone(),
            std::mem::replace(&mut repo.name, name.into()),
        );
        let new = (repo.owner.clone(), repo.name.clone());
        if self.repo_by_name.get(&old) == Some(&id) {
            self.repo_by_name.remove(&old);
        }
        self.repo_by_name.insert(new, id);
    }

    fn remove_repo(&mut self, id: u64) -> Option<Repo> {
        let repo = self.repos.remove(&id)?;
        let key = (repo.owner.clone(), repo.name.clone());
        if self.repo_by_name.get(&key) == Some(&id) {
            self.repo_by_name.remove(&key);
        }
        if let Some(owned) = self.repos_by_owner.get_mut(&repo.owner_id) {
            owned.remove(&id);
        }
        Some(repo)
    }

    /// The repositories an account owns, in ID order.
    fn owned_repos(&self, owner: u64) -> Vec<u64> {
        self.repos_by_owner
            .get(&owner)
            .map_or_else(Vec::new, |ids| ids.iter().copied().collect())
    }
}

#[derive(Clone)]
pub struct FakeGitHub {
    world: Arc<Mutex<World>>,
    /// Locked after `world` when both are held, never before it.
    limits: Arc<Mutex<RateLimits>>,
    /// The time spent answering requests: see [`Self::handler_time`].
    answering: Arc<Mutex<Duration>>,
    started: Instant,
    /// Unix seconds when the fake's clock read zero.
    started_unix: u64,
    pub url: String,
}

/// Git's name for a blob, as GitHub gives it: the SHA-1 of `blob {length}\0` and the content, in hex.
fn blob_sha(content: &str) -> String {
    hex::encode(sha1::Sha1::digest(format!(
        "blob {}\0{content}",
        content.len()
    )))
}

impl FakeGitHub {
    pub async fn start() -> Self {
        let world = Arc::new(Mutex::new(World {
            next_id: 1000,
            ..World::default()
        }));
        let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .expect("bind the fake GitHub");
        let url = format!("http://{}", listener.local_addr().expect("local address"));
        let fake = Self {
            world,
            limits: Arc::default(),
            answering: Arc::default(),
            started: Instant::now(),
            started_unix: now(),
            url,
        };
        let app = router(fake.clone());
        tokio::spawn(async move { axum::serve(listener, app).await });
        fake
    }

    fn world(&self) -> MutexGuard<'_, World> {
        self.world.lock().expect("fake GitHub lock")
    }

    /// The fake's clock: the time since it started, plus what tests moved it on by.
    fn clock(&self, w: &World) -> Duration {
        self.started.elapsed() + w.clock_offset
    }

    /// Unix seconds at `at` on the fake's clock.
    fn unix(&self, at: Duration) -> u64 {
        self.started_unix + whole_secs(at)
    }

    /// Adds an organisation that has installed both Apps, with a storage repository containing `privatecrates.toml`.
    pub fn add_org(&self, login: &str, slug: &str) -> Org {
        let mut w = self.world();
        let id = w.id();
        let reader_installation = w.id();
        let storage_installation = w.id();
        let storage_repo = w.id();
        w.insert_repo(Repo {
            id: storage_repo,
            owner_id: id,
            owner: login.into(),
            name: "crates-store".into(),
            immutable_releases: true,
            ..Repo::default()
        });
        let org = Org {
            id,
            login: login.into(),
            reader_installation,
            storage_installation,
            storage_repo,
            personal: false,
        };
        w.insert_org(org.clone());
        drop(w);
        self.write_file(
            storage_repo,
            "privatecrates.toml",
            &format!("slug = \"{slug}\"\n"),
        );
        org
    }

    pub fn add_repo(&self, org: &Org, name: &str) -> u64 {
        let mut w = self.world();
        let id = w.id();
        w.insert_repo(Repo {
            id,
            owner_id: org.id,
            owner: org.login.clone(),
            name: name.into(),
            ..Repo::default()
        });
        id
    }

    /// Renames a repository, keeping its ID, as GitHub does.
    pub fn rename_repo(&self, id: u64, name: &str) {
        self.world().rename_repo(id, name);
    }

    /// Adds a user and returns a token of the given kind (`ghu_` for an App user token, `gho_` for OAuth).
    pub fn add_user(&self, login: &str, prefix: &str, repos: &[(u64, bool)]) -> String {
        let app = (prefix == "ghu_").then_some(READER_CLIENT_ID);
        self.issue_token(login, prefix, app, repos)
    }

    /// Adds a user and returns an App user token (`ghu_`) issued to the App with OAuth client ID `client_id`.
    pub fn add_user_for_client(
        &self,
        login: &str,
        client_id: &str,
        repos: &[(u64, bool)],
    ) -> String {
        self.issue_token(login, "ghu_", Some(client_id), repos)
    }

    /// An installation token for `installation`, as `POST /app/installations/{id}/access_tokens` issues one.
    pub fn installation_token(&self, installation: u64) -> String {
        self.world().issue_installation_token(installation)
    }

    fn issue_token(
        &self,
        login: &str,
        prefix: &str,
        app: Option<&str>,
        repos: &[(u64, bool)],
    ) -> String {
        let mut w = self.world();
        let id = w.id();
        let token = format!("{prefix}{login}{id}");
        w.users.insert(
            token.clone(),
            User {
                id,
                login: login.into(),
                repos: repos.iter().copied().collect(),
                roles: HashMap::new(),
                sso_blocked: false,
                app: app.map(Into::into),
            },
        );
        token
    }

    /// Gives a user a role on a repository: `read`, `triage`, `write`, `maintain` or `admin`. Write and above can
    /// push.
    /// Every repository of `org`, the storage repository included.
    pub fn org_repos(&self, org: &Org) -> Vec<u64> {
        self.world().owned_repos(org.id)
    }

    pub fn set_repo_role(&self, token: &str, repo: u64, role: &str) {
        let mut w = self.world();
        let user = w.users.get_mut(token).expect("known token");
        user.repos
            .insert(repo, matches!(role, "write" | "maintain" | "admin"));
        user.roles.insert(repo, role.into());
    }

    pub fn block_sso(&self, token: &str) {
        self.world()
            .users
            .get_mut(token)
            .expect("known token")
            .sso_blocked = true;
    }

    pub fn set_user_repos(&self, token: &str, repos: &[(u64, bool)]) {
        self.world()
            .users
            .get_mut(token)
            .expect("known token")
            .repos = repos.iter().copied().collect();
    }

    pub fn set_immutable_releases(&self, repo: u64, on: bool) {
        self.world()
            .repos
            .get_mut(&repo)
            .expect("known repo")
            .immutable_releases = on;
    }

    /// Makes `/user/installations/{id}/repositories` answer each repository without its `permissions`.
    pub fn omit_repository_permissions(&self, on: bool) {
        self.world().omit_repository_permissions = on;
    }

    pub fn add_crates_io_crate(&self, name: &str) {
        self.world().crates_io.insert(name.to_ascii_lowercase());
    }

    /// Writes a file as test setup: a commit whose author is linked to no GitHub account.
    pub fn write_file(&self, repo: u64, path: &str, content: &str) {
        self.commit_file(repo, path, content, "test setup", None);
    }

    /// Writes a file as a person pushing a commit would, with `author` the GitHub account the commit links to.
    pub fn commit_file(
        &self,
        repo: u64,
        path: &str,
        content: &str,
        message: &str,
        author: Option<&str>,
    ) {
        let mut w = self.world();
        let blob = store_file(&mut w, repo, path, content);
        record_commit(
            &mut w,
            repo,
            Commit {
                path: path.into(),
                blob,
                message: message.into(),
                author: author.map(str::to_owned),
                ..Commit::default()
            },
        );
    }

    /// Writes a file as our storage App's verified commit, as a registry's commits from before the server recorded
    /// the index blobs it wrote are. Answers the file's blob sha.
    pub fn commit_as_storage_app(
        &self,
        repo: u64,
        path: &str,
        content: &str,
        message: &str,
    ) -> String {
        let mut w = self.world();
        let blob = store_file(&mut w, repo, path, content);
        record_commit(
            &mut w,
            repo,
            Commit {
                path: path.into(),
                blob: blob.clone(),
                message: message.into(),
                author: Some(STORAGE_APP_LOGIN.into()),
                verified: true,
                ..Commit::default()
            },
        );
        blob
    }

    /// Changes a file as a merge commit can, which GitHub's history of the file leaves out: no commit lists `path`,
    /// so the newest commit that does still holds its earlier blob.
    pub fn merge_file(&self, repo: u64, path: &str, content: &str) {
        store_file(&mut self.world(), repo, path, content);
    }

    pub fn file(&self, repo: u64, path: &str) -> Option<String> {
        let w = self.world();
        let sha = w.repos.get(&repo)?.files.get(path)?;
        w.blobs.get(sha).cloned()
    }

    pub fn commits(&self, repo: u64) -> Vec<Commit> {
        self.world().repos[&repo].commits.clone()
    }

    /// The published releases of a repository: (tag, immutable, asset names).
    pub fn releases(&self, repo: u64) -> Vec<(String, bool, Vec<String>)> {
        let w = self.world();
        let mut out: Vec<_> = w
            .releases
            .values()
            .filter(|r| r.repo == repo && !r.draft)
            .map(|r| {
                (
                    r.tag.clone(),
                    r.immutable,
                    r.assets.iter().map(|a| w.assets[a].name.clone()).collect(),
                )
            })
            .collect();
        out.sort();
        out
    }

    pub fn asset(&self, repo: u64, tag: &str, name: &str) -> Option<Bytes> {
        let w = self.world();
        let release = w
            .releases
            .values()
            .find(|r| r.repo == repo && r.tag == tag && !r.draft)?;
        release
            .assets
            .iter()
            .map(|a| &w.assets[a])
            .find(|a| a.name == name)
            .map(|a| a.content.clone())
    }

    /// A published, immutable release created outside the service, as if left by a crash before the index append.
    pub fn add_release(&self, repo: u64, tag: &str, asset_name: &str, content: &[u8]) {
        let mut w = self.world();
        let release_id = w.id();
        let asset_id = w.id();
        w.assets.insert(
            asset_id,
            Asset {
                id: asset_id,
                name: asset_name.into(),
                content: Bytes::copy_from_slice(content),
            },
        );
        let immutable = w.repos[&repo].immutable_releases;
        if immutable {
            w.repos
                .get_mut(&repo)
                .expect("repo")
                .reserved_tags
                .insert(tag.into());
        }
        w.releases.insert(
            release_id,
            Release {
                id: release_id,
                repo,
                tag: tag.into(),
                draft: false,
                immutable,
                body: String::new(),
                assets: vec![asset_id],
            },
        );
    }

    /// Adds a file to the published release with this tag, as a crash after uploading it leaves it.
    pub fn add_release_asset(&self, repo: u64, tag: &str, asset_name: &str, content: &[u8]) {
        let mut w = self.world();
        let asset_id = w.id();
        w.assets.insert(
            asset_id,
            Asset {
                id: asset_id,
                name: asset_name.into(),
                content: Bytes::copy_from_slice(content),
            },
        );
        let release = w
            .releases
            .values_mut()
            .find(|r| r.repo == repo && r.tag == tag && !r.draft)
            .unwrap_or_else(|| panic!("no release {tag}"));
        release.assets.push(asset_id);
    }

    /// A draft release with no assets, as a publish that failed before deleting its draft leaves behind.
    pub fn add_draft_release(&self, repo: u64, tag: &str) {
        let mut w = self.world();
        let id = w.id();
        w.releases.insert(
            id,
            Release {
                id,
                repo,
                tag: tag.into(),
                draft: true,
                immutable: false,
                body: String::new(),
                assets: Vec::new(),
            },
        );
    }

    /// The tags of a repository's draft releases, sorted.
    pub fn drafts(&self, repo: u64) -> Vec<String> {
        let w = self.world();
        let mut out: Vec<String> = w
            .releases
            .values()
            .filter(|r| r.repo == repo && r.draft)
            .map(|r| r.tag.clone())
            .collect();
        out.sort();
        out
    }

    /// Replaces a published asset's content, as tampering on GitHub's side would: its digest changes with it.
    pub fn replace_asset(&self, repo: u64, tag: &str, name: &str, content: &[u8]) {
        let mut w = self.world();
        let id = find_asset(&w, repo, tag, name).expect("known asset");
        w.assets.get_mut(&id).expect("asset").content = Bytes::copy_from_slice(content);
    }

    /// Removes an asset from a published release.
    pub fn remove_asset(&self, repo: u64, tag: &str, name: &str) {
        let mut w = self.world();
        let id = find_asset(&w, repo, tag, name).expect("known asset");
        w.assets.remove(&id);
        for release in w.releases.values_mut() {
            release.assets.retain(|a| *a != id);
        }
    }

    /// Makes a published release mutable, as it would be had immutable releases been off.
    /// Deletes a published release, as a repository admin can.
    pub fn delete_release(&self, repo: u64, tag: &str) {
        let mut w = self.world();
        w.releases.retain(|_, r| !(r.repo == repo && r.tag == tag));
    }

    pub fn make_release_mutable(&self, repo: u64, tag: &str) {
        let mut w = self.world();
        let release = w
            .releases
            .values_mut()
            .find(|r| r.repo == repo && r.tag == tag && !r.draft)
            .expect("known release");
        release.immutable = false;
    }

    /// The API calls made so far, as `METHOD path`.
    pub fn calls(&self) -> Vec<String> {
        self.world().calls.clone()
    }

    /// How many check-token calls (`POST /applications/{client_id}/token`) were made since the calls were cleared.
    pub fn check_token_calls(&self) -> usize {
        self.world()
            .calls
            .iter()
            .filter(|c| c.starts_with("POST /applications/") && c.ends_with("/token"))
            .count()
    }

    /// Forgets the calls made so far, for [`Self::calls`] and [`Self::peak_in_flight`] alike; a request still in
    /// flight still counts for the peak until it ends.
    pub fn clear_calls(&self) {
        let mut w = self.world();
        w.calls.clear();
        w.flights.retain(|_, flight| flight.ended.is_none());
    }

    /// Mints an Actions OIDC token, as GitHub would for a job.
    pub fn oidc_token(&self, audience: &str, claims: &Value) -> String {
        sign_oidc(&self.oidc_issuer(), audience, claims)
    }

    /// Standard claims for a workflow run in `repository`, started by pushing a tag. The actor is
    /// [`ACTIONS_ACTOR`], a user this gives push access to the repository.
    pub fn actions_claims(
        &self,
        org: &Org,
        repository: &str,
        repository_id: u64,
        workflow: &str,
    ) -> Value {
        let existing = self
            .world()
            .users
            .iter()
            .find(|(_, u)| u.login == ACTIONS_ACTOR)
            .map(|(token, _)| token.clone());
        let token = existing.unwrap_or_else(|| self.add_user(ACTIONS_ACTOR, "ghu_", &[]));
        let actor_id = {
            let mut w = self.world();
            let user = w.users.get_mut(&token).expect("the actor");
            user.repos.insert(repository_id, true);
            user.id
        };
        Self::actions_claims_for(
            org,
            repository,
            repository_id,
            workflow,
            (ACTIONS_ACTOR, actor_id),
            "push",
        )
    }

    /// Claims for a workflow run in `repository`, started by `actor` (login and user ID) with `event`.
    pub fn actions_claims_for(
        org: &Org,
        repository: &str,
        repository_id: u64,
        workflow: &str,
        (actor, actor_id): (&str, u64),
        event: &str,
    ) -> Value {
        json!({
            "repository": repository,
            "repository_id": repository_id.to_string(),
            "repository_owner": org.login,
            "repository_owner_id": org.id.to_string(),
            "job_workflow_ref": format!("{repository}/.github/workflows/{workflow}@refs/tags/v1"),
            "run_id": "42",
            "run_attempt": "1",
            "sha": "deadbeef",
            "ref": "refs/tags/v1",
            "ref_type": "tag",
            "sub": format!("repo:{repository}:ref:refs/tags/v1"),
            "actor": actor,
            "actor_id": actor_id.to_string(),
            "event_name": event,
        })
    }

    /// Sets the claims the fake Actions runtime puts in tokens requested at [`Self::actions_token_url`].
    pub fn set_actions_claims(&self, claims: Value) {
        self.world().actions_claims = claims;
    }

    /// Makes the device flow sign in as the user holding `token`.
    /// Makes the next `count` OIDC token requests from the fake Actions runtime fail with 504.
    /// The next request whose path contains `path_part` gets this answer instead, as GitHub's rate limits and
    /// outages answer. Queued faults for the same path are used in order.
    pub fn fail_next(&self, path_part: &str, status: u16, headers: &[(&str, &str)], body: &str) {
        self.world()
            .faults
            .push(Fault::new(path_part, status, headers, body, Some(1)));
    }

    /// Every request whose path contains `path_part` (`""` for every path) gets this answer instead, until
    /// [`Self::clear_faults`], as a GitHub outage answers. A fault queued earlier for the same path answers first.
    pub fn fail_every(&self, path_part: &str, status: u16, headers: &[(&str, &str)], body: &str) {
        self.world()
            .faults
            .push(Fault::new(path_part, status, headers, body, None));
    }

    /// Drops every queued fault: requests are answered as normal again.
    pub fn clear_faults(&self) {
        self.world().faults.clear();
    }

    /// Every request whose path contains `path_part` waits at the fake, counted as in flight, until the returned hold
    /// is released or dropped.
    pub fn hold(&self, path_part: &str) -> Hold {
        let gate = std::sync::Arc::new(HoldGate {
            path_part: path_part.into(),
            held: tokio::sync::watch::Sender::new(0),
            released: tokio::sync::watch::Sender::new(false),
        });
        let mut w = self.world();
        w.holds.retain(|gate| !gate.is_released());
        w.holds.push(std::sync::Arc::clone(&gate));
        Hold(gate)
    }

    /// Every request whose path contains `path_part` takes `delay` longer to answer, from now on.
    pub fn slow_down(&self, path_part: &str, delay: std::time::Duration) {
        self.world().delays.push((path_part.into(), delay));
    }

    /// From now on every installation and user token has `limit` calls an hour, with `remaining` of them left in its
    /// current hour; each call then spends one, as GitHub's `x-ratelimit-*` headers report.
    pub fn set_allowance(&self, remaining: u64, limit: u64) {
        let now = self.clock(&self.world());
        ratelimit::lock(&self.limits).set_budget(remaining, limit, now);
    }

    /// Moves the fake's clock on, as time passing would: rate-limit hours and minutes end by it.
    pub fn advance_clock(&self, by: Duration) {
        self.world().clock_offset += by;
    }

    /// The calls counted against `principal` so far, those its rate limits refused included.
    pub fn calls_by(&self, principal: &ratelimit::Principal) -> u64 {
        ratelimit::lock(&self.limits).calls_by(principal)
    }

    /// The calls counted against any user token so far, those its rate limits refused included.
    pub fn user_token_calls(&self) -> u64 {
        ratelimit::lock(&self.limits).user_token_calls()
    }

    /// The time the fake has spent in its handlers so far, summed over requests, a delay set with
    /// [`Self::slow_down`] left out. Requests answered at once overlap, so it can exceed the wall time they took.
    pub fn handler_time(&self) -> Duration {
        *self.answering.lock().expect("fake GitHub handler time")
    }

    /// The most requests whose path contains `path_part` that were being answered at the same time, since the fake
    /// started or [`Self::clear_calls`]; a request delayed by [`Self::slow_down`] is being answered while it waits.
    pub fn peak_in_flight(&self, path_part: &str) -> usize {
        let w = self.world();
        // Each start counts one up and each end one down; ticks are unique, so the order is total.
        let mut steps: Vec<(u64, bool)> = w
            .flights
            .iter()
            .filter(|(_, flight)| flight.path.contains(path_part))
            .flat_map(|(&began, flight)| {
                std::iter::once((began, true)).chain(flight.ended.map(|ended| (ended, false)))
            })
            .collect();
        steps.sort_unstable();
        let (mut now, mut peak) = (0usize, 0usize);
        for (_, starts) in steps {
            if starts {
                now += 1;
                peak = peak.max(now);
            } else {
                now -= 1;
            }
        }
        peak
    }

    /// Refuses every JWT of the App with this ID from now on, or accepts them again.
    pub fn set_app_refused(&self, app_id: u64, refused: bool) {
        let mut w = self.world();
        if refused {
            w.refused_apps.insert(app_id);
        } else {
            w.refused_apps.remove(&app_id);
        }
    }

    pub fn fail_actions_tokens(&self, count: u32) {
        self.world().actions_token_failures = count;
    }

    pub fn set_device_flow_user(&self, token: &str) {
        self.world().device_flow_token = Some(token.into());
    }

    /// What a job sees as `ACTIONS_ID_TOKEN_REQUEST_URL`.
    pub fn actions_token_url(&self) -> String {
        format!("{}/actions/token?api-version=2.0", self.url)
    }

    pub fn oidc_issuer(&self) -> String {
        format!("{}/oidc", self.url)
    }

    pub fn oidc_jwks_url(&self) -> String {
        format!("{}/.well-known/jwks", self.url)
    }
}

/// The `X-Hub-Signature-256` header GitHub sends with a webhook `body`, for an App's webhook `secret`.
pub fn github_webhook_signature(secret: &[u8], body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).expect("any key length");
    mac.update(body);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

/// Signs an Actions OIDC token with the fake's key, as GitHub would for a job.
pub fn sign_oidc(issuer: &str, audience: &str, claims: &Value) -> String {
    let now = now();
    let mut claims = claims.clone();
    let object = claims.as_object_mut().expect("claims are an object");
    object.insert("iss".into(), json!(issuer));
    object.insert("aud".into(), json!(audience));
    object.insert("iat".into(), json!(now));
    object.insert("exp".into(), json!(now + 300));
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some(OIDC_KID.into());
    jsonwebtoken::encode(
        &header,
        &claims,
        &EncodingKey::from_rsa_pem(OIDC_KEY.pem.as_bytes()).expect("test key"),
    )
    .expect("sign OIDC token")
}

/// The fake's published OIDC signing keys, as a JWKS document.
pub fn oidc_jwks() -> Value {
    json!({
        "keys": [{ "kty": "RSA", "alg": "RS256", "use": "sig", "kid": OIDC_KID, "n": OIDC_KEY.modulus, "e": "AQAB" }]
    })
}

/// A token signed by a key GitHub never published, as a forger would make.
pub fn forge_oidc(issuer: &str, audience: &str, claims: &Value) -> String {
    let mut claims = claims.clone();
    let object = claims.as_object_mut().expect("claims are an object");
    object.insert("iss".into(), json!(issuer));
    object.insert("aud".into(), json!(audience));
    object.insert("exp".into(), json!(now() + 300));
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some(OIDC_KID.into());
    jsonwebtoken::encode(
        &header,
        &claims,
        &EncodingKey::from_rsa_pem(app_private_key().as_bytes()).expect("test key"),
    )
    .expect("sign forged token")
}

fn find_asset(w: &World, repo: u64, tag: &str, name: &str) -> Option<u64> {
    let release = w
        .releases
        .values()
        .find(|r| r.repo == repo && r.tag == tag && !r.draft)?;
    release
        .assets
        .iter()
        .copied()
        .find(|a| w.assets[a].name == name)
}

/// Puts `content` at `path` in a repository's files, and answers its blob sha.
fn store_file(w: &mut World, repo: u64, path: &str, content: &str) -> String {
    let sha = blob_sha(content);
    w.blobs.insert(sha.clone(), content.into());
    w.repos
        .get_mut(&repo)
        .expect("known repo")
        .files
        .insert(path.into(), sha.clone());
    sha
}

/// Records `commit`, of one file, giving it its sha and date. Commits are a second apart, so their order shows in
/// their dates.
fn record_commit(w: &mut World, repo: u64, commit: Commit) {
    let n = w.id();
    let commits = &mut w.repos.get_mut(&repo).expect("known repo").commits;
    let at = commits.last().map_or(now(), |c| c.at + 1);
    let sha = Sha256::digest(format!("{repo} {n} {} {}", commit.path, commit.message));
    commits.push(Commit {
        sha: hex::encode(sha)[..40].to_owned(),
        at,
        ..commit
    });
}

/// Unix seconds as GitHub writes dates: `2026-09-27T14:20:01Z`.
fn rfc3339(secs: u64) -> String {
    // Howard Hinnant's days-to-civil algorithm.
    let days = (secs / 86_400) as i64 + 719_468;
    let era = days.div_euclid(146_097);
    let doe = days.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let time = secs % 86_400;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        time / 3600,
        time % 3600 / 60,
        time % 60
    )
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs()
}

// --- Website sign-in: the web flow, organisation membership and App installation per organisation ---

#[derive(Default)]
struct Web {
    /// Installations of organisations that have not installed that App (yet).
    uninstalled: HashSet<u64>,
    /// Installations their organisation has suspended: listed, but refused tokens.
    suspended: HashSet<u64>,
    /// User ID → (organisation ID, role).
    memberships: HashMap<u64, Vec<(u64, String)>>,
    /// Web flow code → the user token it exchanges for.
    codes: HashMap<String, String>,
    /// Organisation ID → the IDs of the users added with [`FakeGitHub::add_member`], written with `memberships`.
    members: HashMap<u64, HashSet<u64>>,
    /// Organisation ID → members beyond the users added with [`FakeGitHub::add_member`].
    other_members: HashMap<u64, u64>,
    /// Organisation ID → the repositories its storage App installation was given, when not its storage repository.
    storage_selection: HashMap<u64, StorageSelection>,
}

/// The repositories an organisation's storage App installation can see, as its admin chose them on GitHub.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StorageSelection {
    /// Only the storage repository, as the setup checklist asks.
    #[default]
    StorageRepo,
    /// Selected repositories, with none selected.
    NoRepository,
    /// All of the organisation's repositories.
    AllRepositories,
    /// Selected repositories, with this one alone selected, whichever it is.
    Repo(u64),
}

impl FakeGitHub {
    /// Adds an organisation that has installed neither App, with an empty repository meant for storage.
    pub fn add_org_without_apps(&self, login: &str) -> Org {
        let mut w = self.world();
        let org = Org {
            id: w.id(),
            login: login.into(),
            reader_installation: w.id(),
            storage_installation: w.id(),
            storage_repo: w.id(),
            personal: false,
        };
        w.insert_repo(Repo {
            id: org.storage_repo,
            owner_id: org.id,
            owner: login.into(),
            name: "crates-store".into(),
            immutable_releases: true,
            ..Repo::default()
        });
        w.web.uninstalled.insert(org.reader_installation);
        w.web.uninstalled.insert(org.storage_installation);
        w.insert_org(org.clone());
        org
    }

    /// The personal account of the user holding `token`, with a `crates-store` repository they own, as its admin.
    /// Neither App is installed yet (see [`Self::install_app`]).
    pub fn add_personal_account(&self, token: &str) -> Org {
        let mut w = self.world();
        let (id, login) = {
            let user = &w.users[token];
            (user.id, user.login.clone())
        };
        let org = Org {
            id,
            login: login.clone(),
            reader_installation: w.id(),
            storage_installation: w.id(),
            storage_repo: w.id(),
            personal: true,
        };
        w.insert_repo(Repo {
            id: org.storage_repo,
            owner_id: id,
            owner: login,
            name: "crates-store".into(),
            immutable_releases: true,
            ..Repo::default()
        });
        // As on GitHub, the account that owns a personal repository is its admin.
        let user = w.users.get_mut(token).expect("the user exists");
        user.repos.insert(org.storage_repo, true);
        user.roles.insert(org.storage_repo, "admin".into());
        w.web.uninstalled.insert(org.reader_installation);
        w.web.uninstalled.insert(org.storage_installation);
        w.insert_org(org.clone());
        org
    }

    pub fn install_app(&self, org: &Org, app_id: u64) {
        self.world()
            .web
            .uninstalled
            .remove(&installation_of(org, app_id));
    }

    /// Removes one of our Apps from `org`, as its admin can: GitHub no longer lists the installation.
    pub fn uninstall_app(&self, org: &Org, app_id: u64) {
        self.world()
            .web
            .uninstalled
            .insert(installation_of(org, app_id));
    }

    /// Suspends one of our Apps in `org`, as its admin can: GitHub still lists the installation, marked
    /// `suspended_at`, and refuses its tokens.
    pub fn suspend_app(&self, org: &Org, app_id: u64) {
        self.world()
            .web
            .suspended
            .insert(installation_of(org, app_id));
    }

    /// Changes which repositories `org`'s storage App installation can see.
    pub fn set_storage_selection(&self, org: &Org, selection: StorageSelection) {
        self.world().web.storage_selection.insert(org.id, selection);
    }

    /// Makes the user holding `token` a member of `org` with `role` (`admin` or `member`).
    pub fn add_member(&self, token: &str, org: &Org, role: &str) {
        let mut w = self.world();
        let user = w.users[token].id;
        w.web
            .memberships
            .entry(user)
            .or_default()
            .push((org.id, role.into()));
        w.web.members.entry(org.id).or_default().insert(user);
    }

    /// Another token of the same kind for the same user, as when they sign in on a second device.
    pub fn another_token(&self, token: &str) -> String {
        let mut w = self.world();
        let user = w.users[token].clone();
        let prefix = if user.app.is_some() { "ghu_" } else { "gho_" };
        let another = format!("{prefix}{}{}", user.login, w.id());
        w.users.insert(another.clone(), user);
        another
    }

    /// Adds members to `org` who have no token here, as people join the organisation.
    pub fn add_org_members(&self, org: &Org, count: u64) {
        *self.world().web.other_members.entry(org.id).or_default() += count;
    }

    /// Removes members added with [`Self::add_org_members`], as people leave the organisation.
    pub fn remove_org_members(&self, org: &Org, count: u64) {
        let mut w = self.world();
        let members = w.web.other_members.entry(org.id).or_default();
        *members = members
            .checked_sub(count)
            .expect("enough members to remove");
    }

    /// A code that the web flow exchanges for `token`, as GitHub hands to the callback after the user approves.
    pub fn web_flow_code(&self, token: &str) -> String {
        let mut w = self.world();
        let code = format!("code-{}", w.id());
        w.web.codes.insert(code.clone(), token.into());
        code
    }
}

fn web_routes() -> Router<FakeGitHub> {
    Router::new()
        .route("/user/orgs", get(user_orgs))
        .route("/user/memberships/orgs/{org}", get(user_membership))
        .route("/orgs/{org}/installation", get(org_installation))
        .route("/users/{login}/installation", get(user_installation))
        .route("/orgs/{org}/members", get(org_members))
}

/// An organisation's members, for the reader App's installation on it (which has Members read).
async fn org_members(
    State(fake): State<FakeGitHub>,
    headers: HeaderMap,
    Path(org): Path<String>,
    Query(page): Query<Page>,
) -> Response {
    let w = fake.world();
    let installation = match principal(&w, &headers) {
        Ok(Principal::Installation(i)) => i,
        Ok(_) => return error(StatusCode::FORBIDDEN, "needs an installation token"),
        Err(e) => return e,
    };
    let org = match installation_app(&w, installation) {
        Some((READER_APP_ID, o)) if o.login.eq_ignore_ascii_case(&org) => o.id,
        _ => {
            return error(
                StatusCode::FORBIDDEN,
                "Resource not accessible by integration",
            );
        }
    };
    let mut members: Vec<Value> = w
        .users
        .values()
        .filter(|u| {
            w.web
                .memberships
                .get(&u.id)
                .is_some_and(|m| m.iter().any(|(o, _)| *o == org))
        })
        .map(|u| json!({ "login": u.login, "id": u.id }))
        .collect();
    members.sort_by_key(|m| m["id"].as_u64());
    let others = w.web.other_members.get(&org).copied().unwrap_or_default();
    members.extend(
        (0..others).map(|i| json!({ "login": format!("member-{i}"), "id": 1_000_000 + i })),
    );
    Json(paginate(&members, &page)).into_response()
}

fn org_json(org: &Org) -> Value {
    json!({ "id": org.id, "login": org.login, "avatar_url": format!("https://avatars.githubusercontent.com/u/{}", org.id) })
}

fn user_memberships(
    w: &World,
    headers: &HeaderMap,
) -> Result<(User, Vec<(Org, String)>), Response> {
    let Principal::User(user) = principal(w, headers)? else {
        return Err(error(StatusCode::FORBIDDEN, "needs a user token"));
    };
    let memberships = w
        .web
        .memberships
        .get(&user.id)
        .into_iter()
        .flatten()
        .filter_map(|(org, role)| Some((w.org(*org)?.clone(), role.clone())))
        .collect();
    Ok((user, memberships))
}

async fn user_orgs(
    State(fake): State<FakeGitHub>,
    headers: HeaderMap,
    Query(page): Query<Page>,
) -> Response {
    let w = fake.world();
    match user_memberships(&w, &headers) {
        Ok((_, memberships)) => {
            let orgs: Vec<Value> = memberships.iter().map(|(org, _)| org_json(org)).collect();
            Json(paginate(&orgs, &page)).into_response()
        }
        Err(e) => e,
    }
}

async fn user_membership(
    State(fake): State<FakeGitHub>,
    headers: HeaderMap,
    Path(org): Path<String>,
) -> Response {
    let w = fake.world();
    let (user, memberships) = match user_memberships(&w, &headers) {
        Ok(m) => m,
        Err(e) => return e,
    };
    match memberships
        .iter()
        .find(|(o, _)| o.login.eq_ignore_ascii_case(&org))
    {
        Some((org, role)) => Json(json!({
            "state": "active",
            "role": role,
            "organization": org_json(org),
            "user": { "login": user.login, "id": user.id },
        }))
        .into_response(),
        None => error(StatusCode::NOT_FOUND, "Not Found"),
    }
}

async fn org_installation(
    State(fake): State<FakeGitHub>,
    headers: HeaderMap,
    Path(org): Path<String>,
) -> Response {
    account_installation(&fake, &headers, &org, false)
}

async fn user_installation(
    State(fake): State<FakeGitHub>,
    headers: HeaderMap,
    Path(login): Path<String>,
) -> Response {
    account_installation(&fake, &headers, &login, true)
}

fn installation_of(org: &Org, app_id: u64) -> u64 {
    if app_id == READER_APP_ID {
        org.reader_installation
    } else {
        org.storage_installation
    }
}

fn account_json(o: &Org) -> Value {
    json!({ "login": o.login, "id": o.id, "type": if o.personal { "User" } else { "Organization" } })
}

/// When every installation was made: one time for all, so that of two installations the one made first is the one
/// with the lower ID, as on GitHub.
const INSTALLED_AT: &str = "2026-01-01T00:00:00Z";

fn installation_json(w: &World, id: u64, o: &Org) -> Value {
    let suspended_at = w.web.suspended.contains(&id).then_some(INSTALLED_AT);
    json!({
        "id": id,
        "account": account_json(o),
        "created_at": INSTALLED_AT,
        "suspended_at": suspended_at,
    })
}

/// `/orgs/{org}/installation` finds organisations only, and `/users/{login}/installation` personal accounts.
fn account_installation(
    fake: &FakeGitHub,
    headers: &HeaderMap,
    org: &str,
    personal: bool,
) -> Response {
    let w = fake.world();
    let app = match principal(&w, headers) {
        Ok(Principal::App(app)) => app,
        Ok(_) => return error(StatusCode::FORBIDDEN, "needs an App JWT"),
        Err(e) => return e,
    };
    let installation = w
        .org_by_login
        .get(&(personal, org.to_ascii_lowercase()))
        .map(|&at| {
            let o = &w.orgs[at];
            let id = if app == READER_APP_ID {
                o.reader_installation
            } else {
                o.storage_installation
            };
            (id, o)
        });
    match installation {
        Some((id, o)) if !w.web.uninstalled.contains(&id) => {
            Json(installation_json(&w, id, o)).into_response()
        }
        _ => error(StatusCode::NOT_FOUND, "Not Found"),
    }
}

/// The web flow's code exchange: `POST /login/oauth/access_token` with the App's client secret and a code.
fn web_flow_token(w: &mut World, form: &AccessTokenForm, code: &str) -> Response {
    if form.client_secret.as_deref() != Some(READER_CLIENT_SECRET) {
        return Json(json!({ "error": "incorrect_client_credentials" })).into_response();
    }
    match w.web.codes.remove(code) {
        Some(token) => Json(json!({
            "access_token": token,
            "expires_in": 28800,
            "refresh_token": format!("ghr_{}", w.id()),
            "token_type": "bearer",
        }))
        .into_response(),
        None => Json(json!({ "error": "bad_verification_code" })).into_response(),
    }
}

/// `DELETE /applications/{client_id}/grant`, with the App's client credentials: revokes every reader App token of
/// the user behind `access_token`, and their refresh tokens. Other users' tokens, and the user's other kinds of
/// token, keep working.
async fn revoke_grant(
    State(fake): State<FakeGitHub>,
    Path(client_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !reader_client_credentials(&client_id, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Bad credentials");
    }
    let mut w = fake.world();
    w.calls
        .push(format!("DELETE /applications/{client_id}/grant"));
    let Some(user_id) = body["access_token"]
        .as_str()
        .and_then(|t| w.users.get(t))
        .filter(|u| u.app.is_some())
        .map(|u| u.id)
    else {
        return error(StatusCode::NOT_FOUND, "Not Found");
    };
    w.users.retain(|_, u| !(u.app.is_some() && u.id == user_id));
    let users = &w.users;
    let live: HashSet<String> = users.keys().cloned().collect();
    w.refresh_tokens.retain(|_, token| live.contains(token));
    StatusCode::NO_CONTENT.into_response()
}

/// `DELETE /applications/{client_id}/token`, with the App's client credentials: revokes `access_token` alone, when it
/// was issued to that App. The user's other tokens and the refresh tokens keep working.
async fn revoke_token(
    State(fake): State<FakeGitHub>,
    Path(client_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !reader_client_credentials(&client_id, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Bad credentials");
    }
    let mut w = fake.world();
    let issued = body["access_token"].as_str().filter(|t| {
        w.users
            .get(*t)
            .is_some_and(|u| u.app.as_deref() == Some(client_id.as_str()))
    });
    let Some(token) = issued.map(str::to_owned) else {
        return error(StatusCode::NOT_FOUND, "Not Found");
    };
    w.users.remove(&token);
    StatusCode::NO_CONTENT.into_response()
}

/// `POST /applications/{client_id}/token`, with the App's client credentials: answers the token when it was issued to
/// that App, and 404 when it was not, or is not known.
async fn check_token(
    State(fake): State<FakeGitHub>,
    Path(client_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !reader_client_credentials(&client_id, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Bad credentials");
    }
    let w = fake.world();
    let Some(user) = body["access_token"]
        .as_str()
        .and_then(|t| w.users.get(t))
        .filter(|u| u.app.as_deref() == Some(client_id.as_str()))
    else {
        return error(StatusCode::NOT_FOUND, "Not Found");
    };
    Json(json!({
        "token": body["access_token"],
        "app": { "client_id": client_id },
        "user": { "id": user.id, "login": user.login },
    }))
    .into_response()
}

/// Whether a request to `/applications/{client_id}/…` carries the reader App's client credentials, as basic auth.
fn reader_client_credentials(client_id: &str, headers: &HeaderMap) -> bool {
    let expected = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD
            .encode(format!("{READER_CLIENT_ID}:{READER_CLIENT_SECRET}"))
    );
    client_id == READER_CLIENT_ID
        && headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            == Some(&expected)
}

// --- The HTTP side ---

enum Principal {
    App(u64),
    Installation(u64),
    User(User),
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "message": message }))).into_response()
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
}

/// Who a request's token names, borrowed from the world.
enum Caller<'w> {
    App(u64),
    Installation(u64),
    User(&'w User),
}

/// Why the fake refuses a request's token, as GitHub would.
enum Refused {
    Missing,
    SsoBlocked,
    BadJwt,
    BadCredentials,
}

impl Refused {
    fn response(self) -> Response {
        match self {
            Refused::Missing => error(StatusCode::UNAUTHORIZED, "Requires authentication"),
            Refused::SsoBlocked => {
                let mut response = error(
                    StatusCode::FORBIDDEN,
                    "Resource protected by organization SAML enforcement.",
                );
                response.headers_mut().insert(
                    "x-github-sso",
                    "required; url=https://github.com/orgs/acme/sso?authorization_request=abc"
                        .parse()
                        .expect("header"),
                );
                response
            }
            Refused::BadJwt => error(
                StatusCode::UNAUTHORIZED,
                "A JSON web token could not be decoded",
            ),
            Refused::BadCredentials => error(StatusCode::UNAUTHORIZED, "Bad credentials"),
        }
    }
}

impl World {
    fn issue_installation_token(&mut self, installation: u64) -> String {
        let token = format!("ghs_installation_{installation}_{}", self.id());
        self.installation_tokens.insert(token.clone(), installation);
        token
    }
}

fn caller<'w>(w: &'w World, headers: &HeaderMap) -> Result<Caller<'w>, Refused> {
    let token = bearer(headers).ok_or(Refused::Missing)?;
    if let Some(&installation) = w.installation_tokens.get(token) {
        return Ok(Caller::Installation(installation));
    }
    if let Some(user) = w.users.get(token) {
        return if user.sso_blocked {
            Err(Refused::SsoBlocked)
        } else {
            Ok(Caller::User(user))
        };
    }
    if token.starts_with("eyJ") {
        // An App JWT, taken as GitHub takes one: signed with the App's key and not expired.
        #[derive(Deserialize)]
        struct AppClaims {
            iss: String,
        }
        let mut validation = jsonwebtoken::Validation::new(Algorithm::RS256);
        validation.validate_aud = false;
        let claims = jsonwebtoken::decode::<AppClaims>(token, &APP_KEY.public(), &validation);
        if let Some(app) = claims.ok().and_then(|c| c.claims.iss.parse::<u64>().ok()) {
            if w.refused_apps.contains(&app) {
                return Err(Refused::BadJwt);
            }
            return Ok(Caller::App(app));
        }
    }
    Err(Refused::BadCredentials)
}

fn principal(w: &World, headers: &HeaderMap) -> Result<Principal, Response> {
    Ok(match caller(w, headers).map_err(Refused::response)? {
        Caller::App(app) => Principal::App(app),
        Caller::Installation(installation) => Principal::Installation(installation),
        Caller::User(user) => Principal::User(user.clone()),
    })
}

/// A request GitHub counts against a principal's rate limits.
struct Counted {
    principal: ratelimit::Principal,
    hourly: u64,
    /// The kind and ID GitHub names when the hour's budget is spent.
    account: (&'static str, u64),
}

/// What a request counts against: its installation or user token. App JWTs and unauthenticated requests count
/// against nothing, as on GitHub; a token the fake refuses is answered by its handler, uncounted.
fn counted(w: &World, headers: &HeaderMap) -> Option<Counted> {
    let token = bearer(headers)?;
    match caller(w, headers).ok()? {
        Caller::Installation(i) => {
            let users = installation_app(w, i).map_or(0, |(_, org)| {
                let added = w.web.members.get(&org.id).map_or(0, HashSet::len) as u64;
                added
                    + w.web
                        .other_members
                        .get(&org.id)
                        .copied()
                        .unwrap_or_default()
            });
            Some(Counted {
                principal: ratelimit::Principal::Installation(i),
                hourly: ratelimit::installation_limit(installation_repos(w, i).len(), users),
                account: ("installation", i),
            })
        }
        Caller::User(user) => Some(Counted {
            principal: ratelimit::Principal::UserToken(token.to_owned()),
            hourly: ratelimit::USER_TOKEN_LIMIT,
            account: ("user", user.id),
        }),
        Caller::App(_) => None,
    }
}

/// Whole seconds, rounded up.
fn whole_secs(d: Duration) -> u64 {
    d.as_secs() + u64::from(d.subsec_nanos() > 0)
}

/// GitHub's `x-ratelimit-*` headers, where the answer does not already carry them.
fn write_allowance(headers: &mut HeaderMap, limit: u64, remaining: u64, used: u64, reset: u64) {
    for (name, value) in [
        ("x-ratelimit-limit", limit),
        ("x-ratelimit-remaining", remaining),
        ("x-ratelimit-used", used),
        ("x-ratelimit-reset", reset),
    ] {
        headers.entry(name).or_insert(value.into());
    }
}

/// GitHub's answer to a request its rate limits refuse.
fn refusal(fake: &FakeGitHub, (kind, id): (&str, u64), admit: Admit) -> Option<Response> {
    match admit {
        Admit::Allowed { .. } => None,
        Admit::Primary { limit, reset_at } => {
            let mut response = error(
                StatusCode::FORBIDDEN,
                &format!("API rate limit exceeded for {kind} ID {id}."),
            );
            write_allowance(response.headers_mut(), limit, 0, limit, fake.unix(reset_at));
            Some(response)
        }
        Admit::Secondary { retry_after } => {
            let mut response = error(
                StatusCode::FORBIDDEN,
                "You have exceeded a secondary rate limit",
            );
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, whole_secs(retry_after).max(1).into());
            Some(response)
        }
    }
}

fn installation_app(w: &World, installation: u64) -> Option<(u64, &Org)> {
    w.installations
        .get(&installation)
        .map(|&(app, at)| (app, &w.orgs[at]))
}

/// The repositories an installation covers, borrowed from the world: the owner's, or the one its selection names.
enum Covered<'w> {
    Owned(Option<&'w BTreeSet<u64>>),
    Selected(Option<u64>),
}

impl Covered<'_> {
    fn len(&self) -> u64 {
        match self {
            Covered::Owned(ids) => ids.map_or(0, |ids| ids.len() as u64),
            Covered::Selected(id) => u64::from(id.is_some()),
        }
    }

    fn contains(&self, repo: u64) -> bool {
        match self {
            Covered::Owned(ids) => ids.is_some_and(|ids| ids.contains(&repo)),
            Covered::Selected(id) => *id == Some(repo),
        }
    }

    /// In ID order.
    fn iter(&self) -> impl Iterator<Item = u64> + '_ {
        let (owned, selected) = match *self {
            Covered::Owned(ids) => (ids, None),
            Covered::Selected(id) => (None, id),
        };
        owned.into_iter().flatten().copied().chain(selected)
    }
}

/// The repositories an installation covers: the storage App those of its [`StorageSelection`]; the reader App all.
fn installation_repos(w: &World, installation: u64) -> Covered<'_> {
    let Some((app, org)) = installation_app(w, installation) else {
        return Covered::Selected(None);
    };
    if app == STORAGE_APP_ID {
        match w
            .web
            .storage_selection
            .get(&org.id)
            .copied()
            .unwrap_or_default()
        {
            StorageSelection::StorageRepo => return Covered::Selected(Some(org.storage_repo)),
            StorageSelection::NoRepository => return Covered::Selected(None),
            StorageSelection::Repo(id) => return Covered::Selected(Some(id)),
            StorageSelection::AllRepositories => {}
        }
    }
    Covered::Owned(w.repos_by_owner.get(&org.id))
}

fn repo_json(repo: &Repo, permissions: Option<(bool, bool)>) -> Value {
    let mut value = json!({
        "id": repo.id,
        "name": repo.name,
        "full_name": format!("{}/{}", repo.owner, repo.name),
        "owner": { "login": repo.owner, "id": repo.owner_id },
        "default_branch": "main",
    });
    if let Some((pull, push)) = permissions {
        value["permissions"] = json!({ "pull": pull, "push": push, "admin": false });
    }
    value
}

fn find_repo(w: &World, owner: &str, name: &str) -> Option<u64> {
    w.repo_by_name
        .get(&(owner.to_owned(), name.to_owned()))
        .copied()
}

/// Checks that an installation token can use a repository.
fn storage_access(
    w: &World,
    headers: &HeaderMap,
    owner: &str,
    name: &str,
) -> Result<(u64, u64), Response> {
    let repo =
        find_repo(w, owner, name).ok_or_else(|| error(StatusCode::NOT_FOUND, "Not Found"))?;
    match principal(w, headers)? {
        Principal::Installation(i) if installation_repos(w, i).contains(repo) => Ok((repo, i)),
        _ => Err(error(StatusCode::NOT_FOUND, "Not Found")),
    }
}

fn release_json(w: &World, fake_url: &str, r: &Release) -> Value {
    let repo = &w.repos[&r.repo];
    json!({
        "id": r.id,
        "tag_name": r.tag,
        "draft": r.draft,
        "immutable": r.immutable,
        "body": r.body,
        "upload_url": format!("{fake_url}/uploads/repos/{}/{}/releases/{}/assets{{?name,label}}", repo.owner, repo.name, r.id),
        "assets": r.assets.iter().map(|a| asset_json(&w.assets[a])).collect::<Vec<_>>(),
    })
}

fn asset_json(a: &Asset) -> Value {
    json!({
        "id": a.id,
        "name": a.name,
        "size": a.content.len(),
        "digest": format!("sha256:{}", hex::encode(Sha256::digest(&a.content))),
    })
}

#[derive(Deserialize)]
struct Page {
    page: Option<usize>,
    per_page: Option<usize>,
}

fn paginate<T: Clone>(items: &[T], page: &Page) -> Vec<T> {
    let per_page = page.per_page.unwrap_or(30);
    let start = (page.page.unwrap_or(1) - 1) * per_page;
    items.iter().skip(start).take(per_page).cloned().collect()
}

fn router(fake: FakeGitHub) -> Router {
    Router::new()
        .route("/app/installations", get(app_installations))
        .route("/app/installations/{id}/access_tokens", post(access_token))
        .route("/installation/repositories", get(installation_repositories))
        .route("/user", get(user))
        .route(
            "/user/installations/{id}/repositories",
            get(user_installation_repositories),
        )
        .route("/repositories/{id}", get(repository_by_id))
        .route(
            "/repositories/{id}/collaborators/{username}/permission",
            get(collaborator_permission_by_id),
        )
        .route("/repos/{owner}/{repo}", get(repository_by_name))
        .route("/repos/{owner}/{repo}/git/trees/{branch}", get(tree))
        .route("/repos/{owner}/{repo}/git/blobs/{sha}", get(blob))
        .route("/repos/{owner}/{repo}/tarball/{branch}", get(tarball))
        .route(
            "/codeload/{owner}/{repo}/legacy.tar.gz/{branch}",
            get(codeload),
        )
        .route(
            "/repos/{owner}/{repo}/contents/{*path}",
            get(get_contents).put(put_contents),
        )
        .route("/repos/{owner}/{repo}/commits", get(list_commits))
        .route("/repos/{owner}/{repo}/collaborators", get(collaborators))
        .route(
            "/repos/{owner}/{repo}/collaborators/{username}/permission",
            get(collaborator_permission),
        )
        .route(
            "/repos/{owner}/{repo}/releases",
            get(list_releases).post(create_release),
        )
        .route(
            "/repos/{owner}/{repo}/releases/tags/{tag}",
            get(release_by_tag),
        )
        .route(
            "/repos/{owner}/{repo}/releases/{id}",
            patch(update_release).delete(delete_release),
        )
        .route(
            "/repos/{owner}/{repo}/releases/assets/{id}",
            get(download_asset),
        )
        .route(
            "/uploads/repos/{owner}/{repo}/releases/{id}/assets",
            // GitHub takes release assets up to 2 GiB; axum's default limit would refuse any past 2 MB.
            post(upload_asset).layer(DefaultBodyLimit::disable()),
        )
        .route("/signed/{id}", get(signed_download))
        .route("/.well-known/jwks", get(jwks))
        .route("/actions/token", get(actions_token))
        .route("/api/v1/crates", get(crates_io_search))
        .route("/api/v1/crates/{name}", get(crates_io_crate))
        .route("/login/device/code", post(device_code))
        .route("/login/oauth/access_token", post(oauth_access_token))
        .route("/applications/{client_id}/grant", delete(revoke_grant))
        .route(
            "/applications/{client_id}/token",
            post(check_token).delete(revoke_token),
        )
        .merge(web_routes())
        .layer(axum::middleware::from_fn_with_state(
            fake.clone(),
            record_call,
        ))
        .with_state(fake)
}

async fn record_call(
    State(fake): State<FakeGitHub>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let call = format!("{} {}", request.method(), request.uri().path());
    let (allowed, fault, delay, began, gates) = {
        let mut w = fake.world();
        w.calls.push(call);
        let mut allowed = None;
        if let Some(counted) = counted(&w, request.headers()) {
            let (admit, in_flight) = RateLimits::admit_shared(
                &fake.limits,
                counted.principal,
                counted.hourly,
                request.method(),
                fake.clock(&w),
            );
            if let Some(refused) = refusal(&fake, counted.account, admit) {
                return refused;
            }
            allowed = Some((admit, in_flight));
        }
        let path = request.uri().path();
        let delay = w
            .delays
            .iter()
            .filter(|(part, _)| path.contains(part.as_str()))
            .map(|(_, d)| *d)
            .sum::<Duration>();
        let fault = take_fault(&mut w.faults, path);
        let began = w.flight_clock;
        w.flight_clock += 1;
        w.flights.insert(
            began,
            Flight {
                path: path.to_owned(),
                ended: None,
            },
        );
        let gates: Vec<_> = w
            .holds
            .iter()
            .filter(|gate| path.contains(&gate.path_part) && !gate.is_released())
            .cloned()
            .collect();
        for gate in &gates {
            gate.held.send_modify(|held| *held += 1);
        }
        (allowed, fault, delay, began, gates)
    };
    let _in_flight = InFlight { fake: &fake, began };
    for gate in gates {
        let mut released = gate.released.subscribe();
        // `gate` keeps the sender, so the channel can't close.
        drop(
            released
                .wait_for(|&released| released)
                .await
                .expect("a hold's gate lives"),
        );
    }
    tokio::time::sleep(delay).await;
    let answering = Instant::now();
    let mut response = match fault {
        Some(fault) => {
            let mut response = (fault.status, fault.body).into_response();
            for (name, value) in fault.headers {
                response.headers_mut().insert(
                    header::HeaderName::try_from(name).expect("a header name"),
                    value.parse().expect("a header value"),
                );
            }
            response
        }
        None => next.run(request).await,
    };
    *fake.answering.lock().expect("fake GitHub handler time") += answering.elapsed();
    // The request stays in flight until its answer is made, and its guard dropped with `allowed` below.
    if let Some((
        Admit::Allowed {
            limit,
            remaining,
            used,
            reset_at,
        },
        _in_flight,
    )) = allowed
    {
        write_allowance(
            response.headers_mut(),
            limit,
            remaining,
            used,
            fake.unix(reset_at),
        );
    }
    response
}

async fn app_installations(
    State(fake): State<FakeGitHub>,
    headers: HeaderMap,
    Query(page): Query<Page>,
) -> Response {
    let w = fake.world();
    let app = match principal(&w, &headers) {
        Ok(Principal::App(app)) => app,
        Ok(_) => return error(StatusCode::FORBIDDEN, "needs an App JWT"),
        Err(e) => return e,
    };
    let all: Vec<Value> = w
        .orgs
        .iter()
        .map(|o| {
            let id = if app == READER_APP_ID {
                o.reader_installation
            } else {
                o.storage_installation
            };
            (id, o)
        })
        .filter(|(id, _)| !w.web.uninstalled.contains(id))
        .map(|(id, o)| installation_json(&w, id, o))
        .collect();
    Json(paginate(&all, &page)).into_response()
}

async fn access_token(
    State(fake): State<FakeGitHub>,
    headers: HeaderMap,
    Path(id): Path<u64>,
) -> Response {
    let mut w = fake.world();
    let app = match principal(&w, &headers) {
        Ok(Principal::App(app)) => app,
        Ok(_) => return error(StatusCode::FORBIDDEN, "needs an App JWT"),
        Err(e) => return e,
    };
    if installation_app(&w, id).map(|(a, _)| a) != Some(app) {
        return error(StatusCode::NOT_FOUND, "Not Found");
    }
    if w.web.suspended.contains(&id) {
        return error(
            StatusCode::FORBIDDEN,
            "This installation has been suspended",
        );
    }
    let token = w.issue_installation_token(id);
    (
        StatusCode::CREATED,
        Json(json!({ "token": token, "expires_at": "2099-01-01T00:00:00Z" })),
    )
        .into_response()
}

async fn installation_repositories(
    State(fake): State<FakeGitHub>,
    headers: HeaderMap,
    Query(page): Query<Page>,
) -> Response {
    let w = fake.world();
    let installation = match principal(&w, &headers) {
        Ok(Principal::Installation(i)) => i,
        Ok(_) => return error(StatusCode::FORBIDDEN, "needs an installation token"),
        Err(e) => return e,
    };
    let covered = installation_repos(&w, installation);
    let selection = match covered {
        Covered::Owned(_) => "all",
        Covered::Selected(_) => "selected",
    };
    let repos: Vec<Value> = covered
        .iter()
        .map(|id| repo_json(&w.repos[&id], None))
        .collect();
    Json(json!({
        "total_count": repos.len(),
        "repository_selection": selection,
        "repositories": paginate(&repos, &page),
    }))
    .into_response()
}

async fn user(State(fake): State<FakeGitHub>, headers: HeaderMap) -> Response {
    let w = fake.world();
    match principal(&w, &headers) {
        Ok(Principal::User(u)) => Json(json!({ "id": u.id, "login": u.login })).into_response(),
        Ok(_) => error(StatusCode::FORBIDDEN, "needs a user token"),
        Err(e) => e,
    }
}

async fn user_installation_repositories(
    State(fake): State<FakeGitHub>,
    headers: HeaderMap,
    Path(id): Path<u64>,
    Query(page): Query<Page>,
) -> Response {
    let w = fake.world();
    let user = match principal(&w, &headers) {
        Ok(Principal::User(u)) if u.app.is_some() => u,
        Ok(_) => return error(StatusCode::FORBIDDEN, "needs a GitHub App user token"),
        Err(e) => return e,
    };
    let repos: Vec<Value> = installation_repos(&w, id)
        .iter()
        .filter_map(|r| {
            user.repos.get(&r).map(|push| {
                let permissions = (!w.omit_repository_permissions).then_some((true, *push));
                repo_json(&w.repos[&r], permissions)
            })
        })
        .collect();
    if repos.is_empty() {
        return error(StatusCode::NOT_FOUND, "Not Found");
    }
    Json(json!({ "total_count": repos.len(), "repositories": paginate(&repos, &page) }))
        .into_response()
}

async fn repository_by_name(
    State(fake): State<FakeGitHub>,
    headers: HeaderMap,
    Path((owner, name)): Path<(String, String)>,
) -> Response {
    let id = find_repo(&fake.world(), &owner, &name);
    match id {
        Some(id) => repository_by_id(State(fake), headers, Path(id)).await,
        None => error(StatusCode::NOT_FOUND, "Not Found"),
    }
}

async fn repository_by_id(
    State(fake): State<FakeGitHub>,
    headers: HeaderMap,
    Path(id): Path<u64>,
) -> Response {
    let w = fake.world();
    let Some(repo) = w.repos.get(&id) else {
        return error(StatusCode::NOT_FOUND, "Not Found");
    };
    match principal(&w, &headers) {
        Ok(Principal::User(u)) => match u.repos.get(&id) {
            Some(push) => Json(repo_json(repo, Some((true, *push)))).into_response(),
            None => error(StatusCode::NOT_FOUND, "Not Found"),
        },
        Ok(Principal::Installation(i)) if installation_repos(&w, i).contains(id) => {
            Json(repo_json(repo, None)).into_response()
        }
        Ok(_) => error(StatusCode::NOT_FOUND, "Not Found"),
        Err(e) => e,
    }
}

/// A user's permission on a repository, for an installation token that covers it (metadata read is enough). As
/// GitHub does, `permission` is the base role: `maintain` is `write` and `triage` is `read`. Someone with no access
/// is not a collaborator: 404.
async fn collaborator_permission(
    State(fake): State<FakeGitHub>,
    headers: HeaderMap,
    Path((owner, name, username)): Path<(String, String, String)>,
) -> Response {
    let w = fake.world();
    match storage_access(&w, &headers, &owner, &name) {
        Ok((repo, _)) => permission_json(&w, repo, &username),
        Err(e) => e,
    }
}

/// [`collaborator_permission`], the repository named by its ID.
async fn collaborator_permission_by_id(
    State(fake): State<FakeGitHub>,
    headers: HeaderMap,
    Path((id, username)): Path<(u64, String)>,
) -> Response {
    let w = fake.world();
    if !w.repos.contains_key(&id) {
        return error(StatusCode::NOT_FOUND, "Not Found");
    }
    match principal(&w, &headers) {
        Ok(Principal::Installation(i)) if installation_repos(&w, i).contains(id) => {
            permission_json(&w, id, &username)
        }
        Ok(_) => error(StatusCode::NOT_FOUND, "Not Found"),
        Err(e) => e,
    }
}

fn permission_json(w: &World, repo: u64, username: &str) -> Response {
    let Some(user) = w.users.values().find(|u| u.login == username) else {
        return error(StatusCode::NOT_FOUND, "Not Found");
    };
    let Some(&push) = user.repos.get(&repo) else {
        return error(StatusCode::NOT_FOUND, "Not Found");
    };
    let role = user
        .roles
        .get(&repo)
        .cloned()
        .unwrap_or_else(|| if push { "write" } else { "read" }.into());
    let permission = match role.as_str() {
        "admin" => "admin",
        "maintain" | "write" => "write",
        _ => "read",
    };
    Json(json!({
        "permission": permission,
        "role_name": role,
        "user": { "login": user.login, "id": user.id },
    }))
    .into_response()
}

/// Who can read a repository, for an installation token that covers it (metadata read is enough): every user with
/// access to it, in ID order, the `admin` role marked in `permissions`.
async fn collaborators(
    State(fake): State<FakeGitHub>,
    headers: HeaderMap,
    Path((owner, name)): Path<(String, String)>,
    Query(page): Query<Page>,
) -> Response {
    let w = fake.world();
    let (repo, _) = match storage_access(&w, &headers, &owner, &name) {
        Ok(found) => found,
        Err(e) => return e,
    };
    let mut readers: Vec<&User> = w
        .users
        .values()
        .filter(|u| u.repos.contains_key(&repo))
        .collect();
    readers.sort_by_key(|u| u.id);
    let all: Vec<Value> = readers
        .iter()
        .map(|u| {
            let push = u.repos[&repo];
            let admin = u.roles.get(&repo).is_some_and(|r| r == "admin");
            json!({
                "login": u.login,
                "id": u.id,
                "permissions": { "pull": true, "push": push, "admin": admin },
            })
        })
        .collect();
    Json(paginate(&all, &page)).into_response()
}

#[derive(Deserialize)]
struct TreeQuery {
    recursive: Option<String>,
}

/// A branch's tree: with `recursive`, every file; without it, as on GitHub, the root's entries alone, each directory
/// one `tree` entry.
async fn tree(
    State(fake): State<FakeGitHub>,
    headers: HeaderMap,
    Path((owner, name, _branch)): Path<(String, String, String)>,
    Query(query): Query<TreeQuery>,
) -> Response {
    let w = fake.world();
    let (repo, _) = match storage_access(&w, &headers, &owner, &name) {
        Ok(r) => r,
        Err(e) => return e,
    };
    let files = &w.repos[&repo].files;
    // Like GitHub, a repository with no commits has no tree.
    if files.is_empty() {
        return error(StatusCode::CONFLICT, "Git Repository is empty.");
    }
    let etag = format!("\"{}\"", hex::encode(Sha256::digest(format!("{files:?}"))));
    if headers
        .get(header::IF_NONE_MATCH)
        .is_some_and(|v| v.as_bytes() == etag.as_bytes())
    {
        return StatusCode::NOT_MODIFIED.into_response();
    }
    let tree: Vec<Value> = if query.recursive.is_some() {
        files
            .iter()
            .map(|(path, sha)| json!({ "path": path, "type": "blob", "sha": sha }))
            .collect()
    } else {
        let mut root = BTreeMap::new();
        for (path, sha) in files.iter() {
            match path.split_once('/') {
                Some((dir, _)) => root.insert(
                    dir.to_owned(),
                    json!({ "path": dir, "type": "tree", "sha": hex::encode(Sha256::digest(dir)) }),
                ),
                None => root.insert(
                    path.clone(),
                    json!({ "path": path, "type": "blob", "sha": sha }),
                ),
            };
        }
        root.into_values().collect()
    };
    (
        [(header::ETAG, etag)],
        Json(json!({ "tree": tree, "truncated": false })),
    )
        .into_response()
}

async fn blob(
    State(fake): State<FakeGitHub>,
    headers: HeaderMap,
    Path((owner, name, sha)): Path<(String, String, String)>,
) -> Response {
    let w = fake.world();
    if let Err(e) = storage_access(&w, &headers, &owner, &name) {
        return e;
    }
    match w.blobs.get(&sha) {
        Some(content) => Json(json!({
            "sha": sha,
            "encoding": "base64",
            "content": base64::engine::general_purpose::STANDARD.encode(content),
        }))
        .into_response(),
        None => error(StatusCode::NOT_FOUND, "Not Found"),
    }
}

/// A branch's archive: like GitHub, a redirect to a download that the URL itself authorises.
async fn tarball(
    State(fake): State<FakeGitHub>,
    headers: HeaderMap,
    Path((owner, name, branch)): Path<(String, String, String)>,
) -> Response {
    let w = fake.world();
    if let Err(e) = storage_access(&w, &headers, &owner, &name) {
        return e;
    }
    (
        StatusCode::FOUND,
        [(
            header::LOCATION,
            format!(
                "{}/codeload/{owner}/{name}/legacy.tar.gz/{branch}?token=fake",
                fake.url
            ),
        )],
    )
        .into_response()
}

/// The download [`tarball`] redirects to, as GitHub's codeload serves it: the repository's files in a tar.gz under
/// one top directory, `{owner}-{repo}-{short commit sha}/`. Uncounted, as on GitHub: the rate limits count the API
/// call that redirected here.
async fn codeload(
    State(fake): State<FakeGitHub>,
    Path((owner, name, _branch)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Response {
    if headers.contains_key(header::AUTHORIZATION) {
        return error(
            StatusCode::BAD_REQUEST,
            "unexpected Authorization header on a signed URL",
        );
    }
    let w = fake.world();
    let Some(repo) = find_repo(&w, &owner, &name).map(|id| &w.repos[&id]) else {
        return error(StatusCode::NOT_FOUND, "Not Found");
    };
    let Some(commit) = repo.commits.last() else {
        return error(StatusCode::NOT_FOUND, "Not Found");
    };
    let top = format!("{owner}-{name}-{}", &commit.sha[..7]);
    let files = repo
        .files
        .iter()
        .map(|(path, sha)| (path.as_str(), w.blobs[sha].as_bytes()));
    let archive = tar_gz(&top, &commit.sha, files).expect("an archive is written in memory");
    ([(header::CONTENT_TYPE, "application/x-gzip")], archive).into_response()
}

/// A tar.gz of `files` under `top`, laid out as GitHub's: a pax global header naming the commit, the top directory,
/// then each file.
fn tar_gz<'f>(
    top: &str,
    commit: &str,
    files: impl Iterator<Item = (&'f str, &'f [u8])>,
) -> std::io::Result<Vec<u8>> {
    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::default(),
    ));
    let comment = format!("comment={commit}\n");
    // A pax record is `{length} {key}={value}\n`, its length counting itself: two digits for a 40-character sha.
    let record = format!("{} {comment}", comment.len() + 3);
    let mut global = tar::Header::new_ustar();
    global.set_entry_type(tar::EntryType::XGlobalHeader);
    global.set_size(record.len() as u64);
    global.set_mode(0o644);
    tar.append_data(&mut global, "pax_global_header", record.as_bytes())?;
    let mut dir = tar::Header::new_gnu();
    dir.set_entry_type(tar::EntryType::Directory);
    dir.set_size(0);
    dir.set_mode(0o755);
    tar.append_data(&mut dir, format!("{top}/"), std::io::empty())?;
    for (path, content) in files {
        let mut file = tar::Header::new_gnu();
        file.set_entry_type(tar::EntryType::Regular);
        file.set_size(content.len() as u64);
        file.set_mode(0o644);
        tar.append_data(&mut file, format!("{top}/{path}"), content)?;
    }
    tar.into_inner()?.finish()
}

#[derive(Deserialize)]
struct ContentsBody {
    message: String,
    content: String,
    sha: Option<String>,
}

async fn put_contents(
    State(fake): State<FakeGitHub>,
    headers: HeaderMap,
    Path((owner, name, path)): Path<(String, String, String)>,
    Json(body): Json<ContentsBody>,
) -> Response {
    let mut w = fake.world();
    let (repo, installation) = match storage_access(&w, &headers, &owner, &name) {
        Ok(r) => r,
        Err(e) => return e,
    };
    let current = w.repos[&repo].files.get(&path).cloned();
    if current != body.sha {
        return error(StatusCode::CONFLICT, "sha does not match");
    }
    let Ok(content) = base64::engine::general_purpose::STANDARD.decode(&body.content) else {
        return error(StatusCode::UNPROCESSABLE_ENTITY, "bad base64");
    };
    let content = String::from_utf8(content).expect("text files in tests");
    let sha = store_file(&mut w, repo, &path, &content);
    let bot = match installation_app(&w, installation) {
        Some((READER_APP_ID, _)) => READER_APP_LOGIN,
        _ => STORAGE_APP_LOGIN,
    };
    record_commit(
        &mut w,
        repo,
        Commit {
            path,
            blob: sha.clone(),
            message: body.message,
            by_installation: Some(installation),
            author: Some(bot.into()),
            verified: true,
            ..Commit::default()
        },
    );
    (StatusCode::OK, Json(json!({ "content": { "sha": sha } }))).into_response()
}

#[derive(Deserialize)]
struct ContentsQuery {
    #[serde(rename = "ref")]
    at: Option<String>,
}

/// A file as it is on the default branch, or with `ref`, as it was at that commit: the blob the newest commit up to
/// it left at the path.
async fn get_contents(
    State(fake): State<FakeGitHub>,
    headers: HeaderMap,
    Path((owner, name, path)): Path<(String, String, String)>,
    Query(query): Query<ContentsQuery>,
) -> Response {
    let w = fake.world();
    let (repo, _) = match storage_access(&w, &headers, &owner, &name) {
        Ok(r) => r,
        Err(e) => return e,
    };
    let repo = &w.repos[&repo];
    let blob = match &query.at {
        None => repo.files.get(&path).cloned(),
        Some(at) => {
            let Some(end) = repo.commits.iter().position(|c| c.sha == *at) else {
                return error(StatusCode::NOT_FOUND, "No commit found for the ref");
            };
            repo.commits[..=end]
                .iter()
                .rev()
                .find(|c| c.path == path)
                .map(|c| c.blob.clone())
        }
    };
    let Some(blob) = blob else {
        return error(StatusCode::NOT_FOUND, "Not Found");
    };
    Json(json!({
        "type": "file",
        "path": path,
        "sha": blob,
        "encoding": "base64",
        "content": base64::engine::general_purpose::STANDARD.encode(&w.blobs[&blob]),
    }))
    .into_response()
}

#[derive(Deserialize)]
struct CommitsQuery {
    path: Option<String>,
    page: Option<usize>,
    per_page: Option<usize>,
}

/// A branch's commits, newest first; with `path`, those that changed that file or a file under that directory.
async fn list_commits(
    State(fake): State<FakeGitHub>,
    headers: HeaderMap,
    Path((owner, name)): Path<(String, String)>,
    Query(query): Query<CommitsQuery>,
) -> Response {
    let w = fake.world();
    let (repo, _) = match storage_access(&w, &headers, &owner, &name) {
        Ok(r) => r,
        Err(e) => return e,
    };
    let commits = &w.repos[&repo].commits;
    if commits.is_empty() {
        return error(StatusCode::CONFLICT, "Git Repository is empty.");
    }
    let touches = |c: &Commit| match &query.path {
        None => true,
        Some(path) => c.path == *path || c.path.starts_with(&format!("{path}/")),
    };
    let all: Vec<Value> = commits
        .iter()
        .rev()
        .filter(|c| touches(c))
        .map(|c| {
            let date = rfc3339(c.at);
            json!({
                "sha": c.sha,
                "commit": {
                    "message": c.message,
                    "author": { "name": c.author.as_deref().unwrap_or("A Developer"), "date": date },
                    "committer": { "name": "GitHub", "date": date },
                    "verification": { "verified": c.verified },
                },
                "author": c.author.as_ref().map(|login| json!({ "login": login, "id": 1 })),
            })
        })
        .collect();
    let page = Page {
        page: query.page,
        per_page: query.per_page,
    };
    Json(paginate(&all, &page)).into_response()
}

async fn list_releases(
    State(fake): State<FakeGitHub>,
    headers: HeaderMap,
    Path((owner, name)): Path<(String, String)>,
    Query(page): Query<Page>,
) -> Response {
    let w = fake.world();
    let (repo, _) = match storage_access(&w, &headers, &owner, &name) {
        Ok(r) => r,
        Err(e) => return e,
    };
    let mut releases: Vec<&Release> = w.releases.values().filter(|r| r.repo == repo).collect();
    releases.sort_by_key(|r| std::cmp::Reverse(r.id));
    let all: Vec<Value> = releases
        .iter()
        .map(|r| release_json(&w, &fake.url, r))
        .collect();
    Json(paginate(&all, &page)).into_response()
}

#[derive(Deserialize)]
struct CreateRelease {
    tag_name: String,
    body: String,
    draft: bool,
}

async fn create_release(
    State(fake): State<FakeGitHub>,
    headers: HeaderMap,
    Path((owner, name)): Path<(String, String)>,
    Json(body): Json<CreateRelease>,
) -> Response {
    let mut w = fake.world();
    let (repo, _) = match storage_access(&w, &headers, &owner, &name) {
        Ok(r) => r,
        Err(e) => return e,
    };
    let taken = w.repos[&repo].reserved_tags.contains(&body.tag_name)
        || w.releases
            .values()
            .any(|r| r.repo == repo && !r.draft && r.tag == body.tag_name);
    if taken {
        return error(StatusCode::UNPROCESSABLE_ENTITY, "tag_name already_exists");
    }
    let id = w.id();
    let release = Release {
        id,
        repo,
        tag: body.tag_name,
        draft: body.draft,
        immutable: false,
        body: body.body,
        assets: Vec::new(),
    };
    w.releases.insert(id, release.clone());
    (
        StatusCode::CREATED,
        Json(release_json(&w, &fake.url, &release)),
    )
        .into_response()
}

async fn release_by_tag(
    State(fake): State<FakeGitHub>,
    headers: HeaderMap,
    Path((owner, name, tag)): Path<(String, String, String)>,
) -> Response {
    let w = fake.world();
    let (repo, _) = match storage_access(&w, &headers, &owner, &name) {
        Ok(r) => r,
        Err(e) => return e,
    };
    match w
        .releases
        .values()
        .find(|r| r.repo == repo && r.tag == tag && !r.draft)
    {
        Some(r) => Json(release_json(&w, &fake.url, r)).into_response(),
        None => error(StatusCode::NOT_FOUND, "Not Found"),
    }
}

#[derive(Deserialize)]
struct UpdateRelease {
    draft: bool,
}

async fn update_release(
    State(fake): State<FakeGitHub>,
    headers: HeaderMap,
    Path((owner, name, id)): Path<(String, String, u64)>,
    Json(body): Json<UpdateRelease>,
) -> Response {
    let mut w = fake.world();
    let (repo, _) = match storage_access(&w, &headers, &owner, &name) {
        Ok(r) => r,
        Err(e) => return e,
    };
    let immutable_repo = w.repos[&repo].immutable_releases;
    let Some(release) = w.releases.get_mut(&id).filter(|r| r.repo == repo) else {
        return error(StatusCode::NOT_FOUND, "Not Found");
    };
    if release.immutable {
        return error(StatusCode::UNPROCESSABLE_ENTITY, "immutable release");
    }
    if release.draft && !body.draft {
        release.draft = false;
        release.immutable = immutable_repo;
        let tag = release.tag.clone();
        if immutable_repo {
            w.repos
                .get_mut(&repo)
                .expect("repo")
                .reserved_tags
                .insert(tag);
        }
    }
    let release = w.releases[&id].clone();
    Json(release_json(&w, &fake.url, &release)).into_response()
}

async fn delete_release(
    State(fake): State<FakeGitHub>,
    headers: HeaderMap,
    Path((owner, name, id)): Path<(String, String, u64)>,
) -> Response {
    let mut w = fake.world();
    let (repo, _) = match storage_access(&w, &headers, &owner, &name) {
        Ok(r) => r,
        Err(e) => return e,
    };
    if w.releases.get(&id).is_none_or(|r| r.repo != repo) {
        return error(StatusCode::NOT_FOUND, "Not Found");
    }
    w.releases.remove(&id);
    StatusCode::NO_CONTENT.into_response()
}

#[derive(Deserialize)]
struct UploadQuery {
    name: String,
}

async fn upload_asset(
    State(fake): State<FakeGitHub>,
    headers: HeaderMap,
    Path((owner, name, id)): Path<(String, String, u64)>,
    Query(query): Query<UploadQuery>,
    body: Bytes,
) -> Response {
    let mut w = fake.world();
    let (repo, _) = match storage_access(&w, &headers, &owner, &name) {
        Ok(r) => r,
        Err(e) => return e,
    };
    let Some(release) = w.releases.get(&id).filter(|r| r.repo == repo) else {
        return error(StatusCode::NOT_FOUND, "Not Found");
    };
    if release.immutable {
        return error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "cannot modify an immutable release",
        );
    }
    let asset_id = w.id();
    let asset = Asset {
        id: asset_id,
        name: query.name,
        content: body,
    };
    let json = asset_json(&asset);
    w.assets.insert(asset_id, asset);
    w.releases
        .get_mut(&id)
        .expect("release")
        .assets
        .push(asset_id);
    (StatusCode::CREATED, Json(json)).into_response()
}

async fn download_asset(
    State(fake): State<FakeGitHub>,
    headers: HeaderMap,
    Path((owner, name, id)): Path<(String, String, u64)>,
) -> Response {
    let w = fake.world();
    let (repo, _) = match storage_access(&w, &headers, &owner, &name) {
        Ok(r) => r,
        Err(e) => return e,
    };
    let owned = w
        .releases
        .values()
        .any(|r| r.repo == repo && r.assets.contains(&id));
    if !owned {
        return error(StatusCode::NOT_FOUND, "Not Found");
    }
    // Like GitHub: the bytes only for a request whose one Accept is octet-stream; any other, a second
    // Accept included, gets the asset's description.
    let mut accept = headers.get_all(header::ACCEPT).iter();
    let bytes = matches!(
        (accept.next(), accept.next()),
        (Some(v), None) if v == "application/octet-stream"
    );
    if !bytes {
        return Json(asset_json(&w.assets[&id])).into_response();
    }
    (
        StatusCode::FOUND,
        [(
            header::LOCATION,
            format!("{}/signed/{id}?sig=fake", fake.url),
        )],
    )
        .into_response()
}

async fn signed_download(
    State(fake): State<FakeGitHub>,
    Path(id): Path<u64>,
    headers: HeaderMap,
) -> Response {
    // Like GitHub's CDN: the signature authorises the download, and credentials must not be forwarded here.
    if headers.contains_key(header::AUTHORIZATION) {
        return error(
            StatusCode::BAD_REQUEST,
            "unexpected Authorization header on a signed URL",
        );
    }
    let w = fake.world();
    match w.assets.get(&id) {
        Some(a) => a.content.clone().into_response(),
        None => error(StatusCode::NOT_FOUND, "Not Found"),
    }
}

async fn jwks() -> Json<Value> {
    Json(oidc_jwks())
}

#[derive(Deserialize)]
struct ActionsTokenQuery {
    audience: String,
}

async fn actions_token(
    State(fake): State<FakeGitHub>,
    headers: HeaderMap,
    Query(query): Query<ActionsTokenQuery>,
) -> Response {
    let authorised = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case(&format!("bearer {ACTIONS_REQUEST_TOKEN}")));
    if !authorised {
        return error(StatusCode::UNAUTHORIZED, "bad request token");
    }
    let claims = {
        let mut w = fake.world();
        if w.actions_token_failures > 0 {
            w.actions_token_failures -= 1;
            return error(StatusCode::GATEWAY_TIMEOUT, "Gateway Timeout");
        }
        w.actions_claims.clone()
    };
    Json(json!({ "value": fake.oidc_token(&query.audience, &claims) })).into_response()
}

async fn crates_io_crate(State(fake): State<FakeGitHub>, Path(name): Path<String>) -> Response {
    let w = fake.world();
    if w.crates_io_down {
        return error(StatusCode::SERVICE_UNAVAILABLE, "crates.io is down");
    }
    if w.crates_io.contains(&name.to_ascii_lowercase()) {
        Json(json!({ "crate": { "name": name } })).into_response()
    } else {
        error(StatusCode::NOT_FOUND, "Not Found")
    }
}

#[derive(Deserialize)]
struct DeviceCodeForm {
    client_id: String,
}

async fn device_code(
    State(fake): State<FakeGitHub>,
    axum::Form(form): axum::Form<DeviceCodeForm>,
) -> Response {
    if form.client_id != READER_CLIENT_ID {
        return error(StatusCode::NOT_FOUND, "unknown client");
    }
    let mut w = fake.world();
    let code = format!("dc-{}", w.id());
    w.device_codes.insert(code.clone(), 0);
    Json(json!({
        "device_code": code,
        "user_code": "WDJB-MJHT",
        "verification_uri": format!("{}/login/device", fake.url),
        "expires_in": 900,
        "interval": 0,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct AccessTokenForm {
    client_id: String,
    #[serde(default)]
    grant_type: String,
    client_secret: Option<String>,
    code: Option<String>,
    device_code: Option<String>,
    refresh_token: Option<String>,
}

async fn oauth_access_token(
    State(fake): State<FakeGitHub>,
    axum::Form(form): axum::Form<AccessTokenForm>,
) -> Response {
    let mut w = fake.world();
    if form.client_id != READER_CLIENT_ID {
        return Json(json!({ "error": "incorrect_client_credentials" })).into_response();
    }
    if let Some(code) = &form.code {
        return web_flow_token(&mut w, &form, code);
    }
    let user_token = match form.grant_type.as_str() {
        "urn:ietf:params:oauth:grant-type:device_code" => {
            let Some(polls) = form
                .device_code
                .as_ref()
                .and_then(|c| w.device_codes.get_mut(c))
            else {
                return Json(json!({ "error": "incorrect_device_code" })).into_response();
            };
            *polls += 1;
            // The user approves in their browser after the first poll.
            if *polls == 1 {
                return Json(json!({ "error": "authorization_pending" })).into_response();
            }
            let Some(token) = w.device_flow_token.clone() else {
                return Json(json!({ "error": "access_denied" })).into_response();
            };
            token
        }
        "refresh_token" => {
            match form
                .refresh_token
                .as_ref()
                .and_then(|r| w.refresh_tokens.remove(r))
            {
                Some(token) => token,
                None => return Json(json!({ "error": "bad_refresh_token" })).into_response(),
            }
        }
        _ => return Json(json!({ "error": "unsupported_grant_type" })).into_response(),
    };
    let refresh = format!("ghr_{}", w.id());
    w.refresh_tokens.insert(refresh.clone(), user_token.clone());
    Json(json!({
        "access_token": user_token,
        "expires_in": 28800,
        "refresh_token": refresh,
        "refresh_token_expires_in": 15_897_600,
        "token_type": "bearer",
    }))
    .into_response()
}

// --- Organisation roles and deleted repositories ---

impl FakeGitHub {
    /// The GitHub user ID behind a token.
    pub fn user_id(&self, token: &str) -> u64 {
        self.world().users.get(token).expect("known token").id
    }

    /// Deletes a repository, as its administrator could on GitHub.
    pub fn delete_repo(&self, repo: u64) {
        self.world().remove_repo(repo);
    }

    /// Moves a repository to another account, as its administrator could on GitHub: it keeps its ID and its
    /// collaborators' access, and leaves the old account's installations for the new one's.
    pub fn transfer_repo(&self, repo: u64, new_owner: &Org) {
        let mut w = self.world();
        let moved = w.remove_repo(repo).expect("known repository");
        w.insert_repo(Repo {
            owner_id: new_owner.id,
            owner: new_owner.login.clone(),
            ..moved
        });
    }
}

// --- crates.io search ---

impl FakeGitHub {
    /// Makes every crates.io request fail, or work again.
    pub fn set_crates_io_down(&self, down: bool) {
        self.world().crates_io_down = down;
    }
}

#[derive(Deserialize)]
struct CratesIoSearchQuery {
    #[serde(default)]
    q: String,
    per_page: Option<usize>,
}

/// crates.io's search, over the crates added with [`FakeGitHub::add_crates_io_crate`] whose names contain the
/// query.
async fn crates_io_search(
    State(fake): State<FakeGitHub>,
    headers: HeaderMap,
    Query(query): Query<CratesIoSearchQuery>,
) -> Response {
    // crates.io refuses clients that do not identify themselves.
    if !headers.contains_key(header::USER_AGENT) {
        return error(StatusCode::FORBIDDEN, "a User-Agent is required");
    }
    let w = fake.world();
    if w.crates_io_down {
        return error(StatusCode::SERVICE_UNAVAILABLE, "crates.io is down");
    }
    let q = query.q.to_ascii_lowercase().replace('-', "_");
    let mut names: Vec<&String> = w
        .crates_io
        .iter()
        .filter(|n| n.replace('-', "_").contains(&q))
        .collect();
    names.sort();
    let crates: Vec<Value> = names
        .iter()
        .take(query.per_page.unwrap_or(10))
        .map(|n| {
            json!({ "name": n, "max_version": "1.0.0", "description": format!("{n} from crates.io") })
        })
        .collect();
    Json(json!({ "crates": crates, "meta": { "total": names.len() } })).into_response()
}
