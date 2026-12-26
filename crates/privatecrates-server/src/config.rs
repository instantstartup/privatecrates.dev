//! Configuration, from the environment only (SPEC §11).

use std::{env, net::SocketAddr, path::PathBuf, time::Duration};

use apollo_errors::Error;
use base64::Engine;
use miette::Diagnostic;
use url::Url;

use crate::kms::{KmsCredentials, KmsKey, KmsKeyVersion};
use privatecrates_common::settings::is_reserved;
use privatecrates_rate::token_bucket::TokenBucketConfig;

/// The production apex; any other `BASE_DOMAIN` is kept out of search engines.
const PRODUCTION_DOMAIN: &str = "privatecrates.dev";
/// Our deployments, which must record terms acceptances in Postgres.
const DEPLOYED_DOMAINS: &[&str] = &[PRODUCTION_DOMAIN, "dev.privatecrates.dev"];

/// Tokens not seen before that may be checked with GitHub: a burst, then a steady rate. Far above what real use
/// needs (a token is checked once per cache period), far below what would worry GitHub.
pub const NEW_TOKENS: TokenBucketConfig = TokenBucketConfig {
    burst: 200,
    per_second: 20.0,
};

/// Each organisation's share of [`NEW_TOKENS`], taken before the server's: a quarter of its burst and rate, so one
/// organisation signing many people in at once leaves the rest of the server's checks to the others, and four at
/// their limit together still stay within the server's.
pub const NEW_TOKENS_PER_ORGANISATION: TokenBucketConfig = TokenBucketConfig {
    burst: 50,
    per_second: 5.0,
};

/// [`Config::first_discovery_wait`] outside tests: long enough for a small deployment's first discovery, short enough
/// that Cargo, which retries a 503, is not held long.
pub const FIRST_DISCOVERY_WAIT: Duration = Duration::from_secs(3);

/// [`Config::discovery_interval`] outside tests: however many requests ask for a discovery, they call GitHub at most
/// once per interval.
pub const DISCOVERY_INTERVAL: Duration = Duration::from_secs(10);

/// [`Config::demand_wait`] outside tests: a request that asked for a discovery waits for it at most this long, then
/// goes on with the tenants known. Longer than [`DISCOVERY_INTERVAL`], so that a run held back by the interval is
/// still waited for.
pub const DEMAND_WAIT: Duration = Duration::from_secs(15);

#[derive(Clone)]
pub struct Config {
    pub bind: SocketAddr,
    /// Tenants are served at `{slug}.{base_domain}`. May include a port, for local testing.
    pub base_domain: String,
    /// `https` in production; `http` only for local testing.
    pub public_scheme: String,
    pub github_api: Url,
    /// Where users sign in: `https://github.com`.
    pub github_web: Url,
    /// The reader App's OAuth client ID, which the credential provider uses for the device flow.
    pub reader_client_id: String,
    /// The reader App's client secret, for the website's sign-in (GitHub's web flow).
    pub reader_client_secret: String,
    /// The Apps' names in their GitHub URLs (`https://github.com/apps/{slug}`), for installation links.
    pub reader_app_slug: String,
    pub storage_app_slug: String,
    pub reader_app: AppConfig,
    pub storage_app: AppConfig,
    /// The EC P-256 key that signs read-only registry tokens (`pcr_…`), ES256.
    pub registry_token_key: SigningKey,
    /// Secrets for verifying GitHub webhooks, one per App: each App has its own. Empty if webhooks are off.
    pub webhook_secrets: Vec<Vec<u8>>,
    /// Where the key for the website's session cookie and sign-in state comes from.
    pub session_key: SessionKey,
    /// The website's static build, served on the apex host. Without it, the apex host serves only the account API.
    pub website_dir: Option<PathBuf>,
    /// The preview (docs/preview.md): PrivateCrates is free, and billing is off whatever Stripe configuration is
    /// present.
    pub preview: bool,
    /// New registries are paused (docs/deploy.md §7): an organisation without a registry can't set one up, and
    /// every existing registry is unaffected.
    pub new_registries_paused: bool,
    /// Postgres, for the durable records (SPEC §10.1). Without it, in local development only, they are kept in
    /// memory.
    pub database_url: Option<String>,
    /// Stripe billing. Without it, every tenant is treated as active.
    pub stripe: Option<StripeConfig>,
    /// Organisations with at most this many members use PrivateCrates for free.
    pub free_member_limit: u64,
    /// The length of the no-card trial that larger organisations get once.
    pub trial_days: u32,
    pub oidc_issuer: String,
    pub oidc_jwks_url: Url,
    pub crates_io_api: Url,
    pub max_crate_bytes: usize,
    pub publish_rate_per_minute: u32,
    pub permission_ttl: Duration,
    /// How fast tokens not seen before are checked with GitHub, across the server ([`NEW_TOKENS`] outside tests).
    pub new_tokens: TokenBucketConfig,
    /// How fast each organisation's tokens not seen before are checked with GitHub, within
    /// [`Self::new_tokens`] ([`NEW_TOKENS_PER_ORGANISATION`] outside tests).
    pub new_tokens_per_organisation: TokenBucketConfig,
    pub tenant_refresh: Duration,
    pub storage_refresh: Duration,
    /// How long a request that needs tenants waits for the first discovery before it answers 503: 3 s, a field only
    /// so that tests can shorten it.
    pub first_discovery_wait: Duration,
    /// The least time between the starts of two discoveries: [`DISCOVERY_INTERVAL`], a field only so that tests can
    /// shorten it.
    pub discovery_interval: Duration,
    /// How long a request waits for the discovery it asked for: [`DEMAND_WAIT`], a field only so that tests can
    /// shorten it.
    pub demand_wait: Duration,
    /// The commit the running image was built from (`PRIVATECRATES_COMMIT`, set by CI's image build), for
    /// `/api/status`; `None` in a build CI didn't make.
    pub commit: Option<String>,
}

