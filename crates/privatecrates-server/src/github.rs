//! The few GitHub REST endpoints PrivateCrates uses.
//!
//! Two kinds of calls: with an installation token of one of our Apps (storage reads and writes, tenant discovery),
//! and with a caller's own token (permission lookups on their behalf, SPEC §6.3). Every call's outcome and latency is
//! recorded for `GET /api/status`.

use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use apollo_errors::Error;
use base64::Engine;
use bytes::{Bytes, BytesMut};
use futures_util::{StreamExt, TryStreamExt};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use miette::Diagnostic;
use reqwest::{Method, RequestBuilder, Response, StatusCode, header};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use url::Url;

use crate::{
    config::{AppConfig, Config, SigningKey},
    http_error::HttpError,
    kms::{Kms, KmsError, KmsKeyVersion},
    metrics::{Metrics, Outcome},
};

use privatecrates_capped_download::{Cap, CappedDownload, TooLarge};

const USER_AGENT: &str = "privatecrates (https://privatecrates.dev)";
/// The largest repository archive read. A storage repository holds small text files; one past this is refused rather
/// than held in memory.
pub(crate) const MAX_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;
/// The most of one blob answer read. It is base64 in JSON, so this is a file of about 24 MiB, far past any index or
/// owners file.
pub(crate) const MAX_BLOB_RESPONSE_BYTES: u64 = 32 * 1024 * 1024;
pub(crate) const PER_PAGE: usize = 100;
/// How many pages of one listing are fetched at once.
const PAGE_CONCURRENCY: usize = 4;
/// How many calls made with our Apps' JWTs are in flight at once. They all spend the App's own allowance, whatever
/// organisation they are about, so they share this bound however many organisations load at once. At start-up they
/// are one token mint per organisation; 8 because more at once bought no faster start-up (docs/load-test.md).
pub const APP_CALL_CONCURRENCY: usize = 8;

/// Clone, so that every request waiting on one cache fill gets its error: the sources that are not Clone are shared.
#[derive(Debug, Clone, Error, Diagnostic)]
pub enum GitHubError {
    #[error("the token is not authorised for SAML single sign-on")]
    #[diagnostic(code(github::sso_required))]
    Sso { url: String },
    /// GitHub refused a caller's own token, or an installation token.
    #[error("GitHub rejected the token")]
    #[diagnostic(code(github::unauthorized))]
    Unauthorized,
    /// GitHub refused the JWT of one of our own Apps: its ID or private key in this environment is wrong, or the
    /// App was deleted. Nothing a caller did.
    #[error("GitHub refused the {app} App's credentials")]
    #[diagnostic(code(github::app_refused))]
    AppRefused { app: AppKind },
    /// GitHub refused the Reader App's client id or secret in a web sign-in's code exchange: this environment's are
    /// wrong. Nothing the user did.
    #[error("GitHub refused the Reader App's client secret")]
    #[diagnostic(code(github::client_secret_refused))]
    ClientSecretRefused,
    /// GitHub accepted the client secret but not the code: it is unknown, used or expired.
    #[error("GitHub rejected the sign-in code")]
    #[diagnostic(code(github::code_rejected))]
    CodeRejected,
    #[error("not found")]
    #[diagnostic(code(github::not_found))]
    NotFound,
    /// A write lost an optimistic-concurrency race.
    #[error("conflict")]
    #[diagnostic(code(github::conflict))]
    Conflict,
    /// GitHub asked us to wait this many seconds before calling again with that token.
    #[error("rate limited for {retry_after} s")]
    #[diagnostic(code(github::rate_limited))]
    RateLimited { retry_after: u64 },
    /// Holds GitHub's request id, never the response body: a body can quote the organisation or repository.
    #[error("GitHub answered {status} ({request_id})")]
    #[diagnostic(code(github::status))]
    Status {
        status: StatusCode,
        request_id: RequestId,
    },
    #[error("request failed")]
    #[diagnostic(code(github::http))]
    Http {
        #[source]
        source: Arc<HttpError>,
    },
    #[error("unexpected response: {reason}")]
    #[diagnostic(code(github::unexpected))]
    Unexpected { reason: String },
    /// A user token's list of an installation's repositories named a repository without the user's permissions on
    /// it, which every read and push decision for that user rests on: the lookup fails rather than guess them.
    #[error("GitHub's repository list carried no permissions")]
    #[diagnostic(code(github::permissions_missing))]
    PermissionsMissing,
    /// A download past the most we read of one: it is refused whole, never cut short.
    #[error("the download is larger than {max_bytes} bytes")]
    #[diagnostic(code(github::too_large))]
    TooLarge { max_bytes: u64 },
    #[error("could not sign the App JWT")]
    #[diagnostic(code(github::app_jwt))]
    Jwt {
        #[source]
        source: Arc<jsonwebtoken::errors::Error>,
    },
    #[error("Cloud KMS could not sign the App JWT")]
    #[diagnostic(code(github::kms))]
    Kms {
        #[from]
        source: KmsError,
    },
}

impl GitHubError {
    /// GitHub itself is failing, or Cloud KMS signing for it: it could not be reached, or answered 5xx (GitHub's 502,
    /// 503 or 504 only after `send`'s retries, for methods safe to repeat). Nothing about the request was wrong, so a
    /// caller can try the same request again later.
    pub fn is_unavailable(&self) -> bool {
        match self {
            Self::Status { status, .. } => status.is_server_error(),
            Self::Http { source } => source.is_unreachable(),
            Self::Kms { source } => source.is_unavailable(),
            _ => false,
        }
    }

    /// GitHub's answer shows that a write it was asked for did not happen. A failure to reach GitHub, a 5xx or an
    /// answer that could not be read leaves it unknown: the write may have been made.
    pub fn write_refused(&self) -> bool {
        match self {
            Self::Status { status, .. } => !status.is_server_error(),
            Self::Http { .. } | Self::Unexpected { .. } | Self::PermissionsMissing => false,
            Self::Sso { .. }
            | Self::Unauthorized
            | Self::AppRefused { .. }
            | Self::ClientSecretRefused
            | Self::CodeRejected
            | Self::NotFound
            | Self::Conflict
            | Self::RateLimited { .. }
            | Self::TooLarge { .. }
            | Self::Jwt { .. }
            | Self::Kms { .. } => true,
        }
    }
}

impl From<reqwest::Error> for GitHubError {
    fn from(source: reqwest::Error) -> Self {
        Self::Http {
            source: Arc::new(source.into()),
        }
    }
}

impl From<TooLarge> for GitHubError {
    fn from(TooLarge { max_bytes }: TooLarge) -> Self {
        Self::TooLarge { max_bytes }
    }
}

impl From<jsonwebtoken::errors::Error> for GitHubError {
    fn from(source: jsonwebtoken::errors::Error) -> Self {
        Self::Jwt {
            source: Arc::new(source),
        }
    }
}

/// The id GitHub or Stripe gives a response in a header. It traces a call with them without logging what the call
/// was about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestId(Option<String>);

impl RequestId {
    pub fn from_header(headers: &header::HeaderMap, name: &str) -> Self {
        Self(
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned),
        )
    }
}

impl std::fmt::Display for RequestId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            Some(id) => write!(f, "request {id}"),
            None => f.write_str("no request id"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AppKind {
    Reader,
    Storage,
}

impl AppKind {
    /// What starts the names of the environment variables that configure the App: `READER_APP_ID`,
    /// `READER_APP_PRIVATE_KEY`.
    pub fn env_prefix(self) -> &'static str {
        match self {
            AppKind::Reader => "READER_APP",
            AppKind::Storage => "STORAGE_APP",
        }
    }
}

impl std::fmt::Display for AppKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            AppKind::Reader => "Reader",
            AppKind::Storage => "Storage",
        })
    }
}

struct App {
    id: u64,
    signer: AppSigner,
    /// The last JWT and its `exp` (Unix seconds), sent again while [`jwt_reusable`]. Held across a signing, so
    /// concurrent callers make one.
    last: tokio::sync::Mutex<Option<(String, u64)>>,
}

enum AppSigner {
    Local(EncodingKey),
    /// Each App asks KMS with its own access token.
    Kms(Box<Kms>, KmsKeyVersion),
}

impl App {
    /// `http` carries KMS's calls, for a key in KMS.
    fn new(config: &AppConfig, http: &reqwest::Client) -> Result<Self, GitHubError> {
        let signer = match &config.key {
            SigningKey::Pem(pem) => AppSigner::Local(EncodingKey::from_rsa_pem(pem)?),
            SigningKey::Kms { version, kms } => AppSigner::Kms(
                Box::new(Kms::new(
                    http.clone(),
                    kms.api.clone(),
                    kms.credentials.clone(),
                )),
                version.clone(),
            ),
        };
        Ok(Self {
            id: config.id,
            signer,
            last: tokio::sync::Mutex::new(None),
        })
    }

