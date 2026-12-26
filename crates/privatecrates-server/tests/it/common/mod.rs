//! A running PrivateCrates server against a fake GitHub.

use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use bytes::Bytes;
use privatecrates_common::{TERMS_VERSION, audience, sha256_hex};
use privatecrates_rate::token_bucket::TokenBucketConfig;
use privatecrates_server::{
    AppState,
    config::{self, AppConfig, Config, SessionKey, SigningKey, StripeConfig, StripeMode},
    records::{self, Acceptance, Via},
    router, spawn_discovery,
    tenant::{DiscoveryError, Scope},
};
use privatecrates_testkit::{FakeGitHub, Org, READER_APP_ID, STORAGE_APP_ID, stripe::FakeStripe};
use serde_json::{Value, json};

/// Each App signs its webhooks with its own secret.
pub const READER_WEBHOOK_SECRET: &[u8] = b"the reader App's webhook secret";
pub const STORAGE_WEBHOOK_SECRET: &[u8] = b"the storage App's webhook secret";

/// The production limit on tokens not seen before, but with a refill so slow (one token every ~17 minutes) that
/// none comes back while a test runs: how many are admitted depends only on the burst, not on the runner's speed.
/// The rate can't be zero: the bucket refuses a config that never refills.
pub const NEW_TOKENS: TokenBucketConfig = TokenBucketConfig {
    per_second: 0.001,
    ..config::NEW_TOKENS
};

/// Each organisation's share of [`NEW_TOKENS`], the production share refilling as slowly.
pub const NEW_TOKENS_PER_ORGANISATION: TokenBucketConfig = TokenBucketConfig {
    per_second: 0.001,
    ..config::NEW_TOKENS_PER_ORGANISATION
};

/// A discovery of every organisation by the server's runner, awaited to its end: what a test that changed the fake
/// GitHub runs before it reads.
pub trait DiscoverAll {
    fn discover(&self) -> impl std::future::Future<Output = Result<(), DiscoveryError>> + Send;
}

impl DiscoverAll for AppState {
    async fn discover(&self) -> Result<(), DiscoveryError> {
        let run = self.discovery.request(Scope::All);
        self.discovery.ended(run).await
    }
}

pub struct Harness {
    pub fake: FakeGitHub,
    pub stripe: Option<FakeStripe>,
    pub org: Org,
    pub state: Arc<AppState>,
    pub port: u16,
    pub client: reqwest::Client,
}

/// What a test needs beyond the registry.
pub struct Options {
    /// The preview (`PREVIEW`), free for everyone, as the server defaults to; billing tests turn it off.
    pub preview: bool,
    /// New registries are paused (`NEW_REGISTRIES_PAUSED`); off, as the server defaults to.
    pub new_registries_paused: bool,
    /// Bill through a fake Stripe; otherwise every tenant is active.
    pub stripe: bool,
    pub website_dir: Option<PathBuf>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            preview: true,
            new_registries_paused: false,
            stripe: false,
            website_dir: None,
        }
    }
}

impl Harness {
    pub async fn start() -> Self {
        Self::start_with(Options::default()).await
    }

    pub async fn start_with(options: Options) -> Self {
        let (harness, discovered) = Self::launch(options, |_, _| {}).await;
        discovered.unwrap();
        harness
    }

    /// Starts the server once `prepare` has set up the fake GitHub and the config, and returns what its first
    /// discovery gave rather than unwrapping it: the server serves whatever state that left it in.
    pub async fn start_prepared(
        prepare: impl FnOnce(&FakeGitHub, &mut Config),
    ) -> (Self, Result<(), DiscoveryError>) {
        Self::launch(Options::default(), prepare).await
    }

    /// Starts the server serving, once `prepare` has set up the fake GitHub and the config, with no discovery run:
    /// the caller asks for the first one ([`DiscoverAll::discover`]), as the server's own start-up does while it
    /// serves.
    pub async fn start_undiscovered(prepare: impl FnOnce(&FakeGitHub, &mut Config)) -> Self {
        let harness = Self::serve(Options::default(), prepare).await;
        harness.state.billing.load().await.unwrap();
        harness
    }

    async fn launch(
        options: Options,
        prepare: impl FnOnce(&FakeGitHub, &mut Config),
    ) -> (Self, Result<(), DiscoveryError>) {
        let harness = Self::serve(options, prepare).await;
        let discovered = harness.state.discover().await;
        harness.state.billing.load().await.unwrap();
        (harness, discovered)
    }