#[derive(Clone)]
pub struct AppConfig {
    pub id: u64,
    pub key: SigningKey,
}

/// Where a private key that signs our JWTs is: exactly one of `*_PRIVATE_KEY` and `*_KMS_KEY`; on a deployed domain,
/// only `*_KMS_KEY`.
#[derive(Clone)]
pub enum SigningKey {
    /// The key itself, PEM-encoded: for local development and tests.
    Pem(Vec<u8>),
    /// A Cloud KMS key version that signs for us, and how to reach KMS; the server never holds the key.
    Kms {
        version: KmsKeyVersion,
        kms: Box<KmsConfig>,
    },
}

/// Where the session key comes from: exactly one of `SESSION_SECRET` and `SESSION_KEY_WRAPPED`; on a deployed domain,
/// only `SESSION_KEY_WRAPPED`. No `Debug`: a secret is held in the clear.
#[derive(Clone)]
pub enum SessionKey {
    /// `SESSION_SECRET`, at least 32 bytes: for local development.
    Secret(Vec<u8>),
    /// `SESSION_KEY_WRAPPED`'s ciphertext, decrypted by `SESSION_KEY_KMS` at start.
    Wrapped {
        ciphertext: Vec<u8>,
        key: KmsKey,
        kms: Box<KmsConfig>,
    },
}

#[derive(Clone)]
pub struct KmsConfig {
    /// `https://cloudkms.googleapis.com`.
    pub api: Url,
    pub credentials: KmsCredentials,
}

/// The two variables that can hold one signing key.
#[derive(Clone, Copy)]
struct SigningKeyVars {
    pem: &'static str,
    kms: &'static str,
}

const READER_APP_KEY: SigningKeyVars = SigningKeyVars {
    pem: "READER_APP_PRIVATE_KEY",
    kms: "READER_APP_KMS_KEY",
};
const STORAGE_APP_KEY: SigningKeyVars = SigningKeyVars {
    pem: "STORAGE_APP_PRIVATE_KEY",
    kms: "STORAGE_APP_KMS_KEY",
};
const REGISTRY_TOKEN_KEY: SigningKeyVars = SigningKeyVars {
    pem: "REGISTRY_TOKEN_PRIVATE_KEY",
    kms: "REGISTRY_TOKEN_KMS_KEY",
};

const KMS_API: &str = "https://cloudkms.googleapis.com";

/// The values of `KMS_CREDENTIALS` and `KMS_API_URL`, read only for a key in KMS.
struct KmsVars {
    credentials: Option<String>,
    api: Option<String>,
}

#[derive(Clone)]
pub struct StripeConfig {
    pub api: Url,
    pub secret_key: String,
    pub webhook_secret: Vec<u8>,
    /// The monthly price every subscription is for.
    pub price_id: String,
    /// Read from `secret_key`'s prefix, and checked against `BASE_DOMAIN` at start-up.
    pub mode: StripeMode,
}

/// Which of Stripe's modes a key belongs to. Only production takes real money.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StripeMode {
    /// `sk_test_…` or `rk_test_…`: no real money moves.
    Test,
    /// `sk_live_…` or `rk_live_…`.
    Live,
}

/// What a request's `Host` names.
#[derive(Debug, PartialEq, Eq)]
pub enum HostKind<'a> {
    /// The website and account API.
    Apex,
    /// `www.` + the apex, redirected to the apex.
    Www,
    Tenant(&'a str),
    Unknown,
}

#[derive(Debug, Error, Diagnostic)]
pub enum ConfigError {
    #[error("{name} is not set")]
    #[diagnostic(code(config::missing))]
    Missing { name: &'static str },
    #[error("{name} is invalid: {reason}")]
    #[diagnostic(code(config::invalid))]
    Invalid { name: &'static str, reason: String },
    #[error(
        "{name} is refused on {base_domain}: a deployed server takes its keys only from Cloud KMS; unset {name} and \
         set {instead}"
    )]
    #[diagnostic(code(config::key_outside_kms))]
    KeyOutsideKms {
        name: &'static str,
        instead: &'static str,
        base_domain: String,
    },
    #[error(
        "PRIVATECRATES_COMMIT must be a 40-character lowercase hex commit id, as `git rev-parse HEAD` prints; unset \
         it in a build not made from a commit"
    )]
    #[diagnostic(code(config::not_a_commit))]
    NotACommit,
}

