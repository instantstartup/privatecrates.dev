//! PrivateCrates: a hosted private Cargo registry that is a thin wrapper over GitHub. See SPEC.md.

pub mod account;
pub mod auth;
pub mod billing;
mod capped_download;
pub mod compliance;
pub mod config;
pub mod crate_file;
pub mod crates_io;
pub mod discovery;
pub mod error;
#[cfg(unix)]
pub mod file_limit;
mod git_blob;
pub mod github;
pub mod http_error;
mod index_trust;
pub mod kms;
mod log_chain;
pub mod members;
pub mod metrics;
mod new_tokens;
pub mod oidc;
pub mod pricing;
pub mod publish;
mod publish_gate;
pub mod records;
mod request_limits;
mod request_share;
pub mod routes;
pub mod search;
pub mod serve;
pub mod session;
pub mod sign_in_check;
pub mod status;
mod storage_archive;
pub mod telemetry;
pub mod tenant;
pub mod token_bucket;
pub mod webhooks;
pub mod website;

use std::{sync::Arc, time::Duration};

use apollo_errors::Error;
use apollo_opentelemetry::tower::ServiceBuilderExt;
use axum::{
    Router,
    extract::Request,
    http::{HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use miette::Diagnostic;
use opentelemetry::{
    KeyValue,
    trace::{SpanBuilder, SpanKind},
};
use tower::ServiceExt;

use crate::{
    auth::PermissionCache,
    billing::{Billing, BillingError, OrgPlan, Standing},
    config::{Config, HostKind, SessionKey},
    crates_io::CratesIo,
    discovery::{Demand, Waited},
    error::ApiError,
    github::{GitHub, GitHubError},
    kms::{Kms, KmsError},
    oidc::{Oidc, RegistryTokens},
    publish_gate::PublishLimiter,
    records::{Memory, Postgres, Records, RecordsError, Terms},
    session::Sealer,
    tenant::{BlobCache, DiscoveryError, Scope, Tenant, Tenants},
    website::Website,
};

#[derive(Debug, Error, Diagnostic)]
pub enum StartError {
    #[error("REGISTRY_TOKEN_SECRET was refused as a registry-token signing key")]
    #[diagnostic(code(start::registry_tokens))]
    RegistryTokens {
        #[from]
        source: jsonwebtoken::errors::Error,
    },
    #[error("setting up GitHub failed")]
    #[diagnostic(code(start::github))]
    GitHub {
        #[from]
        source: GitHubError,
    },
    #[error("setting up Stripe failed")]
    #[diagnostic(code(start::billing))]
    Billing {
        #[from]
        source: BillingError,
    },
    #[error("setting up the database failed")]
    #[diagnostic(code(start::records))]
    Records {
        #[from]
        source: RecordsError,
    },
    #[error("SESSION_KEY_WRAPPED could not be decrypted by SESSION_KEY_KMS")]
    #[diagnostic(code(start::session_key))]
    SessionKey {
        #[source]
        source: KmsError,
    },
    #[error("SESSION_KEY_WRAPPED decrypts to {len} bytes, not 32")]
    #[diagnostic(code(start::session_key_length))]
    SessionKeyLength { len: usize },
}

pub struct AppState {
    pub config: Config,
    pub gh: GitHub,
    pub tenants: Tenants,
    /// The discoveries requests ask for: see [`AppState::discover_for`].
    pub discovery: Demand,
    pub blobs: BlobCache,
    pub permissions: PermissionCache,
    pub oidc: Oidc,
    pub registry_tokens: RegistryTokens,
    pub crates_io: CratesIo,
    /// (storage repository ID, release tag) → `.crate` asset ID. Releases are immutable, so this never goes stale.
    pub asset_ids: moka::future::Cache<(u64, String), u64>,
    /// Signed download URLs, with when each stops working (Unix seconds), by storage repository and release tag.
    pub download_urls: moka::future::Cache<(u64, String), (String, u64)>,
    /// Which index blobs may be served (SPEC §10.3).
    pub(crate) index_trust: index_trust::IndexTrust,
    pub publish_limiter: PublishLimiter,
    /// One lock per crate, by storage repository and crate name as Cargo compares names: a crate's versions publish
    /// one at a time, while different crates publish in parallel.
    pub crate_locks: moka::future::Cache<(u64, String), Arc<tokio::sync::Mutex<()>>>,
    pub search: search::Search,
    /// What the set-up checklist read from GitHub, by organisation and whether it has a registry: it bounds the
    /// checklist's GitHub reads per organisation, however many members view it. See [`AppState::forget_setup_views`].
    pub(crate) setup_views: moka::future::Cache<(u64, bool), Arc<account::SetupView>>,
    /// GitHub webhook deliveries already handled (SPEC §7).
    pub webhook_deliveries: moka::future::Cache<String, ()>,
    /// GitHub webhook deliveries refused since the server started, for `/api/status`.
    pub webhook_refusals: webhooks::Refusals,
    pub sealer: Sealer,
    pub billing: Billing,
    pub members: members::Members,
    pub website: Website,
    pub compliance: compliance::Compliance,
    /// Who accepted the terms for each organisation.
    pub terms: Terms,
    /// When the server started, in Unix seconds.
    pub started_at: u64,
    /// Whether GitHub accepts the Reader App's client secret.
    pub sign_in: sign_in_check::SignInCheck,
}

impl AppState {
    /// Decrypts the session key first, when it is wrapped: a call to KMS failing stops the start.
    pub async fn new(config: Config) -> Result<Self, StartError> {
        let records: Box<dyn Records> = match &config.database_url {
            Some(url) => Box::new(Postgres::connect_lazy(url)?),
            None => {
                log::warn!(
                    "DATABASE_URL is not set, so the durable records (terms acceptances, provenance verdicts) are kept in memory and lost at every restart"
                );
                Box::new(Memory::default())
            }
        };
        let gh = GitHub::new(&config)?;
        let sealer = session_sealer(&config.session_key, gh.http()).await?;
        Ok(Self {
            gh,
            tenants: Tenants::default(),
            discovery: Demand::default(),
            blobs: tenant::blob_cache(),
            permissions: PermissionCache::new(
                config.permission_ttl,
                config.new_tokens,
                config.new_tokens_per_organisation,
            ),
            oidc: Oidc::new(config.oidc_issuer.clone(), config.oidc_jwks_url.clone()),
            registry_tokens: RegistryTokens::new(&config.registry_token_secret, config.apex_url())?,
            crates_io: CratesIo::new(config.crates_io_api.clone()),
            asset_ids: moka::future::Cache::builder()
                .max_capacity(1_000_000)
                .build(),
            download_urls: moka::future::Cache::builder()
                .max_capacity(100_000)
                .time_to_live(routes::DOWNLOAD_URL_TTL)
                .expire_after(routes::DownloadUrlExpiry)
                .build(),
            index_trust: index_trust::IndexTrust::default(),
            publish_limiter: PublishLimiter::new(config.publish_rate_per_minute),
            crate_locks: moka::future::Cache::builder()
                .max_capacity(100_000)
                // Long enough for any publish: an entry is only dropped once nobody has used it for this long.
                .time_to_idle(Duration::from_secs(30 * 60))
                .build(),
            search: search::Search::default(),
            setup_views: moka::future::Cache::builder()
                .max_capacity(10_000)
                .time_to_live(Duration::from_secs(30))
                .build(),
            webhook_deliveries: webhooks::deliveries(),
            webhook_refusals: webhooks::Refusals::default(),
            sealer,
            billing: Billing::new(&config)?,
            members: members::Members::default(),
            website: Website::new(config.website_dir.as_deref()),
            compliance: compliance::Compliance::default(),
            terms: Terms::new(records),
            started_at: github::now_secs(),
            sign_in: sign_in_check::SignInCheck::default(),
            config,
        })
    }

    /// Forgets what the set-up checklist read from GitHub about `account`, with a registry or without, so that its
    /// next view reads GitHub again.
    pub(crate) async fn forget_setup_views(&self, account: u64) {
        self.setup_views.invalidate(&(account, false)).await;
        self.setup_views.invalidate(&(account, true)).await;
    }

    /// Asks for a discovery that loads `scope`'s organisations, and waits for it at most `Config::demand_wait`: a run
    /// starts at most once per `Config::discovery_interval`, whoever asks. [`Waited::Pending`] when it has not ended
    /// by then; the caller goes on with the tenants known, and the run still loads them.
    pub async fn discover_for(&self, scope: Scope) -> Result<Waited, DiscoveryError> {
        let run = self.discovery.request(scope);
        let wait = self.config.demand_wait;
        match tokio::time::timeout(wait, self.discovery.ended(run)).await {
            Ok(outcome) => outcome.map(|()| Waited::Ended),
            Err(_elapsed) => Ok(Waited::Pending),
        }
    }

    /// One discovery, loading `scope`'s tenants and those whose installations changed; [`Tenants`] records the
    /// outcome.
    async fn discover_once(&self, scope: Scope) -> Result<(), DiscoveryError> {
        let discovered = self
            .tenants
            .discover(
                &self.gh,
                &self.blobs,
                self.terms.records(),
                time::OffsetDateTime::now_utc(),
                &scope,
            )
            .await?;
        if discovered.first {
            log::info!(tenants = discovered.tenants, slug_holders = discovered.slug_holders; "tenants discovered");
        }
        Ok(())
    }

    /// An organisation's member count, or `None` when unknown (see [`members::Members::count`]).
    pub async fn members(&self, org_id: u64, org_login: &str) -> Option<u64> {
        // Only a shortcut: before discovery, `count` finds the installation itself.
        let installation = self
            .tenants
            .by_org(org_id)
            .ok()
            .flatten()
            .map(|t| t.reader_installation);
        self.members
            .count(&self.gh, org_id, org_login, installation)
            .await
    }

    /// The tenant's tighter of its two installations' GitHub allowances, the reader's and the storage App's, as of
    /// our latest calls. Each organisation has its own; running out pauses its registry until the hour resets.
    pub async fn github_allowance(&self, tenant: &Tenant) -> Option<github::Allowance> {
        let reader = self
            .gh
            .installation_allowance(github::AppKind::Reader, tenant.reader_installation)
            .await;
        let storage = self
            .gh
            .installation_allowance(github::AppKind::Storage, tenant.storage_installation)
            .await;
        [reader, storage]
            .into_iter()
            .flatten()
            .max_by(|a, b| a.used().total_cmp(&b.used()))
    }

    /// The plan of an organisation, or of a personal account, which is always free.
    pub async fn plan(&self, org_id: u64, org_login: &str, personal: bool) -> OrgPlan {
        if personal {
            return self.billing.personal_plan();
        }
        self.billing
            .plan(org_id, self.members(org_id, org_login).await)
    }

    /// What a tenant may do: everything while it is free or subscribed.
    pub async fn standing(&self, tenant: &Tenant) -> Standing {
        if tenant.is_phantom || tenant.personal {
            return Standing::Active;
        }
        let members = self.members(tenant.org_id, &tenant.org_login).await;
        self.billing.standing(tenant.org_id, members)
    }

    /// Keeps a registered organisation's billing in step with its member count, so that growing never breaks its
    /// registry. Called from webhooks, the periodic refresh and an admin accepting the terms: a failure is logged,
    /// and the next refresh tries again.
    ///
    /// - Past the free limit for the first time: its no-card trial starts.
    /// - Past it again, after an earlier trial or subscription ended while it was free: a grace period starts.
    /// - Either only once an admin has accepted the terms: until then the registry stops, as any over the limit
    ///   without a subscription does, and accepting them starts it.
    /// - Subscribed: the members it pays for follow its member count.
    /// - Back at the free limit with an ended subscription: noted, so that growing again earns the grace period.
    pub async fn keep_billing_in_step(&self, tenant: &Tenant) {
        if tenant.personal {
            return;
        }
        let plan = self
            .plan(tenant.org_id, &tenant.org_login, tenant.personal)
            .await;
        let (org_id, login, members) = (tenant.org_id, tenant.org_login.as_str(), plan.members);
        let starts = plan.trial_available || self.billing.grace_due(org_id, members);
        let result = if starts && !self.terms.accepted(org_id).await {
            log::info!(org_id = org_id, members:? = members; "over the free member limit; no trial until an admin accepts the terms");
            Ok(())
        } else if plan.trial_available {
            log::info!(org_id = org_id, members:? = members; "over the free member limit; starting the trial");
            self.billing.start_trial(org_id, login, members, None).await
        } else if self.billing.grace_due(org_id, members) {
            log::info!(org_id = org_id, members:? = members; "over the free member limit again; starting a grace period");
            self.billing.start_grace(org_id, login, members).await
        } else {
            // Each does nothing when it does not apply: an active subscription follows the members (down to 0 when
            // free); an ended one is noted once the organisation is free.
            match self.billing.sync_quantity(org_id, members).await {
                Ok(()) => self.billing.note_free(org_id, members).await,
                Err(e) => Err(e),
            }
        };
        if let Err(e) = result {
            log::warn!(org_id = org_id, error:% = log_chain::LogChain(&e); "keeping billing in step with the members failed");
        }
    }

    /// Refreshes every tenant's storage snapshot, several at a time; cheap when nothing changed.
    pub async fn refresh_storage(&self) {
        use futures_util::StreamExt;
        // Before the first discovery there is nothing to refresh.
        let Ok(tenants) = self.tenants.all() else {
            return;
        };
        let refreshes: Vec<_> = tenants
            .into_iter()
            .map(|tenant| async move {
                if let Err(e) = tenant.refresh(&self.gh, &self.blobs).await {
                    log::warn!(org_id = tenant.org_id, error:% = log_chain::LogChain(&e); "storage refresh failed");
                }
            })
            .collect();
        futures_util::stream::iter(refreshes)
            .buffer_unordered(tenant::TENANT_CONCURRENCY)
            .collect::<Vec<()>>()
            .await;
    }
}

/// The session cookie's sealer: `SESSION_SECRET`'s, or `SESSION_KEY_WRAPPED`'s once one decrypt by `SESSION_KEY_KMS`
/// over `http` gives it.
async fn session_sealer(key: &SessionKey, http: &reqwest::Client) -> Result<Sealer, StartError> {
    match key {
        SessionKey::Secret(secret) => Ok(Sealer::new(secret)),
        SessionKey::Wrapped {
            ciphertext,
            key,
            kms,
        } => {
            let kms = Kms::new(http.clone(), kms.api.clone(), kms.credentials.clone());
            let plaintext = kms
                .decrypt(key, ciphertext, github::now_secs())
                .await
                .map_err(|source| StartError::SessionKey { source })?;
            unwrapped_sealer(&plaintext)
        }
    }
}

/// The sealer for `SESSION_KEY_WRAPPED`'s plaintext, which is a 32-byte key.
fn unwrapped_sealer(plaintext: &[u8]) -> Result<Sealer, StartError> {
    if plaintext.len() != 32 {
        return Err(StartError::SessionKeyLength {
            len: plaintext.len(),
        });
    }
    Ok(Sealer::new(plaintext))
}

/// Routes each request by its `Host`: the apex serves the website and account API, `www.` redirects to the apex,
/// and `{slug}.` serves that tenant's registry. `/healthz` answers on any host.
pub fn router(state: Arc<AppState>) -> Router {
    let apex = apex_router(state.clone());
    let tenant = tenant_router(state.clone());
    let https = state.config.public_scheme == "https";
    let max_body = publish_gate::body_limit(&state.config);
    let limits = request_limits::layer(max_body, &state.config.base_domain);
    Router::new()
        .route("/healthz", get(routes::healthz))
        .with_state(state.clone())
        .fallback(move |request: Request| {
            let (apex, tenant, state) = (apex.clone(), tenant.clone(), state.clone());
            async move {
                let host = routes::request_host(request.headers(), request.uri());
                let Ok(response) = match state.config.host_kind(host.as_deref().unwrap_or_default())
                {
                    HostKind::Apex => apex.oneshot(request).await,
                    HostKind::Tenant(_) => tenant.oneshot(request).await,
                    HostKind::Www => Ok(to_apex(&state, &request)),
                    HostKind::Unknown => Ok(ApiError::NotFound.into_response()),
                };
                response
            }
        })
        // Body limits, deadline, load shedding, each share of requests in flight, and compression.
        .layer(limits)
        .layer(middleware::from_fn(move |request: Request, next: Next| {
            transport_headers(https, request, next)
        }))
        .layer(middleware::from_fn(record_status))
        .layer(
            // A server span per request, started when the work starts. The route only, never the path or the query
            // string: paths name customers' crates and organisations, and queries carry OAuth codes and states.
            tower::ServiceBuilder::new().traced(
                apollo_opentelemetry::default_instrumentation_scope!(),
                |request: &Request| {
                    let route = route(request.uri().path());
                    SpanBuilder::from_name(format!("{} {route}", request.method()))
                        .with_kind(SpanKind::Server)
                        .with_attributes([
                            KeyValue::new("http.request.method", request.method().to_string()),
                            KeyValue::new("http.route", route),
                        ])
                },
            ),
        )
}

/// The route a path belongs to, for telemetry: what kind of request it was, never which crate, version or
/// organisation it named.
fn route(path: &str) -> &'static str {
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    match parts.as_slice() {
        ["index", "config.json"] => "/index/config.json",
        ["index", ..] => "/index/{crate}",
        ["api", "v1", "crates"] => "/api/v1/crates",
        ["api", "v1", "crates", "new"] => "/api/v1/crates/new",
        ["api", "v1", "crates", _, _, "download"] => "/api/v1/crates/{crate}/{version}/download",
        ["api", "v1", "crates", _, _, "yank"] => "/api/v1/crates/{crate}/{version}/yank",
        ["api", "v1", "crates", _, _, "unyank"] => "/api/v1/crates/{crate}/{version}/unyank",
        ["api", "v1", "oidc", "exchange"] => "/api/v1/oidc/exchange",
        ["api", "orgs", _, "compliance", "audit.csv"] => "/api/orgs/{org}/compliance/audit.csv",
        ["api", "orgs", _, "compliance"] => "/api/orgs/{org}/compliance",
        ["api", "orgs", _, _] => "/api/orgs/{org}/{action}",
        ["api", "session"] => "/api/session",
        ["api", "status"] => "/api/status",
        ["api", ..] => "/api/{other}",
        ["auth", ..] => "/auth/{action}",
        ["webhooks", "github"] => "/webhooks/github",
        ["webhooks", "stripe"] => "/webhooks/stripe",
        ["healthz"] => "/healthz",
        ["login"] => "/login",
        ["_app", ..] => "/_app/{asset}",
        _ => "/{page}",
    }
}

/// Records the response status on the request's span.
async fn record_status(request: Request, next: Next) -> Response {
    let response = next.run(request).await;
    apollo_opentelemetry::span_attr!(
        "http.response.status_code" = i64::from(response.status().as_u16())
    );
    if response.status().is_server_error() {
        apollo_opentelemetry::span_err!("{}", response.status());
    }
    response
}

/// Headers for every response on every host, registries and redirects included: HSTS when served over HTTPS, and
/// `nosniff`.
async fn transport_headers(https: bool, request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if https {
        headers.insert(
            header::STRICT_TRANSPORT_SECURITY,
            HeaderValue::from_static("max-age=31536000; includeSubDomains"),
        );
    }
    response
}

fn to_apex(state: &AppState, request: &Request) -> Response {
    let path = request.uri().path_and_query().map_or("/", |p| p.as_str());
    match HeaderValue::from_str(&format!("{}{path}", state.config.apex_url())) {
        Ok(location) => (
            StatusCode::MOVED_PERMANENTLY,
            [(header::LOCATION, location)],
        )
            .into_response(),
        Err(_) => ApiError::NotFound.into_response(),
    }
}

/// The website, the account API and the webhooks, on the apex host.
fn apex_router(state: Arc<AppState>) -> Router {
    let mut router = Router::new();
    if !state.config.is_production() {
        // Only production may be indexed; the website's own robots.txt is for it.
        router = router.route("/robots.txt", get(website::disallow_robots));
    }
    router
        .route("/api/v1/auth", get(routes::apex_auth_info))
        .merge(discovery::waits_for_tenants(
            account::routes(state.clone()),
            &state,
        ))
        .merge(billing::routes())
        .merge(status::routes())
        .merge(discovery::waits_for_tenants(webhooks::routes(), &state))
        .fallback(website::serve)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            website::security_headers,
        ))
        .with_state(state)
}

