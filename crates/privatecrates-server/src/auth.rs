//! Who is calling, and what GitHub lets them read or push (SPEC §6).

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use axum::http::{HeaderMap, HeaderValue, header};
use privatecrates_common::settings::CiRead;
use sha2::{Digest, Sha256};

use crate::{
    config::Config,
    error::ApiError,
    github::{AppKind, CollaboratorPermission, GitHub, GitHubError, RepoRef},
    registry_token::{REGISTRY_TOKEN_PREFIX, RegistryTokens},
    tenant::Tenant,
};
use privatecrates_rate::{
    new_tokens::{Answer, NewTokens},
    token_bucket::TokenBucketConfig,
};

/// A credential from the `Authorization` header, classified by its form (SPEC §6.6).
pub enum Credential {
    /// A reader App user token (`ghu_…`), from the device flow.
    AppUser(String),
    /// A read-only registry token (`pcr_…`), from the OIDC exchange.
    Registry(String),
    /// A GitHub Actions OIDC token (a JWT), accepted only for publishing.
    Oidc(String),
    /// Any other GitHub token: `gho_`, `ghp_`, `github_pat_`, `ghs_`.
    GitHub(String),
}

impl Credential {
    pub fn from_headers(headers: &HeaderMap) -> Option<Self> {
        let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
        // Cargo sends the token verbatim; tolerate the usual schemes.
        let is_scheme =
            |s: &str| s.eq_ignore_ascii_case("bearer") || s.eq_ignore_ascii_case("token");
        let token = match raw.split_once(' ') {
            Some((scheme, rest)) if is_scheme(scheme) => rest.trim(),
            _ if is_scheme(raw) => "",
            _ => raw,
        };
        if token.is_empty() {
            return None;
        }
        let token = token.to_owned();
        if token.starts_with(REGISTRY_TOKEN_PREFIX) {
            return Some(Self::Registry(token));
        }
        if token.starts_with("eyJ") && token.matches('.').count() == 2 {
            return Some(Self::Oidc(token));
        }
        // Checking a GitHub token costs a call to GitHub, so only what can be one is: its prefixes, and letters,
        // digits and underscores (GitHub's token formats). Anything else is no credential at all.
        let github_shaped = token.len() <= 255
            && token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_');
        if !github_shaped {
            return None;
        }
        if token.starts_with("ghu_") {
            Some(Self::AppUser(token))
        } else if ["gho_", "ghp_", "github_pat_"]
            .iter()
            .any(|prefix| token.starts_with(prefix))
        {
            Some(Self::GitHub(token))
        } else {
            None
        }
    }
}