impl Config {
    pub fn from_env() -> Result<Self, ConfigError> {
        let port: u16 = parse_or("PORT", 8080)?;
        let base_domain = required("BASE_DOMAIN")?;
        let public_scheme = optional("PUBLIC_SCHEME").unwrap_or_else(|| "https".into());
        let preview = parse_or("PREVIEW", true)?;
        let database_url = optional("DATABASE_URL");
        if database_url.is_none() && database_required(&base_domain, &public_scheme, preview) {
            // A registry is never created without its terms acceptance recorded.
            return Err(ConfigError::Missing {
                name: "DATABASE_URL",
            });
        }
        let stripe = match optional("STRIPE_SECRET_KEY") {
            Some(secret_key) => {
                let mode = stripe_mode(&secret_key)?;
                check_stripe_mode(&base_domain, mode)?;
                Some(StripeConfig {
                    api: url_or("STRIPE_API_URL", "https://api.stripe.com")?,
                    secret_key,
                    webhook_secret: required("STRIPE_WEBHOOK_SECRET")?.into_bytes(),
                    price_id: required("STRIPE_PRICE_ID")?,
                    mode,
                })
            }
            None => None,
        };
        let kms = KmsVars {
            credentials: optional("KMS_CREDENTIALS"),
            api: optional("KMS_API_URL"),
        };
        let deployed = deployed(&base_domain).then_some(base_domain.as_str());
        let reader_key = signing_key(
            deployed,
            READER_APP_KEY,
            optional(READER_APP_KEY.pem),
            optional(READER_APP_KEY.kms),
            &kms,
        )?;
        let storage_key = signing_key(
            deployed,
            STORAGE_APP_KEY,
            optional(STORAGE_APP_KEY.pem),
            optional(STORAGE_APP_KEY.kms),
            &kms,
        )?;
        let registry_token_key = signing_key(
            deployed,
            REGISTRY_TOKEN_KEY,
            optional(REGISTRY_TOKEN_KEY.pem),
            optional(REGISTRY_TOKEN_KEY.kms),
            &kms,
        )?;
        let session_key = session_key(
            deployed,
            optional("SESSION_SECRET"),
            optional("SESSION_KEY_WRAPPED"),
            optional("SESSION_KEY_KMS"),
            &kms,
        )?;
        Ok(Self {
            bind: SocketAddr::from(([0, 0, 0, 0], port)),
            base_domain,
            public_scheme,
            github_api: url_or("GITHUB_API_URL", "https://api.github.com")?,
            github_web: url_or("GITHUB_WEB_URL", "https://github.com")?,
            reader_client_id: required("READER_APP_CLIENT_ID")?,
            reader_client_secret: required("READER_APP_CLIENT_SECRET")?,
            reader_app_slug: required("READER_APP_SLUG")?,
            storage_app_slug: required("STORAGE_APP_SLUG")?,
            reader_app: AppConfig {
                id: parse_required("READER_APP_ID")?,
                key: reader_key,
            },
            storage_app: AppConfig {
                id: parse_required("STORAGE_APP_ID")?,
                key: storage_key,
            },
            registry_token_key,
            // Comma-separated, e.g. `WEBHOOK_SECRET=reader-secret,storage-secret`: a delivery signed with any of
            // them is accepted. The secrets themselves cannot contain commas.
            webhook_secrets: optional("WEBHOOK_SECRET")
                .map(|v| secrets(&v))
                .unwrap_or_default(),
            session_key,
            website_dir: optional("WEBSITE_DIR").map(PathBuf::from),
            preview,
            new_registries_paused: parse_or("NEW_REGISTRIES_PAUSED", false)?,
            database_url,
            stripe,
            free_member_limit: parse_or("FREE_MEMBER_LIMIT", 5)?,
            trial_days: parse_or("TRIAL_DAYS", 90)?,
            oidc_issuer: optional("OIDC_ISSUER")
                .unwrap_or_else(|| "https://token.actions.githubusercontent.com".into()),
            oidc_jwks_url: url_or(
                "OIDC_JWKS_URL",
                "https://token.actions.githubusercontent.com/.well-known/jwks",
            )?,
            crates_io_api: url_or("CRATES_IO_API_URL", "https://crates.io")?,
            max_crate_bytes: parse_or("MAX_CRATE_BYTES", 20 * 1024 * 1024)?,
            publish_rate_per_minute: parse_or("PUBLISH_RATE_PER_MINUTE", 30)?,
            permission_ttl: Duration::from_secs(parse_or("PERMISSION_TTL_SECS", 300)?),
            new_tokens: NEW_TOKENS,
            new_tokens_per_organisation: NEW_TOKENS_PER_ORGANISATION,
            tenant_refresh: Duration::from_secs(parse_or("TENANT_REFRESH_SECS", 600)?),
            storage_refresh: Duration::from_secs(parse_or("STORAGE_REFRESH_SECS", 60)?),
            first_discovery_wait: FIRST_DISCOVERY_WAIT,
            discovery_interval: DISCOVERY_INTERVAL,
            demand_wait: DEMAND_WAIT,
            commit: commit(optional("PRIVATECRATES_COMMIT"))?,
        })
    }

    /// The public base URL of a tenant, e.g. `https://acme.privatecrates.dev`.
    pub fn tenant_base_url(&self, slug: &str) -> String {
        format!("{}://{slug}.{}", self.public_scheme, self.base_domain)
    }

    /// The index URL clients configure for a tenant's registry, e.g. `sparse+https://acme.privatecrates.dev/index/`: a
    /// packaged manifest names its dependencies on the registry by it.
    pub fn tenant_index_url(&self, slug: &str) -> String {
        privatecrates_common::audience::index_url(&self.tenant_base_url(slug))
    }

    /// The website's URL, e.g. `https://privatecrates.dev`: also the only `Origin` its API accepts.
    pub fn apex_url(&self) -> String {
        format!("{}://{}", self.public_scheme, self.base_domain)
    }

    /// Where an organisation admin manages the organisation's registry and subscription: its own account page, so
    /// that a link in an error lands on the organisation it is about.
    pub fn account_url(&self, org: &str) -> String {
        format!("{}/account?org={org}", self.apex_url())
    }

    /// Where the terms an organisation admin accepts are published.
    pub fn terms_url(&self) -> String {
        format!("{}/legal/terms", self.apex_url())
    }

    /// Whether this is the production deployment, the only one search engines may index.
    pub fn is_production(&self) -> bool {
        self.base_domain == PRODUCTION_DOMAIN
    }

    /// The tenant slug for a `Host` header, if it is a subdomain of the base domain. Reserved names are never
    /// tenants.
    pub fn slug_for_host<'a>(&self, host: &'a str) -> Option<&'a str> {
        slug_for_host(&self.base_domain, host)
    }

    /// Classifies a lowercase `Host` header.
    pub fn host_kind<'a>(&self, host: &'a str) -> HostKind<'a> {
        host_kind(&self.base_domain, host)
    }
}