/// A tenant's registry, on `{slug}.{BASE_DOMAIN}`.
fn tenant_router(state: Arc<AppState>) -> Router {
    let registry = Router::new()
        // Someone who opens the registry's address in a browser gets the page for developers.
        .route(
            "/",
            get(|| async { axum::response::Redirect::temporary("/login") }),
        )
        .route("/login", get(routes::login_page))
        .route("/index/config.json", get(routes::config_json))
        .route("/index/{*path}", get(routes::index_file))
        .route("/api/v1/crates/new", put(routes::publish))
        .route(
            "/api/v1/crates/{name}/{version}/download",
            get(routes::download),
        )
        .route(
            "/api/v1/crates/{name}/{version}/yank",
            axum::routing::delete(routes::yank),
        )
        .route(
            "/api/v1/crates/{name}/{version}/unyank",
            put(routes::unyank),
        )
        .route("/api/v1/oidc/exchange", post(routes::oidc_exchange))
        .route("/api/v1/auth", get(routes::auth_info))
        .merge(search::routes());
    discovery::waits_for_tenants(registry, &state).with_state(state)
}

/// Starts the one task that runs discoveries, [`discovery::keep_discovering`], for as long as the process runs. It
/// runs none until a request or its timer asks.
pub fn spawn_discovery(state: Arc<AppState>) {
    tokio::spawn(async move {
        let state = &*state;
        discovery::keep_discovering(
            &state.discovery,
            |scope| state.discover_once(scope),
            |error, retry_in| discovery::log_failure(&state.gh, error, retry_in),
            state.config.tenant_refresh,
            state.config.discovery_interval,
        )
        .await
    });
}