/// A hash of a token, the only form in which tokens are kept, as cache keys (SPEC §10.2).
fn token_hash(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

/// What a user may access in one installation, from one lookup.
#[derive(Debug)]
pub struct UserAccess {
    pub user_id: u64,
    pub login: String,
    /// Repository ID → can push.
    repos: HashMap<u64, bool>,
}

type Cached<T> = Result<T, CachedDenial>;

/// A failed lookup, cached briefly so a bad token cannot make us call GitHub on every request.
#[derive(Debug, Clone)]
enum CachedDenial {
    Unauthorized,
    Sso(String),
}

impl From<CachedDenial> for ApiError {
    fn from(d: CachedDenial) -> Self {
        match d {
            CachedDenial::Unauthorized => GitHubError::Unauthorized.into(),
            CachedDenial::Sso(url) => GitHubError::Sso { url }.into(),
        }
    }
}

/// (token hash, reader installation): the key of one token's repository set in one tenant.
type UserKey = ([u8; 32], u64);

/// (reader installation, repository ID, actor ID): the key of a workflow actor's permission on one repository.
type ActorKey = (u64, u64, u64);

pub struct PermissionCache {
    /// (token hash, reader installation) → repository set, for App user tokens.
    users: moka::future::Cache<UserKey, Cached<Arc<UserAccess>>>,
    /// GitHub user ID → the keys of their repository sets, so that a webhook can drop them (SPEC §7). An entry is
    /// refreshed whenever a key is added, so it outlives the sets it lists; keys of expired sets are pruned then.
    by_user: moka::future::Cache<u64, Arc<HashSet<UserKey>>>,
    /// (token hash, reader installation, repository) → push permission if readable, for other GitHub tokens.
    repos: moka::future::Cache<([u8; 32], u64, u64), Cached<Option<bool>>>,
    /// token hash → the user's ID and login, for other GitHub tokens.
    logins: moka::future::Cache<[u8; 32], Cached<(u64, String)>>,
    /// token hash → whether GitHub issued the token to the reader App, for the account API's bearer tokens.
    app_tokens: moka::future::Cache<[u8; 32], bool>,
    /// (token hash, reader installation) → whether the user is an owner of the organisation (SPEC §6.2).
    org_admins: moka::future::Cache<UserKey, Cached<bool>>,
    /// Reader installation → the repositories in it: an owning repository counts only while it is among them, so
    /// not deleted, moved to another account or left out of the installation (SPEC §6.2).
    live_repos: moka::future::Cache<u64, Arc<HashSet<u64>>>,
    /// Whether the actor of a workflow run can create releases in a repository (SPEC §6.4).
    actors: moka::future::Cache<ActorKey, bool>,
    /// Whether the actor of a workflow run can read a repository, for `ci_read = "same-access"` (SPEC §6.4).
    actor_reads: moka::future::Cache<ActorKey, bool>,
    /// Which tokens not seen before are checked with GitHub now. Not by client address: the server has no client
    /// address it can trust yet.
    new_tokens: NewTokens,
}

const DENIAL_TTL: Duration = Duration::from_secs(30);
/// How long a workflow actor's permission is trusted: at most a minute, so that revoking someone's Write access
/// stops their publishes almost at once.
const ACTOR_TTL: Duration = Duration::from_secs(60);

struct Expiry;

impl<K, T> moka::Expiry<K, Cached<T>> for Expiry {
    fn expire_after_create(
        &self,
        _key: &K,
        value: &Cached<T>,
        _created_at: std::time::Instant,
    ) -> Option<Duration> {
        value.is_err().then_some(DENIAL_TTL)
    }
}

impl PermissionCache {
    pub fn new(
        ttl: Duration,
        new_tokens: TokenBucketConfig,
        new_tokens_per_organisation: TokenBucketConfig,
    ) -> Self {
        Self {
            users: moka::future::Cache::builder()
                .max_capacity(100_000)
                .time_to_live(ttl)
                .expire_after(Expiry)
                .build(),
            by_user: moka::future::Cache::builder()
                .max_capacity(100_000)
                .time_to_live(ttl)
                .build(),
            repos: moka::future::Cache::builder()
                .max_capacity(1_000_000)
                .time_to_live(ttl)
                .expire_after(Expiry)
                .build(),
            logins: moka::future::Cache::builder()
                .max_capacity(100_000)
                .time_to_live(ttl)
                .expire_after(Expiry)
                .build(),
            app_tokens: moka::future::Cache::builder()
                .max_capacity(100_000)
                .time_to_live(ttl)
                .build(),
            org_admins: moka::future::Cache::builder()
                .max_capacity(100_000)
                .time_to_live(ttl)
                .expire_after(Expiry)
                .build(),
            live_repos: moka::future::Cache::builder()
                .max_capacity(10_000)
                .time_to_live(ttl)
                .build(),
            new_tokens: NewTokens::new(new_tokens, new_tokens_per_organisation),
            actors: moka::future::Cache::builder()
                .max_capacity(100_000)
                .time_to_live(ttl.min(ACTOR_TTL))
                .build(),
            actor_reads: moka::future::Cache::builder()
                .max_capacity(100_000)
                .time_to_live(ttl.min(ACTOR_TTL))
                .build(),
        }
    }

    /// Whether GitHub issued `token` to the reader App ([`GitHub::token_is_for_app`]), asked once per token for the
    /// cache's lifetime; requests waiting on the same token share one call. Both answers are kept; a failure is not.
    ///
    /// The check spends the reader App's client credentials, so GitHub first has to accept the token on its own
    /// credentials: a made-up or expired token is `false` without the check, and is not kept, so that such tokens
    /// cannot crowd real answers out of the cache.
    pub async fn reader_app_token(
        &self,
        gh: &GitHub,
        config: &Config,
        token: &str,
    ) -> Result<bool, GitHubError> {
        let hash = token_hash(token);
        if let Some(known) = self.app_tokens.get(&hash).await {
            return Ok(known);
        }
        match gh.user(token).await {
            Ok(_) => {}
            Err(GitHubError::Unauthorized) => return Ok(false),
            Err(e) => return Err(e),
        }
        self.app_tokens
            .try_get_with(
                hash,
                gh.token_is_for_app(
                    &config.reader_client_id,
                    &config.reader_client_secret,
                    token,
                ),
            )
            .await
            .map_err(Arc::unwrap_or_clone)
    }

    /// Lists a repository set just cached under its user, so that a webhook about them can drop it.
    async fn index_user(&self, key: UserKey, value: &Cached<Arc<UserAccess>>) {
        let Ok(access) = value else {
            return;
        };
        let user_id = access.user_id;
        self.by_user
            .entry(user_id)
            .and_upsert_with(|existing| async move {
                let mut keys: HashSet<UserKey> = existing
                    .map(|e| {
                        e.into_value()
                            .iter()
                            .filter(|k| self.users.contains_key(*k))
                            .copied()
                            .collect()
                    })
                    .unwrap_or_default();
                keys.insert(key);
                Arc::new(keys)
            })
            .await;
    }

    /// Whether the token with this hash, not cached, sent to the organisation `org_id`'s registry, may be checked
    /// with GitHub now ([`Config::new_tokens`](crate::config::Config::new_tokens),
    /// [`Config::new_tokens_per_organisation`](crate::config::Config::new_tokens_per_organisation)).
    async fn admit_new_token(&self, hash: &[u8; 32], org_id: u64) -> Result<(), ApiError> {
        self.new_tokens
            .admit(hash, org_id)
            .await
            .map_err(|seconds| ApiError::TooManyNewTokens {
                seconds,
                retry_after: HeaderValue::from(seconds),
            })
    }

    /// Drops what is cached about one user's access, for a webhook saying it changed (SPEC §7): their repository
    /// sets in every tenant and, in the tenant with this reader installation, the entries of other token types,
    /// whose users are not known.
    pub async fn forget_user(&self, user_id: u64, reader_installation: Option<u64>) {
        if let Some(keys) = self.by_user.remove(&user_id).await {
            for key in keys.iter() {
                self.users.invalidate(key).await;
            }
        }
        invalidate_where(&self.actors, |k| k.2 == user_id).await;
        invalidate_where(&self.actor_reads, |k| k.2 == user_id).await;
        if let Some(installation) = reader_installation {
            invalidate_where(&self.repos, |k| k.1 == installation).await;
            invalidate_where(&self.org_admins, |k| k.1 == installation).await;
        }
    }

    /// Drops everything cached about permissions in the tenant with this reader installation (SPEC §7).
    pub async fn forget_installation(&self, reader_installation: u64) {
        invalidate_where(&self.users, |k| k.1 == reader_installation).await;
        invalidate_where(&self.repos, |k| k.1 == reader_installation).await;
        invalidate_where(&self.org_admins, |k| k.1 == reader_installation).await;
        invalidate_where(&self.actors, |k| k.0 == reader_installation).await;
        invalidate_where(&self.actor_reads, |k| k.0 == reader_installation).await;
        self.live_repos.invalidate(&reader_installation).await;
    }
}

/// Invalidates the entries whose keys match: a scan, but the webhooks that need one are rare.
async fn invalidate_where<K, V>(cache: &moka::future::Cache<K, V>, matches: impl Fn(&K) -> bool)
where
    K: std::hash::Hash + Eq + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    let keys: Vec<Arc<K>> = cache
        .iter()
        .filter(|(k, _)| matches(k))
        .map(|(k, _)| k)
        .collect();
    for key in keys {
        cache.invalidate(key.as_ref()).await;
    }
}