/// [`Config::slug_for_host`], for code that holds the base domain alone.
fn slug_for_host<'a>(base_domain: &str, host: &'a str) -> Option<&'a str> {
    let slug = host.strip_suffix(base_domain)?.strip_suffix('.')?;
    // Only names a registry could have: anything else never becomes a stand-in registry, and so never reaches the
    // HTML of its /login page.
    (crate::tenant::slug_is_valid(slug) && !is_reserved(slug)).then_some(slug)
}

/// [`Config::host_kind`], for code that holds the base domain alone.
pub(crate) fn host_kind<'a>(base_domain: &str, host: &'a str) -> HostKind<'a> {
    if host == base_domain {
        HostKind::Apex
    } else if host.strip_prefix("www.") == Some(base_domain) {
        HostKind::Www
    } else {
        slug_for_host(base_domain, host).map_or(HostKind::Unknown, HostKind::Tenant)
    }
}

/// Whether this looks like a deployment rather than local development: one of our domains, or a public preview.
fn database_required(base_domain: &str, public_scheme: &str, preview: bool) -> bool {
    deployed(base_domain) || (preview && public_scheme == "https")
}

/// Whether `base_domain` is one of our deployments, which take signing keys and the session key only from Cloud KMS.
fn deployed(base_domain: &str) -> bool {
    DEPLOYED_DOMAINS.contains(&base_domain)
}

/// The mode of a Stripe secret (`sk_`) or restricted (`rk_`) key. The error never holds the key.
fn stripe_mode(key: &str) -> Result<StripeMode, ConfigError> {
    if ["sk_test_", "rk_test_"].iter().any(|p| key.starts_with(p)) {
        Ok(StripeMode::Test)
    } else if ["sk_live_", "rk_live_"].iter().any(|p| key.starts_with(p)) {
        Ok(StripeMode::Live)
    } else {
        Err(ConfigError::Invalid {
            name: "STRIPE_SECRET_KEY",
            reason: "must be a Stripe secret or restricted key, starting sk_test_, rk_test_, sk_live_ or rk_live_"
                .into(),
        })
    }
}

/// Live keys only on production, test keys everywhere else, as `scripts/stripe-setup.sh` sets them up: a server
/// off production never takes real money, and production never takes test payments.
fn check_stripe_mode(base_domain: &str, mode: StripeMode) -> Result<(), ConfigError> {
    let reason = match (base_domain == PRODUCTION_DOMAIN, mode) {
        (true, StripeMode::Live) | (false, StripeMode::Test) => return Ok(()),
        (false, StripeMode::Live) => format!(
            "it is a live-mode key, but BASE_DOMAIN {base_domain} is not production: use a test-mode key \
             (sk_test_… or rk_test_…)"
        ),
        (true, StripeMode::Test) => format!(
            "it is a test-mode key, but BASE_DOMAIN {base_domain} is production: use a live-mode key \
             (sk_live_… or rk_live_…)"
        ),
    };
    Err(ConfigError::Invalid {
        name: "STRIPE_SECRET_KEY",
        reason,
    })
}

/// A signing key from exactly one of its two variables, `pem` and `kms_key` their values; a key in KMS with the
/// settings `kms` gives. `deployed`, the base domain when it is one of ours, refuses a PEM whatever else is set.
fn signing_key(
    deployed: Option<&str>,
    vars: SigningKeyVars,
    pem: Option<String>,
    kms_key: Option<String>,
    kms: &KmsVars,
) -> Result<SigningKey, ConfigError> {
    if let (Some(base_domain), Some(_)) = (deployed, &pem) {
        return Err(ConfigError::KeyOutsideKms {
            name: vars.pem,
            instead: vars.kms,
            base_domain: base_domain.into(),
        });
    }
    match (pem, kms_key) {
        (Some(_), Some(_)) => Err(ConfigError::Invalid {
            name: vars.kms,
            reason: format!("set {} or {}, not both", vars.kms, vars.pem),
        }),
        (None, None) => Err(ConfigError::Missing { name: vars.kms }),
        (Some(pem), None) => Ok(SigningKey::Pem(pem.into_bytes())),
        (None, Some(name)) => Ok(SigningKey::Kms {
            version: kms_key_version(vars.kms, &name)?,
            kms: Box::new(kms_config(kms)?),
        }),
    }
}

/// The session key from exactly one of `SESSION_SECRET` (`secret`) and `SESSION_KEY_WRAPPED` (`wrapped`), the
/// latter with `SESSION_KEY_KMS` (`kms_key`) and the settings `kms` gives. `deployed`, the base domain when it is one
/// of ours, refuses `SESSION_SECRET` whatever else is set. No error quotes a value.
fn session_key(
    deployed: Option<&str>,
    secret: Option<String>,
    wrapped: Option<String>,
    kms_key: Option<String>,
    kms: &KmsVars,
) -> Result<SessionKey, ConfigError> {
    const WRAPPED: &str = "SESSION_KEY_WRAPPED";
    const KMS_KEY: &str = "SESSION_KEY_KMS";
    if let (Some(base_domain), Some(_)) = (deployed, &secret) {
        return Err(ConfigError::KeyOutsideKms {
            name: "SESSION_SECRET",
            instead: WRAPPED,
            base_domain: base_domain.into(),
        });
    }
    match (secret, wrapped) {
        (Some(_), Some(_)) => Err(ConfigError::Invalid {
            name: WRAPPED,
            reason: "set SESSION_KEY_WRAPPED or SESSION_SECRET, not both".into(),
        }),
        (None, None) => Err(ConfigError::Missing { name: WRAPPED }),
        (Some(secret), None) => Ok(SessionKey::Secret(long_enough("SESSION_SECRET", secret)?)),
        (None, Some(wrapped)) => {
            // `base64` may end its output with a newline.
            let ciphertext = base64::engine::general_purpose::STANDARD
                .decode(wrapped.trim())
                .ok()
                .filter(|c| !c.is_empty())
                .ok_or_else(|| ConfigError::Invalid {
                    name: WRAPPED,
                    reason: "expected base64".into(),
                })?;
            let name = kms_key.ok_or(ConfigError::Missing { name: KMS_KEY })?;
            let key = KmsKey::parse(&name).ok_or_else(|| ConfigError::Invalid {
                name: KMS_KEY,
                reason: format!("expected {}", KmsKey::SHAPE),
            })?;
            Ok(SessionKey::Wrapped {
                ciphertext,
                key,
                kms: Box::new(kms_config(kms)?),
            })
        }
    }
}