/// Discovers tenants, at once and then retrying until it succeeds (see [`discovery::keep_discovering`]), and keeps
/// them, their storage snapshots, subscriptions and member counts fresh, and starts the trials of tenants that grew
/// past the free member limit. Webhooks (SPEC §7, and Stripe's) make most of this unnecessary; the timers remain as
/// the backstop, for instance for a webhook that reached an instance being replaced by a deploy. Also checks the
/// Reader App's client secret (see [`sign_in_check`]).
pub fn spawn_refresh(state: Arc<AppState>) {
    let subscriptions = state.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(billing::REFRESH);
        tick.tick().await;
        loop {
            tick.tick().await;
            if let Err(e) = subscriptions.billing.load().await {
                // Without a current list, an organisation's earlier subscription could be missed.
                log::warn!(error:% = log_chain::LogChain(&e); "loading subscriptions failed");
                continue;
            }
            // Recounts each organisation's members once their count expires.
            // Before the first discovery there is no tenant to keep in step; a later tick does it.
            let Ok(tenants) = subscriptions.tenants.all() else {
                continue;
            };
            for tenant in tenants {
                subscriptions.keep_billing_in_step(&tenant).await;
            }
        }
    });
    let storage = state.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(storage.config.storage_refresh);
        tick.tick().await;
        loop {
            tick.tick().await;
            storage.refresh_storage().await;
        }
    });
    let sign_in = state.clone();
    tokio::spawn(sign_in_check::keep_checking(move || {
        let state = sign_in.clone();
        async move { sign_in_check::check_once(&state).await }
    }));
    state.discovery.request(Scope::All);
    spawn_discovery(state);
}