/// What a lookup's cached outcome says of the token itself, for the known-token set.
fn answer<T>(cached: &Result<T, CachedDenial>) -> Answer {
    match cached {
        Ok(_) => Answer::Accepted,
        Err(CachedDenial::Unauthorized) => Answer::BadCredentials,
        Err(CachedDenial::Sso(_)) => Answer::SsoRequired,
    }
}

/// Converts a lookup error into either a cacheable denial or a transient error that must not be cached.
fn denial(e: GitHubError) -> Result<CachedDenial, ApiError> {
    match e {
        GitHubError::Unauthorized => Ok(CachedDenial::Unauthorized),
        GitHubError::Sso { url } => Ok(CachedDenial::Sso(url)),
        other => Err(other.into()),
    }
}

/// A credential that stands for a person: an App user token, or another GitHub token.
pub enum PersonCredential {
    AppUser(String),
    GitHub(String),
}

/// A person's resolved credential, from [`Resolver::person`]; their user ID from [`Resolver::person_id`].
pub struct Person {
    pub caller: Caller,
    id: PersonId,
}

enum PersonId {
    Known(u64),
    OfToken { token: String, hash: [u8; 32] },
}

/// An authenticated caller of one tenant.
pub enum Caller {
    User {
        access: Arc<UserAccess>,
        token: String,
    },
    GitHubToken {
        token: String,
        hash: [u8; 32],
    },
    /// A CI job, by repository ID, holding a read-only registry token.
    Ci {
        repository_id: u64,
        /// The run's actor, login and user ID: `None` for a token issued before tokens carried it.
        actor: Option<(String, u64)>,
    },
}