    async fn serve(options: Options, prepare: impl FnOnce(&FakeGitHub, &mut Config)) -> Self {
        let fake = FakeGitHub::start().await;
        let stripe = match options.stripe {
            true => Some(FakeStripe::start().await),
            false => None,
        };
        let org = fake.add_org("acme", "acme");
        let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut config = Config {
            bind: SocketAddr::from(([127, 0, 0, 1], port)),
            base_domain: format!("localhost:{port}"),
            public_scheme: "http".into(),
            github_api: fake.url.parse().unwrap(),
            github_web: fake.url.parse().unwrap(),
            reader_client_id: privatecrates_testkit::READER_CLIENT_ID.into(),
            reader_client_secret: privatecrates_testkit::READER_CLIENT_SECRET.into(),
            reader_app_slug: "privatecrates-reader".into(),
            storage_app_slug: "privatecrates-storage".into(),
            reader_app: AppConfig {
                id: READER_APP_ID,
                key: SigningKey::Pem(privatecrates_testkit::app_private_key().as_bytes().to_vec()),
            },
            storage_app: AppConfig {
                id: STORAGE_APP_ID,
                key: SigningKey::Pem(privatecrates_testkit::app_private_key().as_bytes().to_vec()),
            },
            registry_token_key: SigningKey::Pem(
                privatecrates_testkit::kms::registry_token_private_key().into_bytes(),
            ),
            webhook_secrets: vec![
                READER_WEBHOOK_SECRET.to_vec(),
                STORAGE_WEBHOOK_SECRET.to_vec(),
            ],
            session_key: SessionKey::Secret(b"another test secret, long enough for a key".to_vec()),
            website_dir: options.website_dir,
            preview: options.preview,
            new_registries_paused: options.new_registries_paused,
            // The durable records are kept in memory.
            database_url: None,
            stripe: stripe.as_ref().map(|s| StripeConfig {
                api: s.url.parse().unwrap(),
                secret_key: privatecrates_testkit::stripe::SECRET_KEY.into(),
                webhook_secret: privatecrates_testkit::stripe::WEBHOOK_SECRET.into(),
                price_id: privatecrates_testkit::stripe::PRICE_ID.into(),
                mode: StripeMode::Test,
            }),
            free_member_limit: 5,
            trial_days: 90,
            oidc_issuer: fake.oidc_issuer(),
            oidc_jwks_url: fake.oidc_jwks_url().parse().unwrap(),
            crates_io_api: fake.url.parse().unwrap(),
            max_crate_bytes: 1024 * 1024,
            publish_rate_per_minute: 1000,
            permission_ttl: Duration::from_secs(300),
            new_tokens: NEW_TOKENS,
            new_tokens_per_organisation: NEW_TOKENS_PER_ORGANISATION,
            tenant_refresh: Duration::from_secs(600),
            storage_refresh: Duration::from_secs(60),
            first_discovery_wait: config::FIRST_DISCOVERY_WAIT,
            discovery_interval: Duration::ZERO,
            demand_wait: config::DEMAND_WAIT,
            commit: None,
        };
        prepare(&fake, &mut config);
        let state = Arc::new(AppState::new(config).await.unwrap());
        spawn_discovery(state.clone());
        let app = router(state.clone());
        tokio::spawn(privatecrates_server::serve::serve(
            listener,
            app,
            privatecrates_server::serve::Limits::DEFAULT,
        ));
        let local = SocketAddr::from(([127, 0, 0, 1], port));
        let client = reqwest::Client::builder()
            .resolve("localhost", local)
            .resolve("www.localhost", local)
            .resolve("acme.localhost", local)
            .resolve("other.localhost", local)
            .resolve("api.localhost", local)
            .resolve("globex.localhost", local)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        Self {
            fake,
            stripe,
            org,
            state,
            port,
            client,
        }
    }

    /// Records that an admin of `acme` accepted the current terms, as setting its registry up does today: the
    /// harness's `acme` is set up without them, as a registry from before the terms was.
    pub async fn accept_terms(&self) {
        let statement = records::statement(TERMS_VERSION, &self.org.login);
        let acceptance = Acceptance {
            org_id: self.org.id,
            org_login: &self.org.login,
            user_id: 1,
            user_login: "alice",
            version: TERMS_VERSION,
            via: Via::Website,
            statement: &statement,
        };
        self.state.terms.accept(&acceptance).await.unwrap();
    }