#[cfg(test)]
mod route_tests {
    use super::route;

    #[test]
    fn telemetry_never_names_a_crate_or_organisation() {
        assert_eq!(route("/index/st/or/story_engine"), "/index/{crate}");
        assert_eq!(route("/index/config.json"), "/index/config.json");
        assert_eq!(
            route("/api/v1/crates/story_engine/0.2.0/download"),
            "/api/v1/crates/{crate}/{version}/download"
        );
        assert_eq!(
            route("/api/orgs/acme/onboarding"),
            "/api/orgs/{org}/{action}"
        );
        assert_eq!(
            route("/api/orgs/acme/compliance/audit.csv"),
            "/api/orgs/{org}/compliance/audit.csv"
        );
        assert_eq!(route("/pricing"), "/{page}");
    }
}

#[cfg(test)]
mod tests {
    use axum::{body::Body, routing::get};
    use tower::ServiceExt;

    use super::*;

    #[test]
    fn an_unwrapped_session_key_is_32_bytes() {
        for (len, taken) in [(31, false), (32, true), (33, false)] {
            match unwrapped_sealer(&vec![5; len]) {
                Ok(_) => assert!(taken, "{len}"),
                Err(StartError::SessionKeyLength { len: refused }) => {
                    assert!(!taken, "{len}");
                    assert_eq!(refused, len);
                }
                Err(other) => panic!("{other}"),
            }
        }
    }

    async fn headers(https: bool) -> axum::http::HeaderMap {
        Router::new()
            .route("/", get(|| async { StatusCode::NOT_FOUND }))
            .layer(middleware::from_fn(move |request: Request, next: Next| {
                transport_headers(https, request, next)
            }))
            .oneshot(Request::new(Body::empty()))
            .await
            .unwrap()
            .headers()
            .clone()
    }

    #[tokio::test]
    async fn hsts_on_every_response_over_https() {
        let secure = headers(true).await;
        assert_eq!(
            secure[header::STRICT_TRANSPORT_SECURITY],
            "max-age=31536000; includeSubDomains"
        );
        assert_eq!(secure[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        let plain = headers(false).await;
        assert!(plain.get(header::STRICT_TRANSPORT_SECURITY).is_none());
        assert_eq!(plain[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    }
}