fn kms_config(vars: &KmsVars) -> Result<KmsConfig, ConfigError> {
    let credentials = vars.credentials.as_deref().ok_or(ConfigError::Missing {
        name: "KMS_CREDENTIALS",
    })?;
    Ok(KmsConfig {
        api: parse("KMS_API_URL", vars.api.as_deref().unwrap_or(KMS_API))?,
        credentials: kms_credentials(credentials)?,
    })
}

fn kms_key_version(name: &'static str, value: &str) -> Result<KmsKeyVersion, ConfigError> {
    KmsKeyVersion::parse(value).ok_or_else(|| ConfigError::Invalid {
        name,
        reason: format!("expected {}", KmsKeyVersion::SHAPE),
    })
}

/// The error never holds the value: it is a private key.
fn kms_credentials(value: &str) -> Result<KmsCredentials, ConfigError> {
    KmsCredentials::parse(value).map_err(|reason| ConfigError::Invalid {
        name: "KMS_CREDENTIALS",
        reason: reason.into(),
    })
}

/// `name`'s value, if it is at least 32 bytes.
fn long_enough(name: &'static str, value: String) -> Result<Vec<u8>, ConfigError> {
    let value = value.into_bytes();
    if value.len() < 32 {
        return Err(ConfigError::Invalid {
            name,
            reason: "must be a string of at least 32 bytes, such as the output of `openssl rand -base64 48`"
                .into(),
        });
    }
    Ok(value)
}

/// The environment variable `name`'s value, or `None` when it is unset, empty or not UTF-8.
fn optional(name: &'static str) -> Option<String> {
    env::var(name).ok().filter(|v| !v.is_empty())
}

fn required(name: &'static str) -> Result<String, ConfigError> {
    optional(name).ok_or(ConfigError::Missing { name })
}