    pub fn base(&self) -> String {
        format!("http://acme.localhost:{}", self.port)
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base())
    }

    /// The index URL clients configure for the registry.
    pub fn index(&self) -> String {
        privatecrates_common::audience::index_url(&self.base())
    }

    /// The website's URL, on the apex host.
    pub fn apex(&self, path: &str) -> String {
        format!("http://localhost:{}{path}", self.port)
    }

    /// Signs in on the website as the user holding `token`, as a browser would, and returns the session cookie
    /// (`__Host-pc_session=…`).
    pub async fn sign_in(&self, token: &str) -> String {
        let response = self
            .client
            .get(self.apex("/auth/github/login?return_to=/account%3Forg%3Dacme"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 302);
        let location =
            reqwest::Url::parse(response.headers()["location"].to_str().unwrap()).unwrap();
        let state = location
            .query_pairs()
            .find(|(k, _)| k == "state")
            .unwrap()
            .1
            .into_owned();
        let sign_in = cookie(&response, "__Host-pc_sign_in").unwrap();
        let code = self.fake.web_flow_code(token);
        let response = self
            .client
            .get(self.apex("/auth/github/callback"))
            .query(&[("code", code.as_str()), ("state", state.as_str())])
            .header("Cookie", sign_in)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 302, "{}", response.text().await.unwrap());
        assert_eq!(response.headers()["location"], "/account?org=acme");
        cookie(&response, "__Host-pc_session").unwrap()
    }

    /// A request to the account API, from the website: JSON, with the website's `Origin`.
    pub fn api_post(&self, path: &str, session: &str) -> reqwest::RequestBuilder {
        self.client
            .post(self.apex(path))
            .header("Cookie", session)
            .header("Origin", self.apex(""))
            .header("Content-Type", "application/json")
    }

    pub async fn api_get(&self, path: &str, session: &str) -> reqwest::Response {
        self.client
            .get(self.apex(path))
            .header("Cookie", session)
            .send()
            .await
            .unwrap()
    }

    pub async fn get(&self, path: &str, token: Option<&str>) -> reqwest::Response {
        let mut request = self.client.get(self.url(path));
        if let Some(token) = token {
            request = request.header("Authorization", token);
        }
        request.send().await.unwrap()
    }

    /// Adds a crate repository in the organisation.
    pub fn repo(&self, name: &str) -> u64 {
        self.fake.add_repo(&self.org, name)
    }

    /// A bound OIDC token for publishing `krate` from `workflow` in `repo`.
    pub fn publish_token(&self, repo: &str, repo_id: u64, workflow: &str, krate: &Crate) -> String {
        let claims = self.fake.actions_claims(&self.org, repo, repo_id, workflow);
        self.fake.oidc_token(
            &audience::publish(&self.base(), &krate.name, &krate.version, &krate.cksum()),
            &claims,
        )
    }

    pub async fn publish(&self, krate: &Crate, token: &str) -> reqwest::Response {
        self.client
            .put(self.url("/api/v1/crates/new"))
            .header("Authorization", token)
            .body(krate.body())
            .send()
            .await
            .unwrap()
    }

    /// Publishes from CI with provenance, asserting success.
    pub async fn publish_from_ci(&self, repo: &str, repo_id: u64, krate: &Crate) {
        let token = self.publish_token(repo, repo_id, "release.yml", krate);
        let response = self.publish(krate, &token).await;
        let status = response.status();
        let body = response.text().await.unwrap();
        assert_eq!(status, 200, "publish failed: {body}");
    }

    /// Exchanges an Actions OIDC token with these claims for a registry token.
    pub async fn exchange(&self, claims: &Value) -> reqwest::Response {
        let oidc = self.fake.oidc_token(&audience::read(&self.base()), claims);
        self.client
            .post(self.url("/api/v1/oidc/exchange"))
            .header("Authorization", format!("Bearer {oidc}"))
            .send()
            .await
            .unwrap()
    }

    /// Delivers a GitHub webhook to the website's host, signed with `secret`.
    pub async fn github_webhook(
        &self,
        secret: &[u8],
        event: &str,
        delivery: &str,
        payload: &Value,
    ) -> reqwest::Response {
        let body = serde_json::to_vec(payload).unwrap();
        let signature = privatecrates_testkit::github_webhook_signature(secret, &body);
        self.client
            .post(self.apex("/webhooks/github"))
            .header("X-GitHub-Event", event)
            .header("X-GitHub-Delivery", delivery)
            .header("X-Hub-Signature-256", signature)
            .header("Content-Type", "application/json")
            .body(body)
            .send()
            .await
            .unwrap()
    }

    /// Delivers the reader App's webhook `event` about `org`, shaped as GitHub sends it when the account changes: an
    /// App installed or given other repositories, a collaborator added to its storage repository, a member or team
    /// changed. `delivery` is new to the server.
    pub async fn account_webhook(&self, org: &Org, event: &str, delivery: &str) {
        let account = json!({ "login": org.login, "id": org.id });
        let installation = org.reader_installation;
        let payload = match event {
            "installation" | "installation_repositories" => json!({
                "action": "added",
                "installation": { "id": installation, "account": account },
            }),
            "member" | "repository" => json!({
                "action": "added",
                "installation": { "id": installation },
                "repository": { "id": org.storage_repo, "owner": account },
            }),
            "organization" | "membership" | "team" => json!({
                "action": "added",
                "installation": { "id": installation },
                "organization": account,
            }),
            _ => panic!("no account webhook of event `{event}`"),
        };
        let response = self
            .github_webhook(READER_WEBHOOK_SECRET, event, delivery, &payload)
            .await;
        assert_eq!(response.status(), 204, "{event}");
    }

    /// Makes the server re-read the storage repository, as the periodic refresh or a webhook would.
    pub async fn refresh(&self) {
        self.state.refresh_storage().await;
    }
}