    async fn jwt(&self) -> Result<String, GitHubError> {
        #[derive(Serialize)]
        struct Claims {
            iat: u64,
            exp: u64,
            iss: String,
        }
        let now = now_secs();
        let mut last = self.last.lock().await;
        if let Some((jwt, exp)) = last.as_ref()
            && jwt_reusable(*exp, now)
        {
            return Ok(jwt.clone());
        }
        let claims = Claims {
            iat: now - 60,
            exp: now + 9 * 60,
            iss: self.id.to_string(),
        };
        let header = Header::new(Algorithm::RS256);
        let jwt = match &self.signer {
            AppSigner::Local(key) => jsonwebtoken::encode(&header, &claims, key)?,
            AppSigner::Kms(kms, version) => {
                let base64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
                let input = crate::kms::jwt_signing_input(&header, &claims)?;
                let digest: [u8; 32] = Sha256::digest(input.as_bytes()).into();
                let signature = kms.asymmetric_sign(version, digest, now).await?;
                format!("{input}.{}", base64.encode(signature))
            }
        };
        *last = Some((jwt.clone(), claims.exp));
        Ok(jwt)
    }
}

/// Whether an App JWT expiring at `exp` is still sent at `now` (Unix seconds): a minute's margin, so none lapses on
/// its way to GitHub.
fn jwt_reusable(exp: u64, now: u64) -> bool {
    exp > now + 60
}

pub struct GitHub {
    http: reqwest::Client,
    no_redirect: reqwest::Client,
    api: Url,
    /// `https://github.com`, where the web sign-in flow exchanges its codes.
    web: Url,
    reader: App,
    storage: App,
    installation_tokens: moka::future::Cache<(AppKind, u64), String>,
    /// When GitHub will take calls again from each token it rate-limited (Unix seconds), by the token's hash: calls
    /// before then fail at once rather than adding to the limit.
    paused: moka::future::Cache<[u8; 32], u64>,
    /// The hourly allowance each token had left at its latest answer, by the token's hash.
    allowances: moka::future::Cache<[u8; 32], Allowance>,
    /// [`APP_CALL_CONCURRENCY`]'s permits, taken by [`GitHub::app_call`].
    app_calls: tokio::sync::Semaphore,
    metrics: Metrics,
}

/// How much of an hourly API allowance is left, as GitHub reported it on its latest answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Allowance {
    pub remaining: u64,
    pub limit: u64,
    /// When it is refilled (Unix seconds).
    pub resets_at: u64,
}

impl Allowance {
    /// Below this share left, people are warned: in `cargo publish` and on the account page.
    pub const WARN_BELOW: f64 = 0.2;

    fn of(response: &Response) -> Option<Self> {
        let number = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<u64>().ok())
        };
        Some(Self {
            remaining: number("x-ratelimit-remaining")?,
            limit: number("x-ratelimit-limit").filter(|&l| l > 0)?,
            resets_at: number("x-ratelimit-reset")?,
        })
    }

    /// The share of the allowance used, from 0 to 1.
    pub fn used(&self) -> f64 {
        1.0 - self.remaining.min(self.limit) as f64 / self.limit as f64
    }

    pub fn running_low(&self) -> bool {
        (self.remaining as f64) < self.limit as f64 * Self::WARN_BELOW
    }
}

// Response types: only the fields we use.

#[derive(Debug, Clone, Deserialize)]
pub struct Account {
    pub login: String,
    pub id: u64,
    /// `Organization`, or `User` for a personal account.
    #[serde(rename = "type", default)]
    pub kind: Option<String>,
}