fn parse_required<T: std::str::FromStr>(name: &'static str) -> Result<T, ConfigError>
where
    T::Err: std::fmt::Display,
{
    parse(name, &required(name)?)
}

fn parse_or<T: std::str::FromStr>(name: &'static str, default: T) -> Result<T, ConfigError>
where
    T::Err: std::fmt::Display,
{
    optional(name).map_or(Ok(default), |v| parse(name, &v))
}

fn parse<T: std::str::FromStr>(name: &'static str, value: &str) -> Result<T, ConfigError>
where
    T::Err: std::fmt::Display,
{
    value.parse().map_err(|e: T::Err| ConfigError::Invalid {
        name,
        reason: e.to_string(),
    })
}

/// A comma-separated list of secrets, ignoring surrounding whitespace and empty entries.
fn secrets(value: &str) -> Vec<Vec<u8>> {
    value
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.as_bytes().to_vec())
        .collect()
}

/// `PRIVATECRATES_COMMIT`'s value, if it is a full commit id.
fn commit(value: Option<String>) -> Result<Option<String>, ConfigError> {
    match value {
        Some(v) if v.len() != 40 || !v.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) => {
            Err(ConfigError::NotACommit)
        }
        v => Ok(v),
    }
}

fn url_or(name: &'static str, default: &str) -> Result<Url, ConfigError> {
    parse(name, &optional(name).unwrap_or_else(|| default.into()))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn config(base_domain: &str) -> Config {
        Config {
            bind: SocketAddr::from(([127, 0, 0, 1], 0)),
            base_domain: base_domain.into(),
            public_scheme: "https".into(),
            github_api: "https://api.github.com".parse().unwrap(),
            github_web: "https://github.com".parse().unwrap(),
            reader_client_id: "Iv1.test".into(),
            reader_client_secret: "secret".into(),
            reader_app_slug: "privatecrates-reader".into(),
            storage_app_slug: "privatecrates-storage".into(),
            reader_app: AppConfig {
                id: 1,
                key: SigningKey::Pem(vec![]),
            },
            storage_app: AppConfig {
                id: 2,
                key: SigningKey::Pem(vec![]),
            },
            registry_token_key: SigningKey::Pem(vec![]),
            webhook_secrets: Vec::new(),
            session_key: SessionKey::Secret(vec![8; 32]),
            website_dir: None,
            preview: false,
            new_registries_paused: false,
            database_url: None,
            stripe: None,
            free_member_limit: 5,
            trial_days: 90,
            oidc_issuer: "https://token.actions.githubusercontent.com".into(),
            oidc_jwks_url: "https://token.actions.githubusercontent.com/.well-known/jwks"
                .parse()
                .unwrap(),
            crates_io_api: "https://crates.io".parse().unwrap(),
            max_crate_bytes: 1024,
            publish_rate_per_minute: 30,
            permission_ttl: Duration::from_secs(300),
            new_tokens: NEW_TOKENS,
            new_tokens_per_organisation: NEW_TOKENS_PER_ORGANISATION,
            tenant_refresh: Duration::from_secs(600),
            storage_refresh: Duration::from_secs(60),
            first_discovery_wait: FIRST_DISCOVERY_WAIT,
            discovery_interval: DISCOVERY_INTERVAL,
            demand_wait: DEMAND_WAIT,
            commit: None,
        }
    }

    #[test]
    fn a_commit_is_a_full_lowercase_commit_id() {
        let id = "0123456789abcdef0123456789abcdef01234567";
        for (value, read) in [
            (None, Some(None)),
            (Some(id), Some(Some(id))),
            (Some("abc"), None),
            (Some(&id[1..]), None),
            (Some("0123456789ABCDEF0123456789ABCDEF01234567"), None),
            (Some("0123456789abcdef0123456789abcdef0123456g"), None),
        ] {
            let result = commit(value.map(String::from));
            match read {
                Some(read) => assert_eq!(result.unwrap().as_deref(), read, "{value:?}"),
                None => assert!(matches!(result, Err(ConfigError::NotACommit)), "{value:?}"),
            }
        }
    }

    #[test]
    fn slug_from_host() {
        let c = config("privatecrates.dev");
        assert_eq!(c.slug_for_host("acme.privatecrates.dev"), Some("acme"));
        assert_eq!(c.slug_for_host("privatecrates.dev"), None);
        assert_eq!(c.slug_for_host("a.b.privatecrates.dev"), None);
        assert_eq!(c.slug_for_host("acmeprivatecrates.dev"), None);
        assert_eq!(c.slug_for_host("acme.example.com"), None);
        assert_eq!(c.slug_for_host("www.privatecrates.dev"), None);
        let local = config("localhost:8080");
        assert_eq!(local.slug_for_host("acme.localhost:8080"), Some("acme"));
    }

    #[test]
    fn webhook_secrets() {
        assert_eq!(secrets("one"), vec![b"one".to_vec()]);
        assert_eq!(
            secrets(" reader , storage,"),
            vec![b"reader".to_vec(), b"storage".to_vec()]
        );
        assert!(secrets(",").is_empty());
    }

    #[test]
    fn only_the_production_domain_is_production() {
        assert!(config("privatecrates.dev").is_production());
        assert!(!config("dev.privatecrates.dev").is_production());
        assert!(!config("localhost:8080").is_production());
    }

    #[test]
    fn deployments_need_a_database() {
        assert!(database_required("privatecrates.dev", "https", false));
        assert!(database_required("dev.privatecrates.dev", "http", false));
        assert!(database_required("staging.example.com", "https", true));
        assert!(!database_required("localhost:8080", "http", true));
        assert!(!database_required("staging.example.com", "https", false));
    }

    #[test]
    fn stripe_mode_reads_each_prefix() {
        for (key, mode) in [
            ("sk_test_x", StripeMode::Test),
            ("rk_test_x", StripeMode::Test),
            ("sk_live_x", StripeMode::Live),
            ("rk_live_x", StripeMode::Live),
        ] {
            assert_eq!(stripe_mode(key).unwrap(), mode, "{key}");
        }
        for key in ["pk_test_x", "sk_x", "sk_test", ""] {
            assert!(
                matches!(
                    stripe_mode(key),
                    Err(ConfigError::Invalid {
                        name: "STRIPE_SECRET_KEY",
                        ..
                    })
                ),
                "{key}"
            );
        }
    }

    #[test]
    fn live_key_only_on_production() {
        for (domain, mode, ok) in [
            ("privatecrates.dev", StripeMode::Live, true),
            ("dev.privatecrates.dev", StripeMode::Live, false),
            ("localhost:8080", StripeMode::Live, false),
            ("privatecrates.dev", StripeMode::Test, false),
            ("dev.privatecrates.dev", StripeMode::Test, true),
            ("localhost:8080", StripeMode::Test, true),
        ] {
            assert_eq!(
                check_stripe_mode(domain, mode).is_ok(),
                ok,
                "{domain} {mode:?}"
            );
        }
        let error = check_stripe_mode("dev.privatecrates.dev", StripeMode::Live).unwrap_err();
        assert_eq!(
            error.to_string(),
            "STRIPE_SECRET_KEY is invalid: it is a live-mode key, but BASE_DOMAIN dev.privatecrates.dev is not \
             production: use a test-mode key (sk_test_… or rk_test_…)"
        );
    }

    /// Over generated keys, valid and not: no error from reading or checking a key repeats it.
    #[test]
    fn no_stripe_key_error_holds_the_key() {
        let seed: u64 = 0x5eed_57a1;
        println!("seed {seed:#x}");
        let mut state = seed;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        const PIECES: &[&str] = &[
            "sk_",
            "rk_",
            "pk_",
            "test_",
            "live_",
            "_",
            "x",
            "Z9",
            "é",
            " ",
            "privatecrates.dev",
        ];
        for _ in 0..5000 {
            let pieces = next() % 6;
            let mut key: String = (0..pieces)
                .map(|_| PIECES[(next() % PIECES.len() as u64) as usize])
                .collect();
            key.push_str(&format!("{:x}", next()));
            let errors = match stripe_mode(&key) {
                Err(e) => vec![e],
                Ok(mode) => [
                    "privatecrates.dev",
                    "dev.privatecrates.dev",
                    "localhost:8080",
                ]
                .into_iter()
                .filter_map(|domain| check_stripe_mode(domain, mode).err())
                .collect(),
            };
            for e in errors {
                for text in [e.to_string(), format!("{e:?}")] {
                    assert!(!text.contains(&key), "seed {seed:#x}: {key:?} in {text}");
                }
            }
        }
    }

    const KEY_VERSION: &str = "projects/p/locations/l/keyRings/r/cryptoKeys/k/cryptoKeyVersions/1";

    /// A service account's JSON key as Google's console downloads it, trimmed to what is read.
    fn credentials_json() -> String {
        serde_json::json!({
            "client_email": "signer@p.iam.gserviceaccount.com",
            "private_key": privatecrates_testkit::app_private_key(),
            "token_uri": "https://oauth2.googleapis.com/token",
        })
        .to_string()
    }

    fn kms_vars(credentials: Option<&str>, api: Option<&str>) -> KmsVars {
        KmsVars {
            credentials: credentials.map(String::from),
            api: api.map(String::from),
        }
    }

    #[test]
    fn signing_key_takes_exactly_one_source() {
        let name = KEY_VERSION;
        let some = |v: &str| Some(v.to_owned());
        let credentials = credentials_json();
        let kms = kms_vars(Some(credentials.as_str()), None);
        assert!(matches!(
            signing_key(None, READER_APP_KEY, some("pem"), None, &kms),
            Ok(SigningKey::Pem(pem)) if pem == b"pem"
        ));
        assert!(matches!(
            signing_key(None, READER_APP_KEY, None, some(name), &kms),
            Ok(SigningKey::Kms { version, kms })
                if version.as_str() == name && kms.api.as_str() == "https://cloudkms.googleapis.com/"
        ));
        for (vars, pem, kms_key, shown) in [
            (
                READER_APP_KEY,
                some("pem"),
                some(name),
                "READER_APP_KMS_KEY is invalid: set READER_APP_KMS_KEY or READER_APP_PRIVATE_KEY, not both",
            ),
            (READER_APP_KEY, None, None, "READER_APP_KMS_KEY is not set"),
            (
                READER_APP_KEY,
                None,
                some("projects/p"),
                "READER_APP_KMS_KEY is invalid: expected \
                 projects/…/locations/…/keyRings/…/cryptoKeys/…/cryptoKeyVersions/N",
            ),
            (
                REGISTRY_TOKEN_KEY,
                some("pem"),
                some(name),
                "REGISTRY_TOKEN_KMS_KEY is invalid: set REGISTRY_TOKEN_KMS_KEY or REGISTRY_TOKEN_PRIVATE_KEY, not \
                 both",
            ),
            (
                REGISTRY_TOKEN_KEY,
                None,
                None,
                "REGISTRY_TOKEN_KMS_KEY is not set",
            ),
            (
                REGISTRY_TOKEN_KEY,
                None,
                some("projects/p"),
                "REGISTRY_TOKEN_KMS_KEY is invalid: expected \
                 projects/…/locations/…/keyRings/…/cryptoKeys/…/cryptoKeyVersions/N",
            ),
        ] {
            let error = signing_key(None, vars, pem, kms_key, &kms)
                .err()
                .expect("refused");
            assert_eq!(error.to_string(), shown);
        }
    }

    #[test]
    fn a_kms_key_takes_the_kms_settings() {
        let key = || Some(KEY_VERSION.to_owned());
        let credentials = credentials_json();
        for (vars, refused_for) in [
            (kms_vars(None, None), "KMS_CREDENTIALS"),
            (kms_vars(Some("not json"), None), "KMS_CREDENTIALS"),
            (
                kms_vars(Some(credentials.as_str()), Some("not a url")),
                "KMS_API_URL",
            ),
        ] {
            let error = signing_key(None, READER_APP_KEY, None, key(), &vars)
                .err()
                .expect("refused");
            match (&error, refused_for) {
                (ConfigError::Missing { name }, "KMS_CREDENTIALS")
                    if vars.credentials.is_none() =>
                {
                    assert_eq!(*name, refused_for)
                }
                (ConfigError::Invalid { name, reason }, _) => {
                    assert_eq!(*name, refused_for);
                    assert!(!reason.contains("not json") && !reason.contains("not a url"));
                }
                _ => panic!("{error}"),
            }
        }
        let pointed = kms_vars(Some(credentials.as_str()), Some("http://127.0.0.1:9/"));
        assert!(matches!(
            signing_key(None, READER_APP_KEY, None, key(), &pointed),
            Ok(SigningKey::Kms { kms, .. }) if kms.api.as_str() == "http://127.0.0.1:9/"
        ));
        // An App with a PEM never reads them.
        let broken = kms_vars(Some("not json"), Some("not a url"));
        assert!(matches!(
            signing_key(None, READER_APP_KEY, Some("pem".into()), None, &broken),
            Ok(SigningKey::Pem(_))
        ));
    }

    #[test]
    fn session_key_comes_from_exactly_one_source() {
        const KEY: &str = "projects/p/locations/l/keyRings/r/cryptoKeys/session";
        let secret = "sentinel session secret, 32 bytes long";
        let wrapped = format!(
            "{}\n",
            base64::engine::general_purpose::STANDARD.encode("sentinel ciphertext")
        );
        let credentials = credentials_json();
        let kms = kms_vars(Some(credentials.as_str()), None);
        let no_kms = kms_vars(None, None);
        let some = |v: &str| Some(v.to_owned());
        let refused = |e: &ConfigError| match e {
            ConfigError::Missing { name } => (*name, "missing"),
            ConfigError::Invalid { name, .. } => (*name, "invalid"),
            ConfigError::KeyOutsideKms { name, .. } => (*name, "outside kms"),
            ConfigError::NotACommit => ("PRIVATECRATES_COMMIT", "not a commit"),
        };
        for (secret, wrapped, kms_key, vars, shown) in [
            (
                some(secret),
                some(&wrapped),
                some(KEY),
                &kms,
                ("SESSION_KEY_WRAPPED", "invalid"),
            ),
            (None, None, None, &kms, ("SESSION_KEY_WRAPPED", "missing")),
            (
                some("sentinel short"),
                None,
                None,
                &kms,
                ("SESSION_SECRET", "invalid"),
            ),
            (
                None,
                some("sentinel not base64!"),
                some(KEY),
                &kms,
                ("SESSION_KEY_WRAPPED", "invalid"),
            ),
            (
                None,
                some(&wrapped),
                None,
                &kms,
                ("SESSION_KEY_KMS", "missing"),
            ),
            (
                None,
                some(&wrapped),
                some(KMS_KEY_VERSION_OF_SESSION),
                &kms,
                ("SESSION_KEY_KMS", "invalid"),
            ),
            (
                None,
                some(&wrapped),
                some(KEY),
                &no_kms,
                ("KMS_CREDENTIALS", "missing"),
            ),
        ] {
            let values: Vec<String> = [&secret, &wrapped, &kms_key]
                .into_iter()
                .flatten()
                .map(|v| v.trim().to_owned())
                .collect();
            let error = session_key(None, secret, wrapped, kms_key, vars)
                .err()
                .expect("refused");
            assert_eq!(refused(&error), shown, "{error}");
            for value in values {
                assert!(!error.to_string().contains(&value), "{error}");
            }
        }
        assert!(matches!(
            session_key(None, some(secret), None, None, &no_kms),
            Ok(SessionKey::Secret(s)) if s == secret.as_bytes()
        ));
        assert!(matches!(
            session_key(None, None, some(&wrapped), some(KEY), &kms),
            Ok(SessionKey::Wrapped { ciphertext, key, .. })
                if ciphertext == b"sentinel ciphertext" && key.as_str() == KEY
        ));
    }

    #[test]
    fn deployed_domains_take_keys_only_from_kms() {
        const SESSION_KMS: &str = "projects/p/locations/l/keyRings/r/cryptoKeys/session";
        const PEM: &str = "sentinel private key";
        const SECRET: &str = "sentinel session secret, 32 bytes long";
        let wrapped = base64::engine::general_purpose::STANDARD.encode("ciphertext");
        let credentials = credentials_json();
        let kms = kms_vars(Some(credentials.as_str()), None);
        let some = |v: &str| Some(v.to_owned());
        for domain in DEPLOYED_DOMAINS {
            let deployed = deployed(domain).then_some(*domain);
            assert_eq!(deployed, Some(*domain));
            let mut refusals = Vec::new();
            for vars in [READER_APP_KEY, STORAGE_APP_KEY, REGISTRY_TOKEN_KEY] {
                for kms_key in [None, some(KEY_VERSION)] {
                    let error = signing_key(deployed, vars, some(PEM), kms_key, &kms)
                        .err()
                        .expect("refused");
                    refusals.push((error, vars.pem, vars.kms, PEM));
                }
                assert!(matches!(
                    signing_key(deployed, vars, None, some(KEY_VERSION), &kms),
                    Ok(SigningKey::Kms { .. })
                ));
            }
            for wrapped in [None, some(&wrapped)] {
                let error = session_key(deployed, some(SECRET), wrapped, some(SESSION_KMS), &kms)
                    .err()
                    .expect("refused");
                refusals.push((error, "SESSION_SECRET", "SESSION_KEY_WRAPPED", SECRET));
            }
            assert!(matches!(
                session_key(deployed, None, some(&wrapped), some(SESSION_KMS), &kms),
                Ok(SessionKey::Wrapped { .. })
            ));
            for (error, refused, wanted, value) in refusals {
                assert!(
                    matches!(
                        &error,
                        ConfigError::KeyOutsideKms { name, instead, base_domain }
                            if *name == refused && *instead == wanted && base_domain == *domain
                    ),
                    "{error}"
                );
                for text in [error.to_string(), format!("{error:?}")] {
                    assert!(!text.contains(value), "{text}");
                }
            }
        }
        assert_eq!(
            signing_key(
                Some("dev.privatecrates.dev"),
                READER_APP_KEY,
                some(PEM),
                None,
                &kms
            )
            .err()
            .expect("refused")
            .to_string(),
            "READER_APP_PRIVATE_KEY is refused on dev.privatecrates.dev: a deployed server takes its keys only from \
             Cloud KMS; unset READER_APP_PRIVATE_KEY and set READER_APP_KMS_KEY"
        );
        let local = deployed("localhost:8080").then_some("localhost:8080");
        assert_eq!(local, None);
        assert!(matches!(
            signing_key(local, READER_APP_KEY, some(PEM), None, &kms),
            Ok(SigningKey::Pem(_))
        ));
        assert!(matches!(
            session_key(local, some(SECRET), None, None, &kms),
            Ok(SessionKey::Secret(_))
        ));
    }

    /// A key version's name where a key's is wanted.
    const KMS_KEY_VERSION_OF_SESSION: &str =
        "projects/p/locations/l/keyRings/r/cryptoKeys/session/cryptoKeyVersions/1";

    #[test]
    fn host_kinds() {
        let c = config("privatecrates.dev");
        assert_eq!(c.host_kind("privatecrates.dev"), HostKind::Apex);
        assert_eq!(c.host_kind("www.privatecrates.dev"), HostKind::Www);
        assert_eq!(
            c.host_kind("acme.privatecrates.dev"),
            HostKind::Tenant("acme")
        );
        assert_eq!(c.host_kind("api.privatecrates.dev"), HostKind::Unknown);
        assert_eq!(c.host_kind("example.com"), HostKind::Unknown);
        assert_eq!(c.host_kind("wwwprivatecrates.dev"), HostKind::Unknown);
    }
}