/// A crate to publish: metadata plus a `.crate` built to match.
#[derive(Clone)]
pub struct Crate {
    pub name: String,
    pub version: String,
    pub repository: Option<String>,
    pub deps: Vec<Value>,
    /// The `[dependencies]` lines of the `.crate`'s `Cargo.toml`, as `cargo package` writes `deps`.
    pub manifest_deps: Vec<String>,
    /// Extra files in the archive, to vary the bytes.
    pub extra: String,
    pub description: Option<String>,
    pub keywords: Vec<String>,
    /// `.cargo_vcs_info.json`, as `cargo package` writes it in a git checkout; `None` leaves it out.
    pub vcs: Option<String>,
    /// Bytes that are not a gzip tar archive at all.
    pub corrupt: bool,
    /// Archived without compression, so that the `.crate` is as large as `extra` makes it.
    pub stored: bool,
}

/// The commit test crates say they were packaged from.
pub const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

impl Crate {
    pub fn new(name: &str, version: &str, repository: &str) -> Self {
        Self {
            name: name.into(),
            version: version.into(),
            repository: Some(format!("https://github.com/{repository}")),
            deps: Vec::new(),
            manifest_deps: Vec::new(),
            extra: String::new(),
            description: None,
            keywords: Vec::new(),
            vcs: Some(format!(
                "{{\n  \"git\": {{\n    \"sha1\": \"{COMMIT}\"\n  }},\n  \"path_in_vcs\": \"\"\n}}"
            )),
            corrupt: false,
            stored: false,
        }
    }

    /// Archived without compression, as large as `extra` makes it.
    pub fn stored(mut self) -> Self {
        self.stored = true;
        self
    }

    /// Not a gzip tar archive.
    pub fn corrupt(mut self) -> Self {
        self.corrupt = true;
        self
    }

    /// Packaged from a checkout with uncommitted changes (`--allow-dirty`).
    pub fn dirty(mut self) -> Self {
        self.vcs = Some(format!(
            "{{\"git\":{{\"sha1\":\"{COMMIT}\",\"dirty\":true}},\"path_in_vcs\":\"\"}}"
        ));
        self
    }

    /// Packaged outside a git checkout.
    pub fn without_vcs(mut self) -> Self {
        self.vcs = None;
        self
    }

    pub fn described(mut self, description: &str, keywords: &[&str]) -> Self {
        self.description = Some(description.into());
        self.keywords = keywords.iter().map(|k| (*k).into()).collect();
        self
    }