impl Account {
    pub fn is_personal(&self) -> bool {
        self.kind.as_deref() == Some("User")
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Installation {
    pub id: u64,
    pub account: Account,
    /// When the App was installed: of organisations naming one registry name that nobody holds yet, the one that
    /// installed the storage App first is given it.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: time::OffsetDateTime,
    /// Set while the organisation has suspended the App: GitHub still lists the installation, but refuses its
    /// tokens, so it counts as not installed.
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub suspended_at: Option<time::OffsetDateTime>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Permissions {
    #[serde(default)]
    pub pull: bool,
    #[serde(default)]
    pub push: bool,
    #[serde(default)]
    pub admin: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Repo {
    pub id: u64,
    pub name: String,
    pub full_name: String,
    pub owner: Account,
    #[serde(default)]
    pub default_branch: String,
    #[serde(default)]
    pub permissions: Option<Permissions>,
}

/// The repositories an installation was given, and how its admin chose them.
#[derive(Debug, Clone)]
pub struct InstallationRepos {
    pub selection: RepositorySelection,
    pub repos: Vec<Repo>,
}

/// One page of an installation's repositories: how they were chosen, how many there are in all, and this page's.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct InstallationReposPage {
    #[serde(rename = "repository_selection")]
    pub(crate) selection: RepositorySelection,
    #[serde(rename = "total_count")]
    pub(crate) total: usize,
    #[serde(rename = "repositories")]
    pub(crate) repos: Vec<Repo>,
}

/// How an installation's repositories were chosen on GitHub: all of the account's, those created later included, or
/// those its admin selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RepositorySelection {
    All,
    Selected,
}

#[derive(Debug, Clone, Deserialize)]
pub struct User {
    pub id: u64,
    pub login: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub avatar_url: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Organization {
    pub id: u64,
    pub login: String,
    #[serde(default)]
    pub avatar_url: Option<String>,
}

/// The signed-in user's membership of an organisation.
#[derive(Debug, Clone, Deserialize)]
pub struct Membership {
    /// `active` or `pending` (invited).
    pub state: String,
    /// `admin` or `member`.
    pub role: String,
    pub organization: Organization,
    pub user: Account,
    /// A person's own account, which they administer alone: GitHub has no membership for it.
    #[serde(skip)]
    pub personal: bool,
}

impl Membership {
    pub fn is_admin(&self) -> bool {
        self.state == "active" && self.role == "admin"
    }
}

/// A user's permission on a repository.
#[derive(Debug, Clone, Deserialize)]
pub struct CollaboratorPermission {
    /// The base role: `admin`, `write`, `read` or `none`. GitHub maps `maintain` to `write`, `triage` to `read`,
    /// and a custom role to the role it is based on.
    pub permission: String,
    #[serde(default)]
    pub user: Option<Account>,
}

impl CollaboratorPermission {
    /// Whether the permission includes creating releases: Write, Maintain or Admin.
    pub fn can_release(&self) -> bool {
        matches!(self.permission.as_str(), "write" | "admin")
    }

    /// Whether the permission includes reading the repository: any role, Read and Triage included.
    pub fn can_read(&self) -> bool {
        matches!(self.permission.as_str(), "read" | "write" | "admin")
    }
}

/// A repository as a request names it: by `owner/name`, or by ID, which a rename, or another repository taking the
/// old name, does not change.
#[derive(Debug, Clone, Copy)]
pub enum RepoRef<'a> {
    Name(&'a str),
    Id(u64),
}

impl RepoRef<'_> {
    fn path(self) -> String {
        match self {
            Self::Name(name) => format!("/repos/{name}"),
            Self::Id(id) => format!("/repositories/{id}"),
        }
    }
}

/// Who GitHub lists as able to read a repository, as far as [`GitHub::repository_collaborators`] read.
#[derive(Debug, Clone)]
pub struct Collaborators {
    pub accounts: Vec<Collaborator>,
    /// More accounts can read the repository than the listing reads: `accounts` holds the first of them.
    pub truncated: bool,
}

impl Collaborators {
    /// How many of the accounts read are not the repository's admins.
    pub fn non_admins(&self) -> usize {
        self.accounts
            .iter()
            .filter(|a| !a.permissions.admin)
            .count()
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Collaborator {
    pub login: String,
    #[serde(default)]
    pub permissions: Permissions,
}

/// The most pages of [`PER_PAGE`] accounts [`GitHub::repository_collaborators`] reads.
const MAX_COLLABORATOR_PAGES: usize = 10;

/// A user access token from the web sign-in flow.
pub struct UserToken {
    pub access_token: String,
    /// Seconds until it expires; GitHub App user tokens last 8 hours.
    pub expires_in: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TreeEntry {
    pub path: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub sha: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Tree {
    pub tree: Vec<TreeEntry>,
    #[serde(default)]
    pub truncated: bool,
}

/// A commit, as the list-commits API gives it.
#[derive(Debug, Clone, Deserialize)]
pub struct Commit {
    pub sha: String,
    pub commit: CommitDetail,
    /// The GitHub account the commit's author email belongs to, if any.
    #[serde(default)]
    pub author: Option<CommitAccount>,
}

impl Commit {
    /// Whether our storage App made this commit: attributed to its bot account (`app_login`, `{slug}[bot]`) and
    /// signed by GitHub, since an author email alone could be anyone's.
    pub(crate) fn by_storage_app(&self, app_login: &str) -> bool {
        self.author.as_ref().is_some_and(|a| a.login == app_login)
            && self
                .commit
                .verification
                .as_ref()
                .is_some_and(|v| v.verified)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct CommitDetail {
    pub message: String,
    #[serde(default)]
    pub author: Option<Signature>,
    #[serde(default)]
    pub committer: Option<Signature>,
    #[serde(default)]
    pub verification: Option<Verification>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CommitAccount {
    pub login: String,
}

/// A commit's author or committer, as git records them.
#[derive(Debug, Clone, Deserialize)]
pub struct Signature {
    pub name: String,
    pub date: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Verification {
    pub verified: bool,
}

/// One file write: the file's current blob sha (`None` to create it), its new content, and the commit message.
pub struct FileWrite<'a> {
    pub path: &'a str,
    pub content: &'a [u8],
    pub sha: Option<&'a str>,
    pub message: &'a str,
}

pub enum Conditional<T> {
    NotModified,
    Modified { value: T, etag: Option<String> },
}

#[derive(Debug, Clone, Deserialize)]
pub struct Asset {
    pub id: u64,
    pub name: String,
    /// `sha256:<hex>`, computed by GitHub at upload.
    #[serde(default)]
    pub digest: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Release {
    pub id: u64,
    pub tag_name: String,
    pub draft: bool,
    #[serde(default)]
    pub immutable: bool,
    pub upload_url: String,
    #[serde(default)]
    pub assets: Vec<Asset>,
}

impl GitHub {
    pub fn new(config: &Config) -> Result<Self, GitHubError> {
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(Duration::from_secs(30))
            .build()?;
        let no_redirect = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            reader: App::new(&config.reader_app, &http)?,
            storage: App::new(&config.storage_app, &http)?,
            http,
            no_redirect,
            api: config.github_api.clone(),
            web: config.github_web.clone(),
            installation_tokens: moka::future::Cache::builder()
                .max_capacity(100_000)
                // Installation tokens last an hour; refresh well before that.
                .time_to_live(Duration::from_secs(45 * 60))
                .build(),
            paused: moka::future::Cache::builder()
                .max_capacity(100_000)
                .time_to_live(Duration::from_secs(60 * 60))
                .build(),
            allowances: moka::future::Cache::builder()
                .max_capacity(100_000)
                .time_to_live(Duration::from_secs(60 * 60))
                .build(),
            app_calls: tokio::sync::Semaphore::new(APP_CALL_CONCURRENCY),
            metrics: Metrics::default(),
        })
    }

    /// The client GitHub's calls and the Apps' KMS calls go over, whose timeout bounds each.
    pub(crate) fn http(&self) -> &reqwest::Client {
        &self.http
    }

    /// Sends a request to GitHub, honouring its rate limits: a token GitHub asked to wait is not used again until
    /// then, a wait of a few seconds is taken inside the request, and a longer one fails with
    /// [`GitHubError::RateLimited`], which reaches Cargo as 503 with `Retry-After`. A 502, 503 or 504 is retried
    /// with backoff, for methods that are safe to repeat; one left after that reaches Cargo as 503 with `Retry-After`
    /// too ([`GitHubError::is_unavailable`]). Every attempt is recorded in the metrics.
    async fn send(&self, request: RequestBuilder) -> Result<Response, GitHubError> {
        let (client, request) = request.build_split();
        let mut request = Some(request?);
        let key: [u8; 32] = Sha256::digest(
            request
                .as_ref()
                .expect("built")
                .headers()
                .get(header::AUTHORIZATION)
                .map(|v| v.as_bytes())
                .unwrap_or_default(),
        )
        .into();
        let method = request.as_ref().expect("built").method().clone();
        let repeatable = matches!(
            method,
            Method::GET | Method::HEAD | Method::PUT | Method::DELETE
        );
        let mut backoff = SERVER_ERROR_BACKOFF.iter();
        let mut waited = false;
        loop {
            let now = now_secs();
            if let Some(until) = self.paused.get(&key).await.filter(|&until| until > now) {
                let wait = until - now;
                if waited || wait > MAX_INLINE_WAIT_SECS {
                    return Err(GitHubError::RateLimited { retry_after: wait });
                }
                waited = true;
                tokio::time::sleep(Duration::from_secs(wait)).await;
                continue;
            }
            // A body that cannot be copied (none of ours) is sent once, without retries.
            let original = request.as_ref().expect("kept until a last attempt");
            let (attempt, last) = match original.try_clone() {
                Some(copy) => (copy, false),
                None => (request.take().expect("present"), true),
            };
            let started = std::time::Instant::now();
            let result = client.execute(attempt).await;
            self.metrics.record(
                result.as_ref().map_or(Outcome::Error, Outcome::of),
                started.elapsed(),
            );
            let response = secondary_limit_checked(result?).await?;
            if let Some(allowance) = Allowance::of(&response) {
                self.allowances.insert(key, allowance).await;
            }
            if let Some(wait) = rate_limit_wait(&response, now) {
                self.paused.insert(key, now + wait).await;
                log::warn!(wait = wait, method:% = method; "GitHub rate limit");
                // GitHub did not act on a rate-limited request, so sending it again is safe whatever its method.
                if !last && !waited && wait <= MAX_INLINE_WAIT_SECS {
                    waited = true;
                    tokio::time::sleep(Duration::from_secs(wait)).await;
                    continue;
                }
                return Err(GitHubError::RateLimited { retry_after: wait });
            }
            let status = response.status();
            let flaky = matches!(status.as_u16(), 502..=504);
            if flaky
                && repeatable
                && !last
                && let Some(delay) = backoff.next()
            {
                log::warn!(status:% = status, method:% = method; "GitHub server error; retrying");
                tokio::time::sleep(*delay).await;
                continue;
            }
            return Ok(response);
        }
    }

    /// The outcomes and latencies of our recent calls to GitHub.
    pub fn metrics(&self) -> &Metrics {
        &self.metrics
    }

    fn url(&self, path: &str) -> Url {
        self.api
            .join(path.trim_start_matches('/'))
            .expect("API paths are valid URL paths")
    }

    fn request(&self, method: Method, path: &str, token: &str) -> RequestBuilder {
        with_headers(self.http.request(method, self.url(path)), token)
    }

    fn app(&self, kind: AppKind) -> &App {
        match kind {
            AppKind::Reader => &self.reader,
            AppKind::Storage => &self.storage,
        }
    }

    /// The configured ID of one of our Apps, for logs that say which App to check.
    pub fn app_id(&self, kind: AppKind) -> u64 {
        self.app(kind).id
    }

    // --- App and installation authentication ---

    /// Calls GitHub as one of our Apps, the only way a call is signed with an App's JWT, under
    /// [`APP_CALL_CONCURRENCY`]. The permit is held for this one request, its answer read included, and never while
    /// awaiting another call, so callers holding other bounds can't deadlock on it.
    async fn app_call<T: DeserializeOwned>(
        &self,
        kind: AppKind,
        method: Method,
        path: &str,
        query: &[(&str, usize)],
    ) -> Result<T, GitHubError> {
        let _permit = self
            .app_calls
            .acquire()
            .await
            .expect("the App-call bound is never closed");
        let jwt = self.app(kind).jwt().await?;
        let request = self.request(method, path, &jwt).query(query);
        app_json(kind, request.send_via(self).await?).await
    }

    pub async fn installations(&self, kind: AppKind) -> Result<Vec<Installation>, GitHubError> {
        let mut all = Vec::new();
        for page in 1.. {
            let batch: Vec<Installation> = self
                .app_call(
                    kind,
                    Method::GET,
                    "/app/installations",
                    &[("per_page", PER_PAGE), ("page", page)],
                )
                .await?;
            let done = batch.len() < PER_PAGE;
            all.extend(batch);
            if done {
                break;
            }
        }
        Ok(all)
    }

    /// What is left of an installation's hourly allowance, as of our latest call with its current token. `None`
    /// before the first call with it.
    pub async fn installation_allowance(
        &self,
        kind: AppKind,
        installation_id: u64,
    ) -> Option<Allowance> {
        let token = self
            .installation_tokens
            .get(&(kind, installation_id))
            .await?;
        let key: [u8; 32] = Sha256::digest(format!("Bearer {token}").as_bytes()).into();
        self.allowances
            .get(&key)
            .await
            .filter(|a| a.resets_at > now_secs())
    }

    pub async fn installation_token(
        &self,
        kind: AppKind,
        installation_id: u64,
    ) -> Result<String, GitHubError> {
        #[derive(Deserialize)]
        struct TokenResponse {
            token: String,
        }
        self.installation_tokens
            .try_get_with((kind, installation_id), async {
                let response: TokenResponse = self
                    .app_call(
                        kind,
                        Method::POST,
                        &format!("/app/installations/{installation_id}/access_tokens"),
                        &[],
                    )
                    .await?;
                Ok::<_, GitHubError>(response.token)
            })
            .await
            .map_err(Arc::unwrap_or_clone)
    }

    /// An App's installation on an organisation, if it is installed there.
    pub async fn org_installation(
        &self,
        kind: AppKind,
        org: &str,
    ) -> Result<Option<Installation>, GitHubError> {
        self.installation_at(kind, &format!("/orgs/{org}/installation"))
            .await
    }

    /// An App's installation on a personal account, if it is installed there.
    pub async fn user_installation(
        &self,
        kind: AppKind,
        login: &str,
    ) -> Result<Option<Installation>, GitHubError> {
        self.installation_at(kind, &format!("/users/{login}/installation"))
            .await
    }

    /// An App's installation on an organisation or a personal account.
    pub async fn account_installation(
        &self,
        kind: AppKind,
        login: &str,
        personal: bool,
    ) -> Result<Option<Installation>, GitHubError> {
        if personal {
            self.user_installation(kind, login).await
        } else {
            self.org_installation(kind, login).await
        }
    }

    async fn installation_at(
        &self,
        kind: AppKind,
        path: &str,
    ) -> Result<Option<Installation>, GitHubError> {
        match self.app_call(kind, Method::GET, path, &[]).await {
            Ok(installation) => Ok(Some(installation)),
            Err(GitHubError::NotFound) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The repositories an installation token has access to, and how they were chosen.
    pub async fn installation_repositories(
        &self,
        token: &str,
    ) -> Result<InstallationRepos, GitHubError> {
        let mut repos = Vec::new();
        let mut page = 1;
        let selection = loop {
            let batch = self.installation_repositories_page(token, page).await?;
            let empty = batch.repos.is_empty();
            repos.extend(batch.repos);
            if empty || repos.len() >= batch.total {
                break batch.selection;
            }
            page += 1;
        };
        Ok(InstallationRepos { selection, repos })
    }

    /// One page, from 1, of [`PER_PAGE`] of the repositories an installation token has access to.
    pub(crate) async fn installation_repositories_page(
        &self,
        token: &str,
        page: usize,
    ) -> Result<InstallationReposPage, GitHubError> {
        json(
            self.request(Method::GET, "/installation/repositories", token)
                .query(&[("per_page", PER_PAGE), ("page", page)])
                .send_via(self)
                .await?,
        )
        .await
    }

    /// The number of an organisation's members, with an installation token that may read them. Outside
    /// collaborators and pending invitations are not members.
    pub async fn org_member_count(&self, token: &str, org: &str) -> Result<u64, GitHubError> {
        let mut count = 0;
        for page in 1.. {
            let batch: Vec<serde::de::IgnoredAny> = json(
                self.request(Method::GET, &format!("/orgs/{org}/members"), token)
                    .query(&[("per_page", PER_PAGE), ("page", page)])
                    .send_via(self)
                    .await?,
            )
            .await?;
            count += batch.len() as u64;
            if batch.len() < PER_PAGE {
                break;
            }
        }
        Ok(count)
    }

    /// A user's permission on a repository, with an installation token that can read the repository's metadata.
    /// `None` if they are not a collaborator, or there is no such user.
    pub async fn collaborator_permission(
        &self,
        token: &str,
        repo: RepoRef<'_>,
        username: &str,
    ) -> Result<Option<CollaboratorPermission>, GitHubError> {
        match json(
            self.request(
                Method::GET,
                &format!("{}/collaborators/{username}/permission", repo.path()),
                token,
            )
            .send_via(self)
            .await?,
        )
        .await
        {
            Ok(permission) => Ok(Some(permission)),
            Err(GitHubError::NotFound) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Every account that can read a repository (`owner/name`), with an installation token that can read its
    /// metadata: outside and direct collaborators, and members through a team, the organisation's base permission
    /// or ownership. It reads at most [`MAX_COLLABORATOR_PAGES`] pages, then asks for one account past them to set
    /// `truncated`.
    pub async fn repository_collaborators(
        &self,
        token: &str,
        repo: &str,
    ) -> Result<Collaborators, GitHubError> {
        let page = |page: usize, per_page: usize| async move {
            json::<Vec<Collaborator>>(
                self.request(Method::GET, &format!("/repos/{repo}/collaborators"), token)
                    .query(&[("affiliation", "all")])
                    .query(&[("per_page", per_page), ("page", page)])
                    .send_via(self)
                    .await?,
            )
            .await
        };
        let mut accounts = Vec::new();
        for n in 1..=MAX_COLLABORATOR_PAGES {
            let batch = page(n, PER_PAGE).await?;
            let full = batch.len() == PER_PAGE;
            accounts.extend(batch);
            if !full {
                return Ok(Collaborators {
                    accounts,
                    truncated: false,
                });
            }
        }
        let past = page(MAX_COLLABORATOR_PAGES * PER_PAGE + 1, 1).await?;
        Ok(Collaborators {
            accounts,
            truncated: !past.is_empty(),
        })
    }

    // --- Calls with the caller's token ---

    pub async fn user(&self, token: &str) -> Result<User, GitHubError> {
        json(
            self.request(Method::GET, "/user", token)
                .send_via(self)
                .await?,
        )
        .await
    }

    /// The organisations the user belongs to.
    pub async fn user_orgs(&self, token: &str) -> Result<Vec<Organization>, GitHubError> {
        let mut all = Vec::new();
        for page in 1.. {
            let batch: Vec<Organization> = json(
                self.request(Method::GET, "/user/orgs", token)
                    .query(&[("per_page", PER_PAGE), ("page", page)])
                    .send_via(self)
                    .await?,
            )
            .await?;
            let done = batch.len() < PER_PAGE;
            all.extend(batch);
            if done {
                break;
            }
        }
        Ok(all)
    }

    /// Exchanges a web sign-in flow's code for a user access token.
    pub async fn exchange_code(
        &self,
        client_id: &str,
        client_secret: &str,
        code: &str,
        redirect_uri: &str,
    ) -> Result<UserToken, GitHubError> {
        #[derive(Deserialize)]
        struct Response {
            access_token: Option<String>,
            expires_in: Option<u64>,
            error: Option<String>,
        }
        let url = self
            .web
            .join("login/oauth/access_token")
            .expect("a valid URL path");
        let response: Response = json(
            self.http
                .post(url)
                .header(header::ACCEPT, "application/json")
                .form(&[
                    ("client_id", client_id),
                    ("client_secret", client_secret),
                    ("code", code),
                    ("redirect_uri", redirect_uri),
                ])
                .send_via(self)
                .await?,
        )
        .await?;
        match response.access_token {
            Some(access_token) => Ok(UserToken {
                access_token,
                expires_in: response.expires_in,
            }),
            None => Err(web_flow_error(response.error)),
        }
    }

    /// Revokes the App's grant for the user behind `token`: every token GitHub has issued to that user for this App,
    /// on every device, stops working, and so does the refresh token. Other users are unaffected. A token GitHub no
    /// longer knows (already revoked) is not an error.
    pub async fn revoke_grant(
        &self,
        client_id: &str,
        client_secret: &str,
        token: &str,
    ) -> Result<(), GitHubError> {
        let response = self
            .http
            .delete(self.url(&format!("/applications/{client_id}/grant")))
            .basic_auth(client_id, Some(client_secret))
            .header(header::ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .json(&serde_json::json!({ "access_token": token }))
            .send_via(self)
            .await?;
        if matches!(
            response.status(),
            StatusCode::NOT_FOUND | StatusCode::UNPROCESSABLE_ENTITY
        ) {
            return Ok(());
        }
        check(response).await.map(|_| ())
    }

    /// Revokes `token` alone, as signing out of one browser does: the user's other tokens for this App, their other
    /// sessions and the credential provider's tokens, keep working, unlike [`Self::revoke_grant`]. A token GitHub no
    /// longer knows (already revoked) is not an error.
    pub async fn revoke_token(
        &self,
        client_id: &str,
        client_secret: &str,
        token: &str,
    ) -> Result<(), GitHubError> {
        let response = self
            .http
            .delete(self.url(&format!("/applications/{client_id}/token")))
            .basic_auth(client_id, Some(client_secret))
            .header(header::ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .json(&serde_json::json!({ "access_token": token }))
            .send_via(self)
            .await?;
        if matches!(
            response.status(),
            StatusCode::NOT_FOUND | StatusCode::UNPROCESSABLE_ENTITY
        ) {
            return Ok(());
        }
        check(response).await.map(|_| ())
    }

    /// Whether GitHub issued `token` to the App with OAuth client ID `client_id`. A token of another App, or one GitHub
    /// no longer knows (expired or revoked), is `false`; a refusal of the client credentials is
    /// [`GitHubError::ClientSecretRefused`], never a verdict on the token.
    pub async fn token_is_for_app(
        &self,
        client_id: &str,
        client_secret: &str,
        token: &str,
    ) -> Result<bool, GitHubError> {
        let response = self
            .http
            .post(self.url(&format!("/applications/{client_id}/token")))
            .basic_auth(client_id, Some(client_secret))
            .header(header::ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .json(&serde_json::json!({ "access_token": token }))
            .send_via(self)
            .await?;
        match response.status() {
            StatusCode::NOT_FOUND | StatusCode::UNPROCESSABLE_ENTITY => Ok(false),
            StatusCode::UNAUTHORIZED => Err(GitHubError::ClientSecretRefused),
            _ => check(response).await.map(|_| true),
        }
    }

    /// The repositories in an installation that the user behind a GitHub App user token can access, with their
    /// permissions (SPEC §6.3). A user with no access to the installation gets an empty list.
    pub async fn user_installation_repositories(
        &self,
        token: &str,
        installation_id: u64,
    ) -> Result<Vec<Repo>, GitHubError> {
        #[derive(Deserialize)]
        struct Page {
            total_count: usize,
            repositories: Vec<Repo>,
        }
        let page = |n: usize| async move {
            json::<Page>(
                self.request(
                    Method::GET,
                    &format!("/user/installations/{installation_id}/repositories"),
                    token,
                )
                .query(&[("per_page", PER_PAGE), ("page", n)])
                .send_via(self)
                .await?,
            )
            .await
        };
        let first = match page(1).await {
            Ok(first) => first,
            Err(GitHubError::NotFound) => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        // The first page says how many there are; the rest are fetched a few at a time rather than one after
        // another, so a developer in an organisation with thousands of repositories is not kept waiting.
        let pages = first.total_count.div_ceil(PER_PAGE);
        let mut all = first.repositories;
        let requests: Vec<_> = (2..=pages).map(page).collect();
        let rest: Vec<Page> = futures_util::stream::iter(requests)
            .buffered(PAGE_CONCURRENCY)
            .try_collect()
            .await?;
        for batch in rest {
            all.extend(batch.repositories);
        }
        Ok(all)
    }

    /// A repository by `owner/name`, as seen by `token`. `None` if it does not exist or the token cannot see it.
    pub async fn repository(
        &self,
        token: &str,
        full_name: &str,
    ) -> Result<Option<Repo>, GitHubError> {
        match json(
            self.request(Method::GET, &format!("/repos/{full_name}"), token)
                .send_via(self)
                .await?,
        )
        .await
        {
            Ok(repo) => Ok(Some(repo)),
            Err(GitHubError::NotFound) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// A repository by ID, as seen by `token`. `None` if the token cannot see it.
    pub async fn repository_by_id(
        &self,
        token: &str,
        id: u64,
    ) -> Result<Option<Repo>, GitHubError> {
        match json(
            self.request(Method::GET, &format!("/repositories/{id}"), token)
                .send_via(self)
                .await?,
        )
        .await
        {
            Ok(repo) => Ok(Some(repo)),
            Err(GitHubError::NotFound) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The user's membership of an organisation. `None` if they are not a member, or if the token may not read
    /// memberships (a personal access token without `read:org`).
    pub async fn org_membership(
        &self,
        token: &str,
        org: &str,
    ) -> Result<Option<Membership>, GitHubError> {
        match json(
            self.request(Method::GET, &format!("/user/memberships/orgs/{org}"), token)
                .send_via(self)
                .await?,
        )
        .await
        {
            Ok(membership) => Ok(Some(membership)),
            Err(GitHubError::NotFound)
            | Err(GitHubError::Status {
                status: StatusCode::FORBIDDEN,
                ..
            }) => Ok(None),
            Err(e) => Err(e),
        }
    }

    // --- Storage repository: tree, blobs and contents ---

    /// The full tree of a branch, fetched conditionally: GitHub does not count a 304 against the rate limit.
    pub async fn tree(
        &self,
        token: &str,
        repo: &str,
        branch: &str,
        etag: Option<&str>,
    ) -> Result<Conditional<Tree>, GitHubError> {
        let mut request = self
            .request(
                Method::GET,
                &format!("/repos/{repo}/git/trees/{branch}"),
                token,
            )
            .query(&[("recursive", "1")]);
        if let Some(etag) = etag {
            request = request.header(header::IF_NONE_MATCH, etag);
        }
        let response = request.send_via(self).await?;
        if response.status() == StatusCode::NOT_MODIFIED {
            return Ok(Conditional::NotModified);
        }
        // A repository with no commits yet, such as a newly created storage repository, has no tree: GitHub answers
        // 409 "Git Repository is empty". It holds no files.
        if response.status() == StatusCode::CONFLICT {
            return Ok(Conditional::Modified {
                value: Tree {
                    tree: Vec::new(),
                    truncated: false,
                },
                etag: None,
            });
        }
        let etag = response
            .headers()
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let value: Tree = json(response).await?;
        Ok(Conditional::Modified { value, etag })
    }

    /// The entries at the root of a branch, one level deep: what it costs is bounded by the root's size, where
    /// [`Self::tree`] reads every file in the repository. A repository with no commits has none.
    pub async fn root_entries(
        &self,
        token: &str,
        repo: &str,
        branch: &str,
    ) -> Result<Vec<TreeEntry>, GitHubError> {
        let response = self
            .request(
                Method::GET,
                &format!("/repos/{repo}/git/trees/{branch}"),
                token,
            )
            .send_via(self)
            .await?;
        if response.status() == StatusCode::CONFLICT {
            return Ok(Vec::new());
        }
        let tree: Tree = json(response).await?;
        if tree.truncated {
            return Err(GitHubError::Unexpected {
                reason: "a repository's root has more entries than GitHub lists at once".into(),
            });
        }
        Ok(tree.tree)
    }

    pub async fn blob(&self, token: &str, repo: &str, sha: &str) -> Result<Bytes, GitHubError> {
        #[derive(Deserialize)]
        struct Blob {
            content: String,
            encoding: String,
        }
        let response = self
            .request(
                Method::GET,
                &format!("/repos/{repo}/git/blobs/{sha}"),
                token,
            )
            .send_via(self)
            .await?;
        let body = capped_body(check(response).await?, MAX_BLOB_RESPONSE_BYTES).await?;
        let blob: Blob = serde_json::from_slice(&body).map_err(|_| GitHubError::Unexpected {
            reason: "a blob answer that is not JSON".into(),
        })?;
        match blob.encoding.as_str() {
            "base64" => decode_base64(&blob.content).map(Bytes::from),
            "utf-8" => Ok(Bytes::from(blob.content.into_bytes())),
            other => Err(GitHubError::Unexpected {
                reason: format!("blob encoding {other}"),
            }),
        }
    }

    /// A branch's commits, newest first; with `path`, only those that changed that file or directory.
    pub async fn commits(
        &self,
        token: &str,
        repo: &str,
        branch: &str,
        path: Option<&str>,
    ) -> Result<Vec<Commit>, GitHubError> {
        Ok(self.commits_since(token, repo, branch, path, None).await?.0)
    }

    /// The newest commit on `branch` that changed `path`, in one request; `None` when none did.
    pub async fn last_commit(
        &self,
        token: &str,
        repo: &str,
        branch: &str,
        path: &str,
    ) -> Result<Option<Commit>, GitHubError> {
        let request = self
            .request(Method::GET, &format!("/repos/{repo}/commits"), token)
            .query(&[("sha", branch), ("path", path), ("per_page", "1")]);
        match json::<Vec<Commit>>(request.send_via(self).await?).await {
            Ok(commits) => Ok(commits.into_iter().next()),
            // An empty repository has no commits: GitHub answers 409 "Git Repository is empty".
            Err(GitHubError::Status {
                status: StatusCode::CONFLICT,
                ..
            }) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The blob sha of the file at `path` as commit `commit` left it; `None` when it held no file there.
    pub async fn file_sha_at(
        &self,
        token: &str,
        repo: &str,
        path: &str,
        commit: &str,
    ) -> Result<Option<String>, GitHubError> {
        #[derive(Deserialize)]
        struct File {
            sha: String,
        }
        let request = self
            .request(
                Method::GET,
                &format!("/repos/{repo}/contents/{path}"),
                token,
            )
            .query(&[("ref", commit)]);
        match json::<File>(request.send_via(self).await?).await {
            Ok(file) => Ok(Some(file.sha)),
            Err(GitHubError::NotFound) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Like [`Self::commits`], but stops at `known`, a commit already seen: returns the newer commits, newest first,
    /// and whether `known` was reached. Not reached (history rewritten, or `known` is `None`) means the list is the
    /// whole history.
    pub async fn commits_since(
        &self,
        token: &str,
        repo: &str,
        branch: &str,
        path: Option<&str>,
        known: Option<&str>,
    ) -> Result<(Vec<Commit>, bool), GitHubError> {
        let mut all = Vec::new();
        for page in 1.. {
            let mut request = self
                .request(Method::GET, &format!("/repos/{repo}/commits"), token)
                .query(&[("sha", branch)])
                .query(&[("per_page", PER_PAGE), ("page", page)]);
            if let Some(path) = path {
                request = request.query(&[("path", path)]);
            }
            let batch: Vec<Commit> = match json(request.send_via(self).await?).await {
                Ok(batch) => batch,
                // An empty repository has no commits: GitHub answers 409 "Git Repository is empty".
                Err(GitHubError::Status {
                    status: StatusCode::CONFLICT,
                    ..
                }) => break,
                Err(e) => return Err(e),
            };
            let done = batch.len() < PER_PAGE;
            for commit in batch {
                if known == Some(commit.sha.as_str()) {
                    return Ok((all, true));
                }
                all.push(commit);
            }
            if done {
                break;
            }
        }
        Ok((all, false))
    }

    /// Creates or updates one file in one commit. A mismatch between `write.sha` and the file's current blob sha
    /// is a [`GitHubError::Conflict`]. Returns the new blob sha.
    /// `branch` is `None` for the repository's default branch, which also works in an empty repository, where the
    /// write becomes the first commit.
    pub async fn put_file(
        &self,
        token: &str,
        repo: &str,
        branch: Option<&str>,
        write: FileWrite<'_>,
    ) -> Result<String, GitHubError> {
        #[derive(Serialize)]
        struct Body<'a> {
            message: &'a str,
            content: String,
            #[serde(skip_serializing_if = "Option::is_none")]
            branch: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            sha: Option<&'a str>,
        }
        #[derive(Deserialize)]
        struct Content {
            sha: String,
        }
        #[derive(Deserialize)]
        struct Response {
            content: Content,
        }
        let response = self
            .request(
                Method::PUT,
                &format!("/repos/{repo}/contents/{}", write.path),
                token,
            )
            .json(&Body {
                message: write.message,
                content: base64::engine::general_purpose::STANDARD.encode(write.content),
                branch,
                sha: write.sha,
            })
            .send_via(self)
            .await?;
        let status = response.status();
        if status == StatusCode::CONFLICT || status == StatusCode::UNPROCESSABLE_ENTITY {
            return Err(GitHubError::Conflict);
        }
        let response: Response = json(response).await?;
        Ok(response.content.sha)
    }

    // --- Releases ---

    pub async fn release_by_tag(
        &self,
        token: &str,
        repo: &str,
        tag: &str,
    ) -> Result<Option<Release>, GitHubError> {
        match json(
            self.request(
                Method::GET,
                &format!("/repos/{repo}/releases/tags/{tag}"),
                token,
            )
            .send_via(self)
            .await?,
        )
        .await
        {
            Ok(release) => Ok(Some(release)),
            Err(GitHubError::NotFound) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Draft releases with this tag among the repository's newest 100, in one call whatever the repository holds.
    /// Drafts have no tag yet, so they are found by listing. GitHub lists newest first, and a stale draft comes
    /// from a recent attempt at the same version, so it is on this page; an older one stays an untagged draft that
    /// no reader sees and that does not stop a new draft with its tag from being published.
    pub async fn drafts_for_tag(
        &self,
        token: &str,
        repo: &str,
        tag: &str,
    ) -> Result<Vec<Release>, GitHubError> {
        let newest: Vec<Release> = json(
            self.request(Method::GET, &format!("/repos/{repo}/releases"), token)
                .query(&[("per_page", PER_PAGE), ("page", 1)])
                .send_via(self)
                .await?,
        )
        .await?;
        Ok(newest
            .into_iter()
            .filter(|r| r.draft && r.tag_name == tag)
            .collect())
    }

    /// Every release of the repository, drafts included, with their assets: one call per 100.
    pub async fn releases(&self, token: &str, repo: &str) -> Result<Vec<Release>, GitHubError> {
        let mut all = Vec::new();
        for page in 1.. {
            let batch: Vec<Release> = json(
                self.request(Method::GET, &format!("/repos/{repo}/releases"), token)
                    .query(&[("per_page", PER_PAGE), ("page", page)])
                    .send_via(self)
                    .await?,
            )
            .await?;
            let done = batch.len() < PER_PAGE;
            all.extend(batch);
            if done {
                break;
            }
        }
        Ok(all)
    }

    pub async fn create_draft_release(
        &self,
        token: &str,
        repo: &str,
        tag: &str,
        target: &str,
        body: &str,
    ) -> Result<Release, GitHubError> {
        json(
            self.request(Method::POST, &format!("/repos/{repo}/releases"), token)
                .json(&serde_json::json!({
                    "tag_name": tag,
                    "target_commitish": target,
                    "name": tag,
                    "body": body,
                    "draft": true,
                }))
                .send_via(self)
                .await?,
        )
        .await
    }

    pub async fn upload_asset(
        &self,
        token: &str,
        release: &Release,
        name: &str,
        content: Bytes,
    ) -> Result<Asset, GitHubError> {
        // `upload_url` is a URI template: `https://uploads.github.com/repos/o/r/releases/1/assets{?name,label}`.
        let base = release
            .upload_url
            .split('{')
            .next()
            .unwrap_or(&release.upload_url);
        let url = Url::parse(base).map_err(|e| GitHubError::Unexpected {
            reason: e.to_string(),
        })?;
        json(
            with_headers(self.http.post(url), token)
                .query(&[("name", name)])
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .body(content)
                .send_via(self)
                .await?,
        )
        .await
    }

    pub async fn publish_release(
        &self,
        token: &str,
        repo: &str,
        release_id: u64,
    ) -> Result<Release, GitHubError> {
        json(
            self.request(
                Method::PATCH,
                &format!("/repos/{repo}/releases/{release_id}"),
                token,
            )
            .json(&serde_json::json!({ "draft": false }))
            .send_via(self)
            .await?,
        )
        .await
    }

    pub async fn delete_release(
        &self,
        token: &str,
        repo: &str,
        release_id: u64,
    ) -> Result<(), GitHubError> {
        check(
            self.request(
                Method::DELETE,
                &format!("/repos/{repo}/releases/{release_id}"),
                token,
            )
            .send_via(self)
            .await?,
        )
        .await
        .map(drop)
    }

    /// The short-lived signed URL GitHub redirects to for an asset's bytes (SPEC §4.3).
    pub async fn asset_download_url(
        &self,
        token: &str,
        repo: &str,
        asset_id: u64,
    ) -> Result<String, GitHubError> {
        let response = with_accept(
            self.no_redirect
                .get(self.url(&format!("/repos/{repo}/releases/assets/{asset_id}"))),
            token,
            "application/octet-stream",
        )
        .send_via(self)
        .await?;
        redirect_location(response).await
    }

    /// A branch's files as one tar.gz, as GitHub archives it: under one top directory, and possibly of a newer commit
    /// than a tree read just before. GitHub redirects to a signed download, read on a blocking thread; one past
    /// [`MAX_ARCHIVE_BYTES`] is refused with [`GitHubError::TooLarge`].
    pub(crate) async fn archive(
        &self,
        token: &str,
        repo: &str,
        branch: &str,
    ) -> Result<CappedDownload<GitHubError>, GitHubError> {
        let response = with_headers(
            self.no_redirect
                .get(self.url(&format!("/repos/{repo}/tarball/{branch}"))),
            token,
        )
        .send_via(self)
        .await?;
        let url = redirect_location(response).await?;
        let mut response = check(self.http.get(url).send_via(self).await?).await?;
        // Its reader runs on a blocking thread, which waits here for each chunk from the runtime.
        let runtime = tokio::runtime::Handle::current();
        CappedDownload::new(response.content_length(), MAX_ARCHIVE_BYTES, move || {
            Ok(runtime.block_on(response.chunk())?)
        })
    }

    /// Fetches a signed URL from [`Self::asset_download_url`]. No credentials: the signature authorises it. One past
    /// `max_bytes` is refused with [`GitHubError::TooLarge`].
    pub async fn download(&self, url: &str, max_bytes: u64) -> Result<Bytes, GitHubError> {
        capped_body(
            check(self.http.get(url).send_via(self).await?).await?,
            max_bytes,
        )
        .await
    }
}

/// Where GitHub redirected a download to: a short-lived signed URL that needs no credentials.
async fn redirect_location(response: Response) -> Result<String, GitHubError> {
    if !response.status().is_redirection() {
        check(response).await?;
        return Err(GitHubError::Unexpected {
            reason: "a download did not redirect".into(),
        });
    }
    response
        .headers()
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
        .ok_or_else(|| GitHubError::Unexpected {
            reason: "redirect without Location".into(),
        })
}

fn with_headers(request: RequestBuilder, token: &str) -> RequestBuilder {
    with_accept(request, token, "application/vnd.github+json")
}

fn with_accept(request: RequestBuilder, token: &str, accept: &str) -> RequestBuilder {
    request
        .bearer_auth(token)
        .header(header::ACCEPT, accept)
        .header("X-GitHub-Api-Version", "2022-11-28")
}

/// The longest wait for GitHub's rate limit taken inside a request; longer waits fail with `Retry-After`.
const MAX_INLINE_WAIT_SECS: u64 = 3;
/// Delays before retrying a request GitHub answered with 502, 503 or 504.
const SERVER_ERROR_BACKOFF: [Duration; 2] = [Duration::from_millis(500), Duration::from_secs(1)];
/// GitHub's advice when a secondary rate limit gives no time: wait at least a minute.
const SECONDARY_LIMIT_WAIT_SECS: u64 = 60;

trait SendVia {
    async fn send_via(self, gh: &GitHub) -> Result<Response, GitHubError>;
}

impl SendVia for RequestBuilder {
    async fn send_via(self, gh: &GitHub) -> Result<Response, GitHubError> {
        gh.send(self).await
    }
}

/// How long GitHub asks us to wait, if the response is a rate limit (GitHub's REST API docs, "Rate limits"): the
/// `Retry-After` it gives; or, with no calls left, until `x-ratelimit-reset`; or a minute for any other 429.
fn rate_limit_wait(response: &Response, now: u64) -> Option<u64> {
    let status = response.status();
    if status != StatusCode::FORBIDDEN && status != StatusCode::TOO_MANY_REQUESTS {
        return None;
    }
    let headers = response.headers();
    let number = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
    };
    if let Some(seconds) = number("retry-after") {
        return Some(seconds.max(1));
    }
    if headers
        .get("x-ratelimit-remaining")
        .is_some_and(|v| v.as_bytes() == b"0")
    {
        return Some(
            number("x-ratelimit-reset").map_or(SECONDARY_LIMIT_WAIT_SECS, |reset| {
                reset.saturating_sub(now).max(1)
            }),
        );
    }
    (status == StatusCode::TOO_MANY_REQUESTS).then_some(SECONDARY_LIMIT_WAIT_SECS)
}

/// A 403 is either a permission refusal or a secondary rate limit that came without `Retry-After`; only the body
/// tells them apart. Such a limit is given a `Retry-After` of a minute, so [`rate_limit_wait`] sees it; anything
/// else comes back unchanged.
async fn secondary_limit_checked(response: Response) -> Result<Response, GitHubError> {
    let headers = response.headers();
    if response.status() != StatusCode::FORBIDDEN
        || headers.contains_key("retry-after")
        || headers.contains_key("x-ratelimit-remaining") && headers["x-ratelimit-remaining"] == "0"
    {
        return Ok(response);
    }
    let status = response.status();
    let mut headers = response.headers().clone();
    let body = response.bytes().await?;
    if String::from_utf8_lossy(&body)
        .to_ascii_lowercase()
        .contains("secondary rate limit")
    {
        headers.insert(
            "retry-after",
            header::HeaderValue::from(SECONDARY_LIMIT_WAIT_SECS),
        );
    }
    let mut rebuilt = axum::http::Response::new(body);
    *rebuilt.status_mut() = status;
    *rebuilt.headers_mut() = headers;
    Ok(Response::from(rebuilt))
}

/// Maps GitHub's error responses to [`GitHubError`].
async fn check(response: Response) -> Result<Response, GitHubError> {
    let status = response.status();
    if status.is_success() || status.is_redirection() {
        return Ok(response);
    }
    let headers = response.headers();
    if status == StatusCode::FORBIDDEN
        && let Some(sso) = headers.get("x-github-sso").and_then(|v| v.to_str().ok())
    {
        // `required; url=https://github.com/orgs/acme/sso?authorization_request=…`
        let url = sso
            .split(';')
            .find_map(|part| part.trim().strip_prefix("url="))
            .unwrap_or("https://github.com/settings/tokens")
            .to_owned();
        return Err(GitHubError::Sso { url });
    }
    let rate_limited = headers
        .get("x-ratelimit-remaining")
        .is_some_and(|v| v.as_bytes() == b"0");
    match status {
        StatusCode::UNAUTHORIZED => Err(GitHubError::Unauthorized),
        StatusCode::NOT_FOUND => Err(GitHubError::NotFound),
        StatusCode::TOO_MANY_REQUESTS => Err(GitHubError::RateLimited {
            retry_after: SECONDARY_LIMIT_WAIT_SECS,
        }),
        StatusCode::FORBIDDEN if rate_limited => Err(GitHubError::RateLimited {
            retry_after: SECONDARY_LIMIT_WAIT_SECS,
        }),
        _ => Err(GitHubError::Status {
            status,
            request_id: RequestId::from_header(headers, "x-github-request-id"),
        }),
    }
}

/// A response's body read whole, refused with [`GitHubError::TooLarge`] when it declares or sends more than
/// `max_bytes`: reading stops at the first chunk past it.
async fn capped_body(mut response: Response, max_bytes: u64) -> Result<Bytes, GitHubError> {
    let mut cap = Cap::new(response.content_length(), max_bytes)?;
    let mut body = BytesMut::new();
    while let Some(chunk) = response.chunk().await? {
        cap.take(chunk.len())?;
        body.extend_from_slice(&chunk);
    }
    Ok(body.freeze())
}

async fn json<T: DeserializeOwned>(response: Response) -> Result<T, GitHubError> {
    Ok(check(response).await?.json().await?)
}

/// [`json`] for a call made with one of our Apps' JWTs, where a 401 is GitHub refusing the App itself, never a
/// caller's token. Every call signed by `App::jwt` reads its answer through this.
async fn app_json<T: DeserializeOwned>(app: AppKind, response: Response) -> Result<T, GitHubError> {
    json(response).await.map_err(|e| app_error(app, e))
}

fn app_error(app: AppKind, e: GitHubError) -> GitHubError {
    match e {
        GitHubError::Unauthorized => GitHubError::AppRefused { app },
        other => other,
    }
}

fn decode_base64(content: &str) -> Result<Vec<u8>, GitHubError> {
    // GitHub wraps base64 content at 60 characters.
    let compact: String = content.chars().filter(|c| !c.is_whitespace()).collect();
    base64::engine::general_purpose::STANDARD
        .decode(compact)
        .map_err(|e| GitHubError::Unexpected {
            reason: format!("bad base64: {e}"),
        })
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after 1970")
        .as_secs()
}

/// The error of a web-flow code exchange that GitHub answered 200 with its `error` code and no token.
fn web_flow_error(code: Option<String>) -> GitHubError {
    match code.as_deref() {
        Some("incorrect_client_credentials") => GitHubError::ClientSecretRefused,
        Some("bad_verification_code") => GitHubError::CodeRejected,
        _ => GitHubError::Unexpected {
            reason: code.unwrap_or_else(|| "no access token".into()),
        },
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::http_error::tests::{refused_request, undecodable_answer};
    use privatecrates_testkit::FakeGitHub;

    pub(crate) fn client(fake: &FakeGitHub) -> GitHub {
        let mut config = crate::config::tests::config("privatecrates.dev");
        config.github_api = fake.url.parse().unwrap();
        config.github_web = fake.url.parse().unwrap();
        let key = privatecrates_testkit::app_private_key().as_bytes().to_vec();
        config.reader_app.key = SigningKey::Pem(key.clone());
        config.storage_app.key = SigningKey::Pem(key);
        GitHub::new(&config).unwrap()
    }

    /// A response served over a loopback connection in chunked encoding, one HTTP chunk per item: it declares no
    /// length, so only the bytes counted as they arrive can refuse it.
    async fn undeclared(chunks: &[&[u8]]) -> Response {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut answer =
            b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n".to_vec();
        for chunk in chunks {
            answer.extend(format!("{:x}\r\n", chunk.len()).as_bytes());
            answer.extend(*chunk);
            answer.extend(b"\r\n");
        }
        answer.extend(b"0\r\n\r\n");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await.unwrap());
            }
            socket.write_all(&answer).await.unwrap();
        });
        let response = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(url)
            .send()
            .await
            .unwrap();
        assert_eq!(response.content_length(), None, "no declared length");
        response
    }

    #[tokio::test]
    async fn capped_body_refuses_past_its_cap() {
        const CAP: u64 = 10;
        // A whole body declares its length.
        let declared = |body: &'static [u8]| {
            Response::from(axum::http::Response::new(Bytes::from_static(body)))
        };
        // A declared length that differs from the bytes sent is not among them: the HTTP client frames a body by its
        // declared length, so the bytes past it never arrive.
        let cases = [
            ("declared, empty", declared(b""), &b""[..], true),
            (
                "declared at the cap",
                declared(b"0123456789"),
                b"0123456789",
                true,
            ),
            (
                "declared past the cap",
                declared(b"0123456789x"),
                b"",
                false,
            ),
            (
                "undeclared at the cap",
                undeclared(&[b"01234", b"56789"]).await,
                b"0123456789",
                true,
            ),
            (
                "undeclared past the cap",
                undeclared(&[b"01234", b"56789", b"x"]).await,
                b"",
                false,
            ),
        ];
        for (case, response, body, accepted) in cases {
            match capped_body(response, CAP).await {
                Ok(read) => {
                    assert!(accepted, "{case}: accepted");
                    assert_eq!(read, body, "{case}");
                }
                Err(e) => {
                    assert!(!accepted, "{case}: refused: {e:?}");
                    assert!(
                        matches!(e, GitHubError::TooLarge { max_bytes: CAP }),
                        "{case}: {e:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_commit_is_the_storage_apps_only_when_its_bot_authored_it_and_github_verified_it() {
        let app = "privatecrates-storage[bot]";
        let commit = |login: Option<&str>, verified: bool| Commit {
            sha: "c1".into(),
            commit: CommitDetail {
                message: "Publish a 1.0.0".into(),
                author: None,
                committer: None,
                verification: Some(Verification { verified }),
            },
            author: login.map(|login| CommitAccount {
                login: login.into(),
            }),
        };
        for (login, verified, by_app) in [
            (Some(app), true, true),
            (Some(app), false, false),
            (Some("mallory"), true, false),
            (None, true, false),
        ] {
            assert_eq!(
                commit(login, verified).by_storage_app(app),
                by_app,
                "{login:?} {verified}"
            );
        }
    }

    #[test]
    fn jwt_reusable_until_a_minute_before_expiry() {
        let now = 1_800_000_000;
        for (exp, reusable) in [
            (now + 9 * 60, true),
            (now + 61, true),
            (now + 60, false),
            (now, false),
            (now - 10, false),
        ] {
            assert_eq!(
                jwt_reusable(exp, now),
                reusable,
                "{}",
                exp as i64 - now as i64
            );
        }
    }

    #[tokio::test]
    async fn collaborators_are_read_page_by_page_up_to_a_thousand() {
        let fake = FakeGitHub::start().await;
        let gh = client(&fake);
        // (readers, of them admins, accounts read, non-admins, truncated)
        let cases = [
            (0, 0, 0, 0, false),
            (150, 2, 150, 148, false),
            (1000, 1, 1000, 999, false),
            (1001, 1, 1000, 999, true),
        ];
        for (case, (readers, admins, read, non_admins, truncated)) in cases.into_iter().enumerate()
        {
            let org = fake.add_org(&format!("org{case}"), &format!("org{case}"));
            for n in 0..readers {
                let token =
                    fake.add_user(&format!("user{n}"), "gho_", &[(org.storage_repo, false)]);
                if n < admins {
                    fake.set_repo_role(&token, org.storage_repo, "admin");
                }
            }
            let token = gh
                .installation_token(AppKind::Storage, org.storage_installation)
                .await
                .unwrap();
            let found = gh
                .repository_collaborators(&token, &format!("org{case}/crates-store"))
                .await
                .unwrap();
            let want = (read, non_admins, truncated);
            assert_eq!(
                (found.accounts.len(), found.non_admins(), found.truncated),
                want,
                "{readers} readers"
            );
            if readers > 0 {
                assert_eq!(found.accounts[0].login, "user0");
            }
        }
    }

    #[tokio::test]
    async fn the_web_flow_exchange_tells_a_refused_secret_from_a_rejected_code() {
        use privatecrates_testkit::{READER_CLIENT_ID, READER_CLIENT_SECRET};
        let fake = FakeGitHub::start().await;
        let gh = client(&fake);
        let token = fake.add_user("alice", "ghu_", &[]);
        let code = fake.web_flow_code(&token);
        let callback = "https://privatecrates.dev/auth/github/callback";

        let accepted = gh
            .exchange_code(READER_CLIENT_ID, READER_CLIENT_SECRET, &code, callback)
            .await;
        assert_eq!(accepted.unwrap().access_token, token);
        let (secret_refused, code_rejected) =
            (GitHubError::ClientSecretRefused, GitHubError::CodeRejected);
        for (id, secret, code, refused) in [
            (READER_CLIENT_ID, "wrong", "made-up", &secret_refused),
            (
                "Iv1.wrong",
                READER_CLIENT_SECRET,
                "made-up",
                &secret_refused,
            ),
            (
                READER_CLIENT_ID,
                READER_CLIENT_SECRET,
                "made-up",
                &code_rejected,
            ),
            // A code is used once.
            (
                READER_CLIENT_ID,
                READER_CLIENT_SECRET,
                &code,
                &code_rejected,
            ),
        ] {
            let Err(e) = gh.exchange_code(id, secret, code, callback).await else {
                panic!("{id} {secret} {code}: GitHub accepted the exchange");
            };
            assert_eq!(
                std::mem::discriminant(&e),
                std::mem::discriminant(refused),
                "{id} {secret} {code}: {e:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_token_is_for_the_app_only_when_github_says_it_issued_it() {
        use privatecrates_testkit::{READER_CLIENT_ID, READER_CLIENT_SECRET};
        let fake = FakeGitHub::start().await;
        let gh = client(&fake);
        let reader = fake.add_user("alice", "ghu_", &[]);
        let other = fake.add_user_for_client("bob", "Iv1.other", &[]);
        for (token, is_for_app) in [
            (reader.as_str(), true),
            (other.as_str(), false),
            ("ghu_unknown", false),
        ] {
            let answer = gh
                .token_is_for_app(READER_CLIENT_ID, READER_CLIENT_SECRET, token)
                .await;
            assert_eq!(answer.unwrap(), is_for_app, "{token}");
        }
        let refused = gh
            .token_is_for_app(READER_CLIENT_ID, "wrong", &reader)
            .await;
        assert!(
            matches!(refused, Err(GitHubError::ClientSecretRefused)),
            "{refused:?}"
        );
    }

    #[test]
    fn web_flow_error_codes_are_typed() {
        let error = |code: Option<&str>| web_flow_error(code.map(str::to_owned));
        assert!(matches!(
            error(Some("incorrect_client_credentials")),
            GitHubError::ClientSecretRefused
        ));
        assert!(matches!(
            error(Some("bad_verification_code")),
            GitHubError::CodeRejected
        ));
        assert!(matches!(
            error(Some("unverified_user_email")),
            GitHubError::Unexpected { reason } if reason == "unverified_user_email"
        ));
        assert!(matches!(
            error(None),
            GitHubError::Unexpected { reason } if reason == "no access token"
        ));
    }

    #[tokio::test]
    async fn http_errors_hold_no_url_or_body() {
        for e in [refused_request().await, undecodable_answer().await] {
            let e = GitHubError::from(e);
            assert!(!e.to_string().contains("sentinel"), "{e}");
            assert!(!format!("{e:?}").contains("sentinel"), "{e:?}");
        }
    }

    #[tokio::test]
    async fn status_errors_show_the_request_id() {
        for (id, shown) in [
            (
                Some("ABC"),
                "GitHub answered 500 Internal Server Error (request ABC)",
            ),
            (
                None,
                "GitHub answered 500 Internal Server Error (no request id)",
            ),
        ] {
            let mut response = axum::http::Response::builder().status(500);
            if let Some(id) = id {
                response = response.header("x-github-request-id", id);
            }
            let response = Response::from(
                response
                    .body(r#"{"message": "sentinel-org/sentinel-repo is broken"}"#)
                    .unwrap(),
            );
            let e = check(response).await.unwrap_err();
            assert_eq!(e.to_string(), shown);
            assert!(!format!("{e:?}").contains("sentinel"), "{e:?}");
        }
    }

    #[test]
    fn a_401_to_an_apps_jwt_is_that_app_refused() {
        for app in [AppKind::Reader, AppKind::Storage] {
            assert!(matches!(
                app_error(app, GitHubError::Unauthorized),
                GitHubError::AppRefused { app: refused } if refused == app
            ));
            assert!(matches!(
                app_error(app, GitHubError::NotFound),
                GitHubError::NotFound
            ));
        }
        assert_eq!(
            GitHubError::AppRefused {
                app: AppKind::Storage
            }
            .to_string(),
            "GitHub refused the Storage App's credentials"
        );
    }

    #[tokio::test]
    async fn github_unavailable_is_a_5xx_or_an_unreachable_host() {
        let status = |code: u16| GitHubError::Status {
            status: StatusCode::from_u16(code).unwrap(),
            request_id: RequestId(None),
        };
        for (e, unavailable) in [
            (status(500), true),
            (status(502), true),
            (status(503), true),
            (status(504), true),
            (status(403), false),
            (status(404), false),
            (status(409), false),
            (GitHubError::from(refused_request().await), true),
            (GitHubError::from(undecodable_answer().await), false),
            (GitHubError::NotFound, false),
            (GitHubError::RateLimited { retry_after: 60 }, false),
            (GitHubError::Unauthorized, false),
        ] {
            assert_eq!(e.is_unavailable(), unavailable, "{e}");
        }
    }

    #[tokio::test]
    async fn a_write_is_known_refused_unless_github_failed_or_its_answer_was_lost() {
        let status = |code: u16| GitHubError::Status {
            status: StatusCode::from_u16(code).unwrap(),
            request_id: RequestId(None),
        };
        for (e, refused) in [
            (GitHubError::Conflict, true),
            (status(403), true),
            (status(422), true),
            (GitHubError::RateLimited { retry_after: 60 }, true),
            (status(500), false),
            (status(502), false),
            (GitHubError::from(refused_request().await), false),
            (GitHubError::from(undecodable_answer().await), false),
        ] {
            assert_eq!(e.write_refused(), refused, "{e}");
        }
    }

    #[test]
    fn base64_with_line_breaks() {
        assert_eq!(decode_base64("aGVs\nbG8=\n").unwrap(), b"hello");
    }

    #[test]
    fn write_maintain_and_admin_can_release() {
        // GitHub's `permission` for each role; `role_name` is ignored.
        for (role, permission, can) in [
            ("admin", "admin", true),
            ("maintain", "write", true),
            ("write", "write", true),
            ("triage", "read", false),
            ("read", "read", false),
            ("none", "none", false),
        ] {
            let response: CollaboratorPermission = serde_json::from_value(serde_json::json!({
                "permission": permission,
                "role_name": role,
                "user": { "login": "alice", "id": 7 },
            }))
            .unwrap();
            assert_eq!(response.can_release(), can, "{role}");
        }
    }
}