pub struct Resolver<'a> {
    pub gh: &'a GitHub,
    pub cache: &'a PermissionCache,
    pub registry_tokens: &'a RegistryTokens,
    pub tenant: &'a Tenant,
}

impl Resolver<'_> {
    /// Resolves a credential for reading, yanking and manual publishing. OIDC tokens are not accepted here: they
    /// are only for publishing, where the audience binds them to the bytes (see `publish`).
    pub async fn caller(&self, credential: Credential) -> Result<Caller, ApiError> {
        match credential {
            Credential::AppUser(token) => {
                Ok(self.person(PersonCredential::AppUser(token)).await?.caller)
            }
            Credential::Registry(token) => {
                let claims = self
                    .registry_tokens
                    .verify(&token, &self.tenant.slug)
                    .filter(|c| c.org_id == self.tenant.org_id)
                    .ok_or(ApiError::RegistryTokenInvalid)?;
                let repository_id = claims
                    .repository_id()
                    .ok_or(ApiError::RegistryTokenInvalid)?;
                Ok(Caller::Ci {
                    repository_id,
                    actor: claims.actor().map(|(login, id)| (login.to_owned(), id)),
                })
            }
            Credential::Oidc(_) => Err(ApiError::OidcTokenForPublishing),
            Credential::GitHub(token) => {
                Ok(self.person(PersonCredential::GitHub(token)).await?.caller)
            }
        }
    }

    /// Resolves a person's credential: the one way a person's caller is built, for reading and publishing alike.
    pub async fn person(&self, credential: PersonCredential) -> Result<Person, ApiError> {
        match credential {
            PersonCredential::AppUser(token) => {
                let access = self.user(&token).await?;
                Ok(Person {
                    id: PersonId::Known(access.user_id),
                    caller: Caller::User { access, token },
                })
            }
            PersonCredential::GitHub(token) => {
                let hash = token_hash(&token);
                Ok(Person {
                    id: PersonId::OfToken {
                        token: token.clone(),
                        hash,
                    },
                    caller: Caller::GitHubToken { token, hash },
                })
            }
        }
    }

    /// The person's GitHub user ID: known already for an App user, looked up once per token otherwise.
    pub async fn person_id(&self, person: &Person) -> Result<u64, ApiError> {
        match &person.id {
            PersonId::Known(id) => Ok(*id),
            PersonId::OfToken { token, hash } => Ok(self.token_user(token, *hash).await?.0),
        }
    }

    async fn user(&self, token: &str) -> Result<Arc<UserAccess>, ApiError> {
        let key = (token_hash(token), self.tenant.reader_installation);
        let entry = self
            .cache
            .users
            .entry(key)
            .or_try_insert_with(async {
                let lookup = async {
                    let user = self.gh.user(token).await?;
                    let repos = self
                        .gh
                        .user_installation_repositories(token, self.tenant.reader_installation)
                        .await?;
                    Ok::<_, GitHubError>(Arc::new(UserAccess {
                        user_id: user.id,
                        login: user.login,
                        repos: repos
                            .into_iter()
                            .map(|r| match r.permissions {
                                Some(p) => Ok((r.id, p.push || p.admin)),
                                None => Err(GitHubError::PermissionsMissing),
                            })
                            .collect::<Result<_, _>>()?,
                    }))
                };
                self.check_new_token(key.0, lookup).await
            })
            .await
            .map_err(Arc::unwrap_or_clone)?;
        if entry.is_fresh() {
            self.cache.index_user(key, entry.value()).await;
        }
        entry.into_value().map_err(Into::into)
    }

    /// Asks GitHub about a token not cached, through `lookup`, once the new-token limits admit it
    /// ([`PermissionCache::admit_new_token`]), and records GitHub's answer so that a token it accepted is known
    /// next time. Every lookup of a token not cached goes through here, so none reaches GitHub past the limits.
    async fn check_new_token<T>(
        &self,
        hash: [u8; 32],
        lookup: impl Future<Output = Result<T, GitHubError>>,
    ) -> Result<Cached<T>, ApiError> {
        self.cache
            .admit_new_token(&hash, self.tenant.org_id)
            .await?;
        let cached = match lookup.await {
            Ok(value) => Ok(value),
            Err(e) => Err(denial(e)?),
        };
        self.cache.new_tokens.checked(hash, answer(&cached)).await;
        Ok(cached)
    }

    /// For a non-App GitHub token: whether it can read a repository, and if so whether it can push.
    async fn repo_access(
        &self,
        token: &str,
        hash: [u8; 32],
        repository_id: u64,
    ) -> Result<Option<bool>, ApiError> {
        let key = (hash, self.tenant.reader_installation, repository_id);
        self.cache
            .repos
            .try_get_with(key, async {
                let lookup = async {
                    let repo = self.gh.repository_by_id(token, repository_id).await?;
                    Ok::<_, GitHubError>(
                        repo.map(|r| r.permissions.is_some_and(|p| p.push || p.admin)),
                    )
                };
                self.check_new_token(hash, lookup).await
            })
            .await
            .map_err(Arc::unwrap_or_clone)?
            .map_err(Into::into)
    }

    /// Whether `caller`'s reads are limited by the run's actor: a workflow under `ci_read = "same-access"`. A
    /// refusal to such a caller names that rule and its remedy.
    pub fn reads_by_actor(&self, caller: &Caller) -> bool {
        matches!(caller, Caller::Ci { .. }) && self.tenant.settings.ci_read == CiRead::SameAccess
    }

    pub async fn can_read(&self, caller: &Caller, repository_id: u64) -> Result<bool, ApiError> {
        if let Caller::Ci {
            repository_id: calling,
            actor,
        } = caller
        {
            let policy = self.tenant.settings.ci_read;
            let actor_reads = match actor {
                Some((login, actor_id))
                    if self.reads_by_actor(caller) && *calling != repository_id =>
                {
                    Some(self.actor_can_read(repository_id, login, *actor_id).await?)
                }
                _ => None,
            };
            return Ok(ci_may_read(policy, *calling, repository_id, actor_reads));
        }
        // SPEC §6.2: while a crate's owning repository does not count, organisation owners alone can read the crate,
        // whatever access anyone has to the repository where it is now.
        if !self.repository_exists(repository_id).await? {
            return self.is_org_admin(caller).await;
        }
        Ok(self.own_access(caller, repository_id).await?.is_some())
    }

    /// A person's own access to a repository: `None` if they cannot read it, otherwise whether they can push. A CI
    /// caller has none. Callers ask [`Self::repository_exists`] first.
    async fn own_access(
        &self,
        caller: &Caller,
        repository_id: u64,
    ) -> Result<Option<bool>, ApiError> {
        match caller {
            Caller::User { access, .. } => Ok(access.repos.get(&repository_id).copied()),
            Caller::GitHubToken { token, hash } => {
                self.repo_access(token, *hash, repository_id).await
            }
            Caller::Ci { .. } => Ok(None),
        }
    }

    /// Whether a repository counts as the tenant's: it is among those the reader App's installation sees, so not
    /// deleted, moved to another account or left out of the installation. One lookup per tenant per cache period,
    /// with our installation token.
    async fn repository_exists(&self, repository_id: u64) -> Result<bool, ApiError> {
        if self.tenant.is_phantom {
            return Ok(true);
        }
        let installation = self.tenant.reader_installation;
        let live = self
            .cache
            .live_repos
            .try_get_with(installation, async {
                let token = self
                    .gh
                    .installation_token(AppKind::Reader, installation)
                    .await?;
                // The reader App sees all of the account's repositories, so how they were chosen does not matter.
                let repos = self.gh.installation_repositories(&token).await?.repos;
                Ok::<_, GitHubError>(Arc::new(
                    repos.into_iter().map(|r| r.id).collect::<HashSet<u64>>(),
                ))
            })
            .await
            .map_err(|e| ApiError::from(Arc::unwrap_or_clone(e)))?;
        Ok(live.contains(&repository_id))
    }

    /// Whether the caller is an owner of the tenant's organisation: an active member with the `admin` role.
    async fn is_org_admin(&self, caller: &Caller) -> Result<bool, ApiError> {
        let (token, hash) = match caller {
            Caller::User { token, .. } => (token.as_str(), token_hash(token)),
            Caller::GitHubToken { token, hash } => (token.as_str(), *hash),
            Caller::Ci { .. } => return Ok(false),
        };
        let key = (hash, self.tenant.reader_installation);
        self.cache
            .org_admins
            .try_get_with(key, async {
                Ok::<_, ApiError>(if self.tenant.personal {
                    // A personal account's only owner is the person it belongs to.
                    match self.gh.user(token).await {
                        Ok(user) => Ok(user.id == self.tenant.org_id),
                        Err(e) => Err(denial(e)?),
                    }
                } else {
                    match self.gh.org_membership(token, &self.tenant.org_login).await {
                        Ok(membership) => Ok(membership.is_some_and(|m| m.is_admin())),
                        Err(e) => Err(denial(e)?),
                    }
                })
            })
            .await
            .map_err(Arc::unwrap_or_clone)?
            .map_err(Into::into)
    }

    /// Whether the caller can push to a repository. GitHub's `push` permission is Write, Maintain or Admin (a custom
    /// role, the role it is based on): the same people who can create releases, as publishing needs (SPEC §6.4).
    /// Nobody can push to a repository that does not count as the tenant's (SPEC §6.2).
    pub async fn can_push(&self, caller: &Caller, repository_id: u64) -> Result<bool, ApiError> {
        if !self.repository_exists(repository_id).await? {
            return Ok(false);
        }
        Ok(self.own_access(caller, repository_id).await? == Some(true))
    }

    /// Whether the actor of a workflow run can currently create releases in a repository (`owner/name`): Write,
    /// Maintain or Admin (SPEC §6.4). Asked with the reader App's installation token, which reads collaborators'
    /// permissions with metadata read alone. The answer must be about the account with `actor_id`: a login that
    /// now names another account is refused, and not cached, as it is not an answer about that actor.
    pub async fn actor_can_release(
        &self,
        repository: &str,
        repository_id: u64,
        actor: &str,
        actor_id: u64,
    ) -> Result<bool, ApiError> {
        self.actor_permission(
            &self.cache.actors,
            RepoRef::Name(repository),
            repository_id,
            (actor, actor_id),
            CollaboratorPermission::can_release,
        )
        .await
    }

    /// Whether the actor of a workflow run can currently read a repository: any role (SPEC §6.4). Asked by the
    /// repository's ID, as an owners file records it, so that it is about the owning repository whatever it is
    /// called now; otherwise as [`Self::actor_can_release`].
    pub(crate) async fn actor_can_read(
        &self,
        repository_id: u64,
        actor: &str,
        actor_id: u64,
    ) -> Result<bool, ApiError> {
        self.actor_permission(
            &self.cache.actor_reads,
            RepoRef::Id(repository_id),
            repository_id,
            (actor, actor_id),
            CollaboratorPermission::can_read,
        )
        .await
    }

    /// Whether an actor's permission on a repository `allows` it, cached in `cache`. An answer about another
    /// account than `actor_id` is refused and not cached; a failure from GitHub is returned and not cached.
    async fn actor_permission(
        &self,
        cache: &moka::future::Cache<ActorKey, bool>,
        repository: RepoRef<'_>,
        repository_id: u64,
        (actor, actor_id): (&str, u64),
        allows: fn(&CollaboratorPermission) -> bool,
    ) -> Result<bool, ApiError> {
        let key = (self.tenant.reader_installation, repository_id, actor_id);
        if let Some(cached) = cache.get(&key).await {
            return Ok(cached);
        }
        let token = self
            .gh
            .installation_token(AppKind::Reader, self.tenant.reader_installation)
            .await?;
        let can = match self
            .gh
            .collaborator_permission(&token, repository, actor)
            .await?
        {
            None => false,
            Some(permission) => {
                let user_id = permission.user.as_ref().map(|u| u.id);
                if user_id != Some(actor_id) {
                    log::warn!(repository_id = repository_id, actor_id = actor_id, user_id:? = user_id; "a workflow actor's login names another account");
                    return Ok(false);
                }
                allows(&permission)
            }
        };
        cache.insert(key, can).await;
        Ok(can)
    }

    /// Whether the caller may use this registry at all (SPEC §4.1). Reading the storage repository never counts: only
    /// its admins should be able to. An App user counts by any other repository the reader App sees; another GitHub
    /// token, which cannot list them, by a repository that owns a crate.
    pub async fn can_use_registry(&self, caller: &Caller) -> Result<bool, ApiError> {
        match caller {
            Caller::User { access, .. } => Ok(access
                .repos
                .keys()
                .any(|id| *id != self.tenant.storage_repo_id)),
            Caller::Ci { .. } => Ok(true),
            Caller::GitHubToken { .. } => {
                for (_, owner) in self.tenant.owners() {
                    if self.can_read(caller, owner.repository_id).await? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
        }
    }

    /// The caller's GitHub login, for the audit trail.
    pub async fn login(&self, caller: &Caller) -> Result<String, ApiError> {
        match caller {
            Caller::User { access, .. } => Ok(access.login.clone()),
            Caller::Ci { repository_id, .. } => Ok(format!("ci:repository:{repository_id}")),
            Caller::GitHubToken { token, hash } => Ok(self.token_user(token, *hash).await?.1),
        }
    }

    /// The ID and login of the user a non-App GitHub token belongs to.
    async fn token_user(&self, token: &str, hash: [u8; 32]) -> Result<(u64, String), ApiError> {
        self.cache
            .logins
            .try_get_with(hash, async {
                let lookup = async {
                    let user = self.gh.user(token).await?;
                    Ok::<_, GitHubError>((user.id, user.login))
                };
                self.check_new_token(hash, lookup).await
            })
            .await
            .map_err(Arc::unwrap_or_clone)?
            .map_err(Into::into)
    }
}

/// Whether a workflow in the repository `calling` reads a crate owned by `owning`, under `policy` (SPEC §6.4).
/// `actor_reads` is whether the run's actor can read `owning`: `None` when the token names no actor, or it was not
/// asked.
fn ci_may_read(policy: CiRead, calling: u64, owning: u64, actor_reads: Option<bool>) -> bool {
    match policy {
        CiRead::Organisation => true,
        CiRead::SameAccess => calling == owning || actor_reads == Some(true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_workflow_reads_by_ci_read() {
        for (policy, calling, owning, actor_reads, reads) in [
            (CiRead::Organisation, 1, 2, None, true),
            (CiRead::SameAccess, 2, 2, None, true),
            (CiRead::SameAccess, 1, 2, None, false),
            (CiRead::SameAccess, 1, 2, Some(true), true),
            (CiRead::SameAccess, 1, 2, Some(false), false),
        ] {
            assert_eq!(
                ci_may_read(policy, calling, owning, actor_reads),
                reads,
                "{policy:?} {calling} {owning} {actor_reads:?}"
            );
        }
    }

    fn classify(value: &str) -> Option<&'static str> {
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, HeaderValue::from_str(value).unwrap());
        Credential::from_headers(&headers).map(|c| match c {
            Credential::AppUser(_) => "app-user",
            Credential::Registry(_) => "registry",
            Credential::Oidc(_) => "oidc",
            Credential::GitHub(_) => "github",
        })
    }

    #[test]
    fn classifies_tokens() {
        assert_eq!(classify("ghu_abc"), Some("app-user"));
        assert_eq!(classify("Bearer ghu_abc"), Some("app-user"));
        assert_eq!(classify("token ghp_abc"), Some("github"));
        assert_eq!(classify("gho_abc"), Some("github"));
        assert_eq!(classify("github_pat_abc"), Some("github"));
        assert_eq!(classify("pcr_eyJ.a.b"), Some("registry"));
        assert_eq!(classify("eyJhbGc.eyJzdWI.sig"), Some("oidc"));
        assert_eq!(classify("Bearer "), None);
        // Nothing GitHub could have issued: refused without a call to GitHub.
        assert_eq!(classify("hunter2"), None);
        assert_eq!(classify("gho_abc-def"), None);
        assert_eq!(classify("ghp_<script>"), None);
        assert_eq!(classify(&format!("ghp_{}", "a".repeat(300))), None);
    }
}