    /// A dependency on `name` in `registry`'s index, or in `h`'s when `None`.
    pub fn dep(mut self, h: &Harness, name: &str, req: &str, registry: Option<&str>) -> Self {
        self.deps.push(json!({
            "name": name, "version_req": req, "features": [], "optional": false,
            "default_features": true, "target": null, "kind": "normal", "registry": registry,
        }));
        // The packaged manifest names crates.io by naming no registry.
        self.manifest_deps.push(match registry {
            Some("https://github.com/rust-lang/crates.io-index") => format!("{name} = {req:?}"),
            _ => format!(
                "{name} = {{ version = {req:?}, registry-index = {:?} }}",
                registry.map_or_else(|| h.index(), str::to_owned)
            ),
        });
        self
    }

    pub fn bytes(&self) -> Vec<u8> {
        if self.corrupt {
            return b"not a crate".to_vec();
        }
        let compression = match self.stored {
            true => flate2::Compression::none(),
            false => flate2::Compression::default(),
        };
        let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), compression));
        let prefix = format!("{}-{}", self.name, self.version);
        let mut manifest = format!(
            "[package]\nname = \"{}\"\nversion = \"{}\"\n",
            self.name, self.version
        );
        if let Some(description) = &self.description {
            manifest.push_str(&format!("description = {description:?}\n"));
        }
        if !self.keywords.is_empty() {
            manifest.push_str(&format!("keywords = {:?}\n", self.keywords));
        }
        if !self.manifest_deps.is_empty() {
            manifest.push_str("[dependencies]\n");
            for line in &self.manifest_deps {
                manifest.push_str(&format!("{line}\n"));
            }
        }
        let vcs = self
            .vcs
            .clone()
            .map(|info| (format!("{prefix}/.cargo_vcs_info.json"), info));
        for (path, content) in [
            (format!("{prefix}/Cargo.toml"), manifest),
            (format!("{prefix}/src/lib.rs"), self.extra.clone()),
        ]
        .into_iter()
        .chain(vcs)
        {
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o644);
            header.set_mtime(0);
            header.set_cksum();
            builder
                .append_data(&mut header, path, content.as_bytes())
                .unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap()
    }

    pub fn cksum(&self) -> String {
        sha256_hex(&self.bytes())
    }

    pub fn body(&self) -> Bytes {
        let meta = serde_json::to_vec(&json!({
            "name": self.name, "vers": self.version, "deps": self.deps, "features": {},
            "authors": [], "description": self.description, "documentation": null, "homepage": null,
            "readme": null, "readme_file": null, "keywords": self.keywords, "categories": [], "license": "MIT", "license_file": null,
            "repository": self.repository, "badges": {}, "links": null, "rust_version": null,
        }))
        .unwrap();
        let krate = self.bytes();
        let mut out = Vec::new();
        out.extend_from_slice(&(meta.len() as u32).to_le_bytes());
        out.extend_from_slice(&meta);
        out.extend_from_slice(&(krate.len() as u32).to_le_bytes());
        out.extend_from_slice(&krate);
        Bytes::from(out)
    }
}

/// The `name=value` part of a `Set-Cookie` header of the response.
pub fn cookie(response: &reqwest::Response, name: &str) -> Option<String> {
    response
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter_map(|v| v.split(';').next())
        .find(|v| v.starts_with(&format!("{name}=")))
        .map(str::to_owned)
}

pub async fn error_code(response: reqwest::Response) -> String {
    let body: Value = response.json().await.unwrap();
    body["errors"][0]["code"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

pub async fn error_detail(response: reqwest::Response) -> String {
    let body: Value = response.json().await.unwrap();
    body["errors"][0]["detail"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

/// One of the open-source client tools (`cargo-privatecrates`, `cargo-credential-privatecrates`), built from the
/// root workspace, which needs no private registry, once per test run. They live in another workspace from the
/// server, so the full-system tests here build them rather than depending on them.
pub fn client_binary(name: &str) -> PathBuf {
    static BUILT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    let dir = BUILT.get_or_init(|| {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let status = std::process::Command::new(env!("CARGO"))
            .args([
                "build",
                "--locked",
                "-p",
                "cargo-privatecrates",
                "-p",
                "cargo-credential-privatecrates",
            ])
            .current_dir(&root)
            .status()
            .expect("cargo runs");
        assert!(status.success(), "building the client tools failed");
        let target =
            std::env::var_os("CARGO_TARGET_DIR").map_or_else(|| root.join("target"), PathBuf::from);
        target.join("debug")
    });
    dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
}
