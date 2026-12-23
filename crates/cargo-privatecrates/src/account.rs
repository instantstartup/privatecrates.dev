//! Signing in, and setting an organisation's registry up through the account API (docs/website-api.md), with the
//! reader App user token from the device flow as a bearer token.

use privatecrates_auth::{device, store::Store};
use reqwest::blocking::{Client, RequestBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{error::Error, target::Domain};

#[derive(Serialize)]
pub struct Login {
    pub apex: String,
    /// The GitHub login signed in as.
    pub user: Option<String>,
}

/// Runs the device flow for the deployment's reader App and stores the token where the credential provider keeps
/// its own.
pub fn login(domain: &Domain) -> Result<Login, Error> {
    let apex = domain.apex();
    let http = crate::target::http(&apex)?;
    let stored = device::sign_in(&http, &apex, &Store::open()?)?;
    signed_in(http, apex, stored)
}

/// A sign-in started with `login --no-wait`: what the person opens and enters. The device code stays in the
/// pending file.
#[derive(Serialize)]
pub struct StartedLogin {
    pub apex: String,
    pub verification_uri: String,
    pub user_code: String,
    /// How long the code stays valid.
    pub expires_in_seconds: i64,
    /// The command that finishes it.
    pub next: String,
}

/// Where a started sign-in waits for `login --finish`, by domain. Written only by this user (mode 0600 on Unix).
fn pending_path() -> Result<std::path::PathBuf, Error> {
    Ok(privatecrates_auth::store::config_dir()?.join("pending-login.json"))
}

fn read_pending() -> Result<std::collections::BTreeMap<String, device::Started>, Error> {
    let path = pending_path()?;
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(serde_json::from_str(&text).unwrap_or_default()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Default::default()),
        Err(e) => Err(Error::io("read", path)(e)),
    }
}

fn write_pending(
    pending: &std::collections::BTreeMap<String, device::Started>,
) -> Result<(), Error> {
    let path = pending_path()?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(Error::io("create", dir.to_owned()))?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options
        .open(&path)
        .map_err(Error::io("write", path.clone()))?;
    // The mode above applies only to a new file: tighten one left behind too.
    #[cfg(unix)]
    file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))
        .map_err(Error::io("write", path.clone()))?;
    std::io::Write::write_all(
        &mut file,
        serde_json::to_string(pending)
            .expect("serialisable")
            .as_bytes(),
    )
    .map_err(Error::io("write", path))
}

/// Starts signing in and returns at once: `login --no-wait`.
pub fn start_login(domain: &Domain) -> Result<StartedLogin, Error> {
    let apex = domain.apex();
    let http = crate::target::http(&apex)?;
    let started = device::start(&http, &apex)?;
    let mut pending = read_pending()?;
    pending.insert(apex.clone(), started.clone());
    write_pending(&pending)?;
    Ok(StartedLogin {
        verification_uri: started.verification_uri,
        user_code: started.user_code,
        expires_in_seconds: (started.expires_at - privatecrates_auth::now()).max(0),
        next: format!("cargo privatecrates login --finish{}", domain.flag()),
        apex,
    })
}

/// Finishes a sign-in `login --no-wait` started: `login --finish`.
pub fn finish_login(domain: &Domain) -> Result<Login, Error> {
    let apex = domain.apex();
    let mut pending = read_pending()?;
    let started = pending.remove(&apex).ok_or_else(|| {
        Error::Invalid(format!(
            "no sign-in to {apex} is waiting; start one with: cargo privatecrates login --no-wait{}",
            domain.flag()
        ))
    })?;
    write_pending(&pending)?;
    let http = crate::target::http(&apex)?;
    let stored = device::finish(&http, &apex, &Store::open()?, &started)?;
    signed_in(http, apex, stored)
}

fn signed_in(
    http: Client,
    apex: String,
    stored: privatecrates_auth::store::Stored,
) -> Result<Login, Error> {
    let api = Api {
        http,
        apex: apex.clone(),
        token: stored.access_token,
    };
    let session = api.get("/api/session")?;
    Ok(Login {
        user: session["user"]["login"].as_str().map(str::to_owned),
        apex,
    })
}

#[derive(Serialize)]
pub struct Logout {
    pub apex: String,
}

pub fn logout(domain: &Domain) -> Result<Logout, Error> {
    let apex = domain.apex();
    Store::open()?.delete(&apex)?;
    Ok(Logout { apex })
}

/// The account API, as the signed-in user.
struct Api {
    http: Client,
    apex: String,
    token: String,
}

impl Api {
    /// With the stored token, refreshed if it has expired. Never starts a sign-in: that is `login`'s job.
    fn signed_in(domain: &Domain) -> Result<Self, Error> {
        let apex = domain.apex();
        let http = crate::target::http(&apex)?;
        let stored =
            device::current(&http, &apex, &Store::open()?)?.ok_or_else(|| Error::NotSignedIn {
                apex: apex.clone(),
                domain_flag: domain.flag(),
            })?;
        Ok(Self {
            http,
            apex,
            token: stored.access_token,
        })
    }

    fn get(&self, path: &str) -> Result<Value, Error> {
        self.send(path, self.http.get(format!("{}{path}", self.apex)))
    }

    fn post(&self, path: &str, body: &Value) -> Result<Value, Error> {
        self.send(
            path,
            self.http.post(format!("{}{path}", self.apex)).json(body),
        )
    }

    fn send(&self, path: &str, request: RequestBuilder) -> Result<Value, Error> {
        let url = format!("{}{path}", self.apex);
        let response =
            request
                .bearer_auth(&self.token)
                .send()
                .map_err(|error| Error::Unreachable {
                    url: url.clone(),
                    error,
                })?;
        let status = response.status();
        let body: Value = response.json().unwrap_or(Value::Null);
        if status.is_success() {
            return Ok(body);
        }
        let error = &body["errors"][0];
        Err(Error::Api {
            url,
            status: status.as_u16(),
            code: error["code"].as_str().map(str::to_owned),
            detail: error["detail"]
                .as_str()
                .unwrap_or_else(|| status.canonical_reason().unwrap_or("error"))
                .to_owned(),
        })
    }
}

pub struct SetupOptions<'a> {
    pub org: &'a str,
    pub slug: Option<&'a str>,
    /// The version of the terms the admin accepts, as they pass it: never filled in by the CLI.
    pub accept_terms: Option<&'a str>,
    /// The default for every repository: may developers publish from their own machines?
    pub allow_manual_publish: bool,
    pub start_trial: bool,
    /// Required to start the trial.
    pub billing_email: Option<&'a str>,
}

/// The onboarding document (`GET /api/orgs/{org}/onboarding`), with what was done and how to do the rest.
#[derive(Serialize)]
pub struct Setup {
    pub apex: String,
    pub org: Org,
    pub steps: Vec<Step>,
    pub suggested_slug: String,
    /// The registry, once its name is saved.
    pub registry_url: Option<String>,
    /// The terms an admin accepts on behalf of the organisation, and whether one has.
    pub terms: Terms,
    /// What this run did: `terms`, `settings` and `trial`.
    pub performed: Vec<&'static str>,
    /// What the admin should know that no step says, such as the terms waiting to be accepted.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// What `--create-storage` would run.
    #[serde(skip)]
    pub storage: StorageRun,
    #[serde(skip)]
    domain_flag: String,
}

/// The `gh` calls still needed to create the storage repository and turn on its immutable releases, run with the
/// admin's own login by [`create_storage`].
pub struct StorageRun {
    repository: String,
    seen: Seen,
    commands: Vec<Vec<String>>,
    /// The storage repository step's link, for doing it in the browser instead.
    on_github: Option<String>,
}

impl StorageRun {
    /// The calls as a person types them.
    pub fn lines(&self) -> Vec<String> {
        self.commands.iter().map(|args| gh_line(args)).collect()
    }
}

/// The current terms, as the account API reports them.
#[derive(Serialize, Deserialize)]
pub struct Terms {
    pub version: String,
    pub url: String,
    pub accepted: bool,
}

#[derive(Serialize, Deserialize)]
pub struct Org {
    pub id: u64,
    pub login: String,
}

/// A step as the account API returns it, plus how to act on it.
#[derive(Serialize, Deserialize)]
pub struct Step {
    pub id: String,
    pub status: String,
    /// Something set up wrongly that the admin must change, shown above `detail`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action_url: Option<String>,
    /// Whether GitHub requires a person for it (there is no API to install an App).
    #[serde(default)]
    pub needs_person: bool,
    /// Commands that do it, with the admin's own `gh` login or this CLI.
    #[serde(default)]
    pub commands: Vec<String>,
}

impl Step {
    pub fn done(&self) -> bool {
        self.status == "done"
    }

    /// Whether the step holds nothing back: done, or `unchecked`, one PrivateCrates cannot check, which the admin
    /// does without being told it is done.
    pub fn complete(&self) -> bool {
        self.done() || self.status == "unchecked"
    }

    pub fn title(&self) -> &str {
        match self.id.as_str() {
            "reader_app" => "Install the reader App",
            "storage_repo" => "Create the storage repository",
            "storage_app" => "Install the storage App on the storage repository",
            "immutable_releases" => "Turn on immutable releases in the storage repository",
            "settings" => "Choose the registry name",
            "plan" => "Plan",
            other => other,
        }
    }
}

#[derive(Deserialize)]
struct Onboarding {
    org: Org,
    steps: Vec<Step>,
    suggested_slug: String,
    terms: Terms,
    /// Names the storage repository once the registry exists.
    #[serde(default)]
    verifier: Option<Value>,
}

impl Onboarding {
    fn parse(api: &Api, path: &str, doc: Value) -> Result<Self, Error> {
        serde_json::from_value(doc).map_err(|e| Error::Api {
            url: format!("{}{path}/onboarding", api.apex),
            status: 200,
            code: None,
            detail: format!("unexpected onboarding document: {e}"),
        })
    }

    /// Whether the step `id` is done.
    fn done(&self, id: &str) -> bool {
        self.steps.iter().any(|s| s.id == id && s.done())
    }
}

/// The storage repository's conventional name, as the onboarding document suggests.
const STORAGE_REPO: &str = "crates-store";

/// The storage repository's description, as the onboarding document's link to create it fills it in.
const STORAGE_DESCRIPTION: &str = "PrivateCrates registry storage: the index and crate releases";

/// The `gh` calls, each as its arguments, that create the storage repository and turn on its immutable releases with
/// the admin's own login: only those still needed. `immutable` is `None` when it could not be checked. Where `gh` could
/// not say whether the repository exists, they are all of them, as a person starting from nothing types them.
fn storage_commands(repository: &str, seen: &Seen, immutable: Option<bool>) -> Vec<Vec<String>> {
    let create = [
        "repo",
        "create",
        repository,
        "--private",
        "--description",
        STORAGE_DESCRIPTION,
    ]
    .map(str::to_owned)
    .to_vec();
    match (seen, immutable) {
        (Seen::Exists, Some(true)) => Vec::new(),
        (Seen::Exists, _) => vec![protect_command(repository)],
        _ => vec![create, protect_command(repository)],
    }
}

/// The `gh` call that turns on the repository's immutable releases.
fn protect_command(repository: &str) -> Vec<String> {
    [
        "api",
        "-X",
        "PUT",
        &format!("repos/{repository}/immutable-releases"),
    ]
    .map(str::to_owned)
    .to_vec()
}

/// What the admin's own `gh` login sees of the storage repository.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Seen {
    Exists,
    Missing,
    /// `gh` is not installed.
    NoGh,
    /// `gh` failed another way (not signed in, say), with this error output.
    Unknown(String),
}

/// Whether the repository exists, asked with the admin's `gh` login.
fn storage_seen(repository: &str) -> Seen {
    let output = std::process::Command::new(gh_program())
        .args(["api", "--include", &format!("repos/{repository}")])
        .stdin(std::process::Stdio::null())
        .output();
    match output {
        Ok(output) => seen_from(output.status.success(), &output.stdout, &output.stderr),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Seen::NoGh,
        Err(e) => Seen::Unknown(e.to_string()),
    }
}

/// What `gh api --include repos/{repository}` answered: missing only on a 404, whose status line `--include` puts first
/// (`HTTP/2.0 404 Not Found`); any other failure cannot say.
fn seen_from(success: bool, stdout: &[u8], stderr: &[u8]) -> Seen {
    if success {
        return Seen::Exists;
    }
    let status_line = stdout
        .split(|&b| b == b'\n')
        .next()
        .map(String::from_utf8_lossy);
    match status_line
        .as_deref()
        .and_then(|line| line.split_whitespace().nth(1))
    {
        Some("404") => Seen::Missing,
        _ => Seen::Unknown(String::from_utf8_lossy(stderr).trim().to_owned()),
    }
}

/// A `gh` call as a person types it in a shell.
fn gh_line(args: &[String]) -> String {
    let mut line = String::from("gh");
    for arg in args {
        if arg.contains(' ') {
            line.push_str(&format!(" \"{arg}\""));
        } else {
            line.push(' ');
            line.push_str(arg);
        }
    }
    line
}

pub fn setup(domain: &Domain, options: &SetupOptions<'_>) -> Result<Setup, Error> {
    let api = Api::signed_in(domain)?;
    let path = format!("/api/orgs/{}", options.org);
    let mut onboarding = api.get(&format!("{path}/onboarding"))?;
    let mut performed = Vec::new();
    let step_done = |doc: &Value, id: &str| {
        doc["steps"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|s| s["id"] == id && s["status"] == "done")
    };
    let accepted = |doc: &Value| doc["terms"]["accepted"] == true;
    if let Some(slug) = options.slug {
        if step_done(&onboarding, "settings") {
            let current = onboarding["suggested_slug"].as_str().unwrap_or_default();
            if current != slug {
                return Err(Error::Invalid(format!(
                    "{}'s registry is already named {current}; run the command with `--slug {current}`, or rename \
                     the registry by a pull request to privatecrates.toml in the storage repository",
                    options.org
                )));
            }
        } else {
            // Only the person passes the version, having read the terms.
            let Some(version) = options.accept_terms else {
                return Err(Error::TermsRequired {
                    org: options.org.to_owned(),
                    version: onboarding["terms"]["version"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                    url: onboarding["terms"]["url"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                });
            };
            onboarding = api.post(
                &format!("{path}/settings"),
                &json!({
                    "slug": slug,
                    "accept_terms": version,
                    "allow_manual_publish": options.allow_manual_publish,
                }),
            )?;
            performed.push("settings");
        }
    }
    // A registry set up before the terms, or before their current version. Accepting them starts a trial held back
    // without them, so the billing email goes with them.
    if let Some(version) = options.accept_terms
        && step_done(&onboarding, "settings")
        && !accepted(&onboarding)
    {
        let trial = trial_email(options)?;
        let plan_done = step_done(&onboarding, "plan");
        let mut body = json!({ "accept_terms": version });
        if let Some(email) = trial {
            body["billing_email"] = json!(email);
        }
        onboarding = api.post(&format!("{path}/terms"), &body)?;
        performed.push("terms");
        if trial.is_some() && !plan_done && step_done(&onboarding, "plan") {
            performed.push("trial");
        }
    }
    if let Some(email) = trial_email(options)?
        && !step_done(&onboarding, "plan")
    {
        onboarding = api.post(&format!("{path}/trial"), &json!({ "billing_email": email }))?;
        performed.push("trial");
    }
    let onboarding = Onboarding::parse(&api, &path, onboarding)?;
    // Our Apps cannot read this setting (it needs administration rights), so check it with the admin's own login.
    let repository = onboarding
        .verifier
        .as_ref()
        .and_then(|v| v["repository"].as_str())
        .map_or_else(
            || format!("{}/{STORAGE_REPO}", onboarding.org.login),
            str::to_owned,
        );
    // Our Apps may not see a repository that exists (not installed yet, or installed on other repositories), so the
    // admin's own login says whether it does.
    let seen = storage_seen(&repository);
    let immutable = immutable_answer(&onboarding, &seen, || immutable_releases(&repository));
    Ok(describe(
        domain,
        onboarding,
        performed,
        &repository,
        seen,
        immutable,
    ))
}

/// The billing email `--start-trial` needs, where Stripe sends the reminder before the trial ends; `None` without
/// `--start-trial`.
fn trial_email<'a>(options: &SetupOptions<'a>) -> Result<Option<&'a str>, Error> {
    if !options.start_trial {
        return Ok(None);
    }
    options.billing_email.map(Some).ok_or_else(|| {
        Error::Invalid(
            "--start-trial needs --billing-email <EMAIL>, where Stripe sends the reminder before the trial ends; \
             run the command again with it"
                .into(),
        )
    })
}

/// The `gh` to run: `PRIVATECRATES_GH`, for tests, or `gh` from the PATH.
fn gh_program() -> std::ffi::OsString {
    std::env::var_os("PRIVATECRATES_GH").unwrap_or_else(|| "gh".into())
}

/// Whether the repository has immutable releases on, asked with the admin's `gh` login; `None` if `gh` could not say.
fn immutable_releases(repository: &str) -> Option<bool> {
    let output = std::process::Command::new(gh_program())
        .args([
            "api",
            &format!("repos/{repository}/immutable-releases"),
            "--jq",
            ".enabled",
        ])
        .output()
        .ok()?;
    match String::from_utf8_lossy(&output.stdout).trim() {
        "true" if output.status.success() => Some(true),
        "false" if output.status.success() => Some(false),
        _ => None,
    }
}

/// An organisation's acceptance of the terms, and what `terms` did.
#[derive(Serialize)]
pub struct TermsReport {
    pub apex: String,
    pub org: Org,
    pub terms: Terms,
    /// Whether this run accepted them.
    pub performed: bool,
    #[serde(skip)]
    domain_flag: String,
}

/// Shows whether the organisation has accepted the current terms, and accepts them with the version the admin
/// passes.
pub fn terms(domain: &Domain, org: &str, accept: Option<&str>) -> Result<TermsReport, Error> {
    let api = Api::signed_in(domain)?;
    let path = format!("/api/orgs/{org}");
    let doc = match accept {
        Some(version) => api.post(
            &format!("{path}/terms"),
            &json!({ "accept_terms": version }),
        )?,
        None => api.get(&format!("{path}/onboarding"))?,
    };
    let onboarding = Onboarding::parse(&api, &path, doc)?;
    Ok(TermsReport {
        apex: api.apex,
        org: onboarding.org,
        terms: onboarding.terms,
        performed: accept.is_some(),
        domain_flag: domain.flag(),
    })
}

impl std::fmt::Display for TermsReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Terms {
            version,
            url,
            accepted,
        } = &self.terms;
        let org = &self.org.login;
        match (accepted, self.performed) {
            (true, true) => write!(
                f,
                "Accepted the PrivateCrates terms ({version}) on behalf of {org}: {url}"
            ),
            (true, false) => write!(
                f,
                "{org} has accepted the PrivateCrates terms ({version}): {url}"
            ),
            (false, _) => write!(
                f,
                "{org} has not accepted the PrivateCrates terms ({version}) yet. An admin of {org} reads them at \
                 {url}, then runs:\n  cargo privatecrates terms {org} --accept {version}{}",
                self.domain_flag
            ),
        }
    }
}

/// Whether the storage repository has immutable releases on: `None` when that is unknown. `gh` (`probe`) is asked
/// whenever the admin's login sees the repository, since an admin can turn the setting off after a publish. Where gh
/// cannot say, the server's step stands: done once a publish has succeeded, which proved the setting on then.
fn immutable_answer(
    onboarding: &Onboarding,
    seen: &Seen,
    probe: impl FnOnce() -> Option<bool>,
) -> Option<bool> {
    let gh = match seen {
        Seen::Exists => probe(),
        Seen::Missing | Seen::NoGh | Seen::Unknown(_) => None,
    };
    gh.or_else(|| onboarding.done("immutable_releases").then_some(true))
}

/// Adds to each step what a person or an agent does about it. `seen` is what the admin's `gh` login sees of
/// `repository`, the storage repository, and `immutable` whether it has immutable releases on: `None` when it is
/// missing or could not be checked.
fn describe(
    domain: &Domain,
    onboarding: Onboarding,
    performed: Vec<&'static str>,
    repository: &str,
    seen: Seen,
    immutable: Option<bool>,
) -> Setup {
    let org = &onboarding.org.login;
    let cli = |args: String| format!("cargo privatecrates {args}{}", domain.flag());
    let storage_app_done = onboarding.done("storage_app");
    let storage_repo_done = onboarding.done("storage_repo");
    // GitHub answers 404 for a private repository the caller cannot read, so where our Apps see the repository a 404
    // says only that this gh login cannot.
    let seen = match seen {
        Seen::Missing if storage_repo_done => Seen::Unknown(format!(
            "GitHub answered 404 Not Found to your gh login, yet {repository} exists: gh may be signed in as an \
             account that cannot read it, or with a token without the `repo` scope"
        )),
        seen => seen,
    };
    // What gh says of immutable releases, where it can speak of the storage repository: `Some(None)` where it cannot
    // say but our Apps see the repository.
    let gh_immutable = match (&seen, immutable) {
        (Seen::Exists, immutable) => Some(immutable),
        (Seen::NoGh | Seen::Unknown(_), _) if storage_repo_done => Some(None),
        _ => None,
    };
    let storage = StorageRun {
        repository: repository.to_owned(),
        commands: storage_commands(repository, &seen, immutable),
        seen,
        on_github: onboarding
            .steps
            .iter()
            .find(|s| s.id == "storage_repo")
            .and_then(|s| s.action_url.clone()),
    };
    let storage_lines = storage.lines();
    let settings_done = onboarding.done("settings");
    let steps: Vec<Step> = onboarding
        .steps
        .into_iter()
        .map(|mut step| {
            let todo = step.status == "todo";
            match step.id.as_str() {
                "reader_app" | "storage_app" => step.needs_person = !step.done(),
                // Our Apps cannot create repositories or turn immutable releases on (that needs administration
                // rights), so the admin does it with their own login.
                "storage_repo" if todo || (step.done() && !storage_app_done) => {
                    step.commands.clone_from(&storage_lines);
                }
                // Our Apps cannot read the setting, so the server's step is `unchecked` until a publish succeeds and
                // done from then on; the admin's own gh login says whether it is on now.
                "immutable_releases" => match gh_immutable {
                    Some(Some(true)) => {
                        step.status = "done".into();
                        step.detail = None;
                    }
                    Some(Some(false)) => {
                        step.detail = Some(if step.done() {
                            format!(
                                "{repository} has immutable releases off now, so the registry will refuse the next \
                                 publish until an admin turns them back on with their own gh login."
                            )
                        } else {
                            format!(
                                "{repository} has immutable releases off, so the registry refuses to publish. An \
                                 admin turns them on with their own gh login."
                            )
                        });
                        step.status = "todo".into();
                        step.commands.clone_from(&storage_lines);
                    }
                    Some(None) if !step.done() => {
                        step.commands = vec![
                            format!("gh api repos/{repository}/immutable-releases"),
                            gh_line(&protect_command(repository)),
                        ];
                    }
                    Some(None) | None => {}
                },
                "settings" if todo => {
                    step.commands = vec![cli(format!(
                        "setup {org} --slug {} --accept-terms {}",
                        onboarding.suggested_slug, onboarding.terms.version
                    ))];
                }
                // Billing needs the terms, and accepting them starts the trial: both in one command.
                "plan" if todo && !onboarding.terms.accepted => {
                    step.commands = vec![cli(format!(
                        "setup {org} --accept-terms {} --start-trial --billing-email <EMAIL>",
                        onboarding.terms.version
                    ))];
                }
                "plan" if todo => {
                    step.commands = vec![cli(format!(
                        "setup {org} --start-trial --billing-email <EMAIL>"
                    ))];
                }
                _ => {}
            }
            step
        })
        .collect();
    let mut notes = Vec::new();
    if settings_done && !onboarding.terms.accepted {
        notes.push(format!(
            "{org} has not accepted the current terms ({}). {} {}",
            onboarding.terms.version,
            terms_pending(&onboarding.terms, plan_needs_action(&steps)),
            cli(format!("terms {org} --accept {}", onboarding.terms.version))
        ));
    }
    Setup {
        notes,
        apex: domain.apex(),
        registry_url: settings_done.then(|| domain.registry(&onboarding.suggested_slug)),
        org: onboarding.org,
        steps,
        suggested_slug: onboarding.suggested_slug,
        terms: onboarding.terms,
        domain_flag: domain.flag(),
        performed,
        storage,
    }
}

/// Whether the plan step asks an admin to act. A plan step to do says nothing of what the registry can still do: it
/// may be working (billing off), reading only, or stopped.
fn plan_needs_action(steps: &[Step]) -> bool {
    steps.iter().any(|s| s.id == "plan" && !s.done())
}

/// What to tell an admin whose organisation has a registry but has not accepted the current terms, after whatever
/// says so, ending where the command that accepts them follows.
fn terms_pending(terms: &Terms, plan_needs_action: bool) -> String {
    let url = &terms.url;
    if plan_needs_action {
        format!(
            "Its plan needs an admin: see the Plan step. An admin reads the terms at {url}, then runs:"
        )
    } else {
        format!(
            "The registry keeps working, reads and publishing included; an admin reads them at {url}, then runs:"
        )
    }
}

impl std::fmt::Display for Setup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Terms {
            version,
            url,
            accepted,
        } = &self.terms;
        let org = &self.org.login;
        for action in &self.performed {
            match *action {
                "terms" => writeln!(
                    f,
                    "Accepted the PrivateCrates terms ({version}) on behalf of {org}."
                )?,
                "settings" => writeln!(
                    f,
                    "Accepted the PrivateCrates terms ({version}) on behalf of {org}, and saved the registry name \
                     {}.",
                    self.suggested_slug
                )?,
                _ => writeln!(f, "Started the free trial.")?,
            }
        }
        writeln!(
            f,
            "Setting up PrivateCrates for {} ({}):",
            self.org.login, self.apex
        )?;
        // A done plan step asks nothing of the admin, so it is not listed; `--json` keeps it, for agents. A failed
        // payment is shown on the account page, which holds the billing portal.
        for step in self.steps.iter().filter(|s| !(s.id == "plan" && s.done())) {
            let status = match step.status.as_str() {
                "todo" => "to do",
                "unchecked" => "can't check",
                other => other,
            };
            writeln!(f, "\n  [{status}] {}", step.title())?;
            if let Some(warning) = step.warning.as_ref().filter(|_| !step.done()) {
                writeln!(f, "    Warning: {warning}")?;
            }
            if let Some(detail) = &step.detail {
                writeln!(f, "    {detail}")?;
            }
            if step.needs_person {
                writeln!(
                    f,
                    "    A person must do this on GitHub, which has no API for it. Open:"
                )?;
                if let Some(url) = &step.action_url {
                    writeln!(f, "      {url}")?;
                }
                continue;
            }
            if !step.commands.is_empty() {
                let whose = if matches!(step.id.as_str(), "storage_repo" | "immutable_releases") {
                    " (with your own GitHub login)"
                } else {
                    ""
                };
                writeln!(f, "    Run{whose}:")?;
                for command in &step.commands {
                    writeln!(f, "      {command}")?;
                }
            }
            if let Some(url) = step.action_url.as_ref().filter(|_| !step.done()) {
                writeln!(f, "    Or open: {url}")?;
            }
        }
        match (accepted, &self.registry_url) {
            (true, _) => writeln!(f, "\n  Terms ({version}): accepted, {url}")?,
            (false, Some(_)) => writeln!(
                f,
                "\n  Terms ({version}): not accepted yet. {}\n      cargo privatecrates terms {org} --accept \
                 {version}{}",
                terms_pending(&self.terms, plan_needs_action(&self.steps)),
                self.domain_flag
            )?,
            (false, None) => writeln!(
                f,
                "\n  Terms ({version}): {url}\n    An admin reads them before choosing the registry name: \
                 --accept-terms accepts them on behalf of {org}."
            )?,
        }
        match &self.registry_url {
            Some(url) if self.steps.iter().all(Step::complete) => {
                write!(f, "\nThe registry is live: {url}")
            }
            Some(url) => write!(f, "\nRegistry: {url}"),
            None => write!(f, "\nSuggested registry name: {}", self.suggested_slug),
        }
    }
}

/// The verifier workflow for an organisation's registry (`GET /api/orgs/{org}/onboarding`'s `verifier`).
#[derive(Serialize, Deserialize)]
pub struct Verifier {
    pub installed: bool,
    pub repository: String,
    pub path: String,
    pub add_url: String,
    pub workflow: String,
}

/// Where the organisation's verifier stands, before anything is added.
pub fn verifier(domain: &Domain, org: &str) -> Result<Verifier, Error> {
    let api = Api::signed_in(domain)?;
    let doc = api.get(&format!("/api/orgs/{org}/onboarding"))?;
    let mut verifier = serde_json::from_value::<Option<Verifier>>(doc["verifier"].clone())
        .ok()
        .flatten()
        .ok_or_else(|| {
            Error::Invalid(format!(
                "{org} has no registry yet; finish `cargo privatecrates setup {org}` first"
            ))
        })?;
    // What is committed with the admin's own gh login is decided here, never by the server: the workflow is built
    // from this CLI's own copy, at its fixed path, and only into a repository of the organisation asked for.
    let slug = doc["suggested_slug"].as_str().unwrap_or_default();
    if !privatecrates_common::slug_is_valid(slug) {
        return Err(Error::ServerAnswer {
            detail: format!("the registry name `{slug}` from the server is not valid"),
        });
    }
    if !repository_in(&verifier.repository, org) {
        return Err(Error::ServerAnswer {
            detail: format!(
                "the server named `{}` as the storage repository, which is not a repository of {org}",
                verifier.repository
            ),
        });
    }
    verifier.workflow = privatecrates_common::verifier::workflow(&domain.registry(slug));
    verifier.path = privatecrates_common::verifier::WORKFLOW_PATH.to_owned();
    Ok(verifier)
}

/// Whether `repository` is `<org>/<name>`, with a plain repository name: nothing that could reach another
/// repository or another API path.
fn repository_in(repository: &str, org: &str) -> bool {
    repository.split_once('/').is_some_and(|(owner, name)| {
        owner.eq_ignore_ascii_case(org)
            && !name.is_empty()
            && name != "."
            && name != ".."
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    })
}

/// Whether [`create_storage`] can run the storage repository's `gh` calls: refused before asking the person when it
/// cannot.
pub fn storage_runnable(setup: &Setup) -> Result<(), Error> {
    let run = &setup.storage;
    let org = &setup.org.login;
    if !repository_in(&run.repository, org) {
        return Err(Error::ServerAnswer {
            detail: format!(
                "the server named `{}` as the storage repository, which is not a repository of {org}",
                run.repository
            ),
        });
    }
    match &run.seen {
        Seen::Exists | Seen::Missing => Ok(()),
        Seen::NoGh => Err(Error::GhMissing {
            on_github: run.on_github.clone(),
        }),
        Seen::Unknown(stderr) => Err(Error::GhUnchecked {
            repository: run.repository.clone(),
            stderr: stderr.clone(),
            on_github: run.on_github.clone(),
        }),
    }
}

/// Runs the storage repository's `gh` calls with the person's own login, in order, stopping at the first that fails:
/// never with our Apps, which cannot create repositories or change their settings.
pub fn create_storage(setup: &Setup) -> Result<(), Error> {
    storage_runnable(setup)?;
    let run = &setup.storage;
    let mut done = Vec::new();
    for args in &run.commands {
        let command = gh_line(args);
        let output = std::process::Command::new(gh_program())
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .output()
            .map_err(|e| gh_not_run(e, &command, run.on_github.clone()))?;
        if !output.status.success() {
            return Err(Error::GhFailed {
                command,
                status: output.status,
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
                done,
            });
        }
        done.push(command);
    }
    Ok(())
}

/// Why `gh` could not be run at all: missing from the PATH, or failing to start.
fn gh_not_run(error: std::io::Error, command: &str, on_github: Option<String>) -> Error {
    match error.kind() {
        std::io::ErrorKind::NotFound => Error::GhMissing { on_github },
        _ => Error::Gh {
            command: command.to_owned(),
            detail: error.to_string(),
            on_github,
        },
    }
}

/// Commits the verifier workflow to the storage repository with the person's own `gh` login: never with our Apps,
/// which cannot write workflows and should not maintain what checks them.
pub fn add_verifier(verifier: &Verifier) -> Result<(), Error> {
    use base64::Engine as _;
    let body = serde_json::json!({
        "message": "Add the PrivateCrates verifier",
        "content": base64::engine::general_purpose::STANDARD.encode(&verifier.workflow),
    });
    let command = format!(
        "gh api -X PUT repos/{}/contents/{}",
        verifier.repository, verifier.path
    );
    let gh_error = |detail| Error::Gh {
        command: command.clone(),
        detail,
        on_github: Some(verifier.add_url.clone()),
    };
    let mut child = std::process::Command::new(gh_program())
        .args([
            "api",
            "-X",
            "PUT",
            &format!("repos/{}/contents/{}", verifier.repository, verifier.path),
            "--input",
            "-",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| gh_not_run(e, &command, Some(verifier.add_url.clone())))?;
    {
        use std::io::Write as _;
        let mut stdin = child.stdin.take().expect("piped");
        stdin
            .write_all(body.to_string().as_bytes())
            .map_err(|e| gh_error(e.to_string()))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|e| gh_error(e.to_string()))?;
    if !output.status.success() {
        return Err(gh_error(format!(
            "{} (the file may exist already, or your gh login may need the `workflow` scope: `gh auth refresh -s \
             workflow`)",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gh_that_cannot_run_says_whether_it_is_missing() {
        let url = || Some("https://github.com/acme/crates-store/new/main".to_owned());
        assert!(matches!(
            gh_not_run(std::io::ErrorKind::NotFound.into(), "gh api", url()),
            Error::GhMissing { on_github } if on_github == url()
        ));
        assert!(matches!(
            gh_not_run(std::io::ErrorKind::PermissionDenied.into(), "gh api", url()),
            Error::Gh { command, on_github, .. } if command == "gh api" && on_github == url()
        ));
    }

    #[test]
    fn the_verifier_goes_only_to_a_repository_of_the_organisation() {
        assert!(repository_in("acme/crates-store", "acme"));
        assert!(repository_in("ACME/crates.store_2", "acme"));
        for bad in [
            "evil/crates-store",
            "acme/",
            "acme",
            "acme/..",
            "acme/crates-store/../../other",
            "acme/crates store",
            "acme/x?y=1",
        ] {
            assert!(!repository_in(bad, "acme"), "{bad}");
        }
    }

    fn setup_with(steps: Vec<Step>) -> Setup {
        Setup {
            apex: "https://privatecrates.dev".into(),
            org: Org {
                id: 1,
                login: "acme".into(),
            },
            steps,
            suggested_slug: "acme".into(),
            registry_url: None,
            terms: Terms {
                version: "1".into(),
                url: "https://privatecrates.dev/terms".into(),
                accepted: false,
            },
            performed: Vec::new(),
            notes: Vec::new(),
            storage: StorageRun {
                repository: "acme/crates-store".into(),
                seen: Seen::Exists,
                commands: Vec::new(),
                on_github: None,
            },
            domain_flag: String::new(),
        }
    }

    fn storage_app(status: &str, warning: Option<&str>) -> Step {
        Step {
            id: "storage_app".into(),
            status: status.into(),
            warning: warning.map(str::to_owned),
            detail: Some("Choose Only select repositories.".into()),
            action_url: None,
            needs_person: false,
            commands: Vec::new(),
        }
    }

    #[test]
    fn only_a_404_says_the_repository_is_missing() {
        let cases: [(bool, &str, &str, Seen); 5] = [
            (true, "HTTP/2.0 200 OK\n{}", "", Seen::Exists),
            (
                false,
                "HTTP/2.0 404 Not Found\n{}",
                "HTTP 404",
                Seen::Missing,
            ),
            (
                false,
                "HTTP/2.0 401 Unauthorized\n",
                "HTTP 401: Bad credentials\n",
                Seen::Unknown("HTTP 401: Bad credentials".into()),
            ),
            (
                false,
                "HTTP/2.0 403 Forbidden\n",
                "HTTP 403",
                Seen::Unknown("HTTP 403".into()),
            ),
            (
                false,
                "",
                "To get started with GitHub CLI, please run:  gh auth login",
                Seen::Unknown("To get started with GitHub CLI, please run:  gh auth login".into()),
            ),
        ];
        for (success, stdout, stderr, seen) in cases {
            assert_eq!(
                seen_from(success, stdout.as_bytes(), stderr.as_bytes()),
                seen,
                "{stdout:?}"
            );
        }
    }

    #[test]
    fn create_storage_is_refused_before_asking_when_gh_cannot_say() {
        let with_seen = |seen: Seen| {
            let mut setup = setup_with(Vec::new());
            setup.storage.seen = seen;
            storage_runnable(&setup)
        };
        assert!(with_seen(Seen::Exists).is_ok());
        assert!(with_seen(Seen::Missing).is_ok());
        assert!(matches!(
            with_seen(Seen::NoGh),
            Err(Error::GhMissing { .. })
        ));
        assert!(matches!(
            with_seen(Seen::Unknown("HTTP 401".into())),
            Err(Error::GhUnchecked { stderr, .. }) if stderr == "HTTP 401"
        ));
    }

    fn step(id: &str, status: &str) -> Step {
        Step {
            id: id.into(),
            status: status.into(),
            warning: None,
            detail: None,
            action_url: None,
            needs_person: false,
            commands: Vec::new(),
        }
    }

    const SERVER_DETAIL: &str =
        "Turn on immutable releases in acme/crates-store's Settings → General → Releases.";
    const SETTINGS_URL: &str = "https://github.com/acme/crates-store/settings";

    /// `setup` describing the server's checklist: the storage repository's and storage App's steps `storage_repo`,
    /// the immutable releases step `immutable_step`, what the admin's gh login saw, and what gh answers of immutable
    /// releases if asked.
    fn described(storage_repo: &str, immutable_step: &str, seen: Seen, gh: Option<bool>) -> Setup {
        let onboarding = onboarding(storage_repo, immutable_step);
        let immutable = immutable_answer(&onboarding, &seen, || gh);
        describe(
            &Domain::default(),
            onboarding,
            Vec::new(),
            "acme/crates-store",
            seen,
            immutable,
        )
    }

    /// The server's checklist, its storage steps at `storage_repo` and its immutable releases step at
    /// `immutable_step`.
    fn onboarding(storage_repo: &str, immutable_step: &str) -> Onboarding {
        let server_immutable = Step {
            detail: (immutable_step != "done").then(|| SERVER_DETAIL.into()),
            action_url: Some(SETTINGS_URL.into()),
            ..step("immutable_releases", immutable_step)
        };
        Onboarding {
            org: Org {
                id: 1,
                login: "acme".into(),
            },
            steps: vec![
                step("reader_app", "done"),
                step("storage_repo", storage_repo),
                server_immutable,
                step("storage_app", storage_repo),
            ],
            suggested_slug: "acme".into(),
            terms: Terms {
                version: "1".into(),
                url: "https://privatecrates.dev/terms".into(),
                accepted: false,
            },
            verifier: None,
        }
    }

    /// The setup's one immutable releases step.
    fn immutable_step(setup: &Setup) -> &Step {
        let mut found = setup.steps.iter().filter(|s| s.id == "immutable_releases");
        let step = found.next().expect("an immutable_releases step");
        assert!(found.next().is_none(), "a second immutable_releases step");
        step
    }

    const PROTECT: &str = "gh api -X PUT repos/acme/crates-store/immutable-releases";

    #[test]
    fn immutable_answer_asks_gh_only_when_needed() {
        // (the server's step, what gh sees, gh's answer, gh asked, the answer)
        let cases = [
            ("done", Seen::Exists, Some(true), 1, Some(true)),
            ("done", Seen::Exists, Some(false), 1, Some(false)),
            ("done", Seen::Exists, None, 1, Some(true)),
            ("done", Seen::NoGh, Some(false), 0, Some(true)),
            ("unchecked", Seen::Exists, Some(false), 1, Some(false)),
            ("unchecked", Seen::Exists, None, 1, None),
            ("unchecked", Seen::NoGh, Some(true), 0, None),
            ("unchecked", Seen::Missing, Some(true), 0, None),
        ];
        for (server, seen, gh, want_asked, want) in cases {
            let mut asked = 0;
            let answer = immutable_answer(&onboarding("done", server), &seen, || {
                asked += 1;
                gh
            });
            assert_eq!((asked, answer), (want_asked, want), "{server} {seen:?}");
        }
    }

    #[test]
    fn immutable_step_done_on_server_and_on_stays_done() {
        let setup = described("done", "done", Seen::Exists, Some(true));
        let step = immutable_step(&setup);
        assert_eq!(step.status, "done");
        assert!(step.commands.is_empty());
        assert!(setup.storage.commands.is_empty());
    }

    #[test]
    fn immutable_step_done_on_server_stays_done_without_gh() {
        // gh unable to read the setting leaves the server's done, with nothing to run.
        for seen in [Seen::Exists, Seen::NoGh, Seen::Unknown("HTTP 401".into())] {
            let setup = described("done", "done", seen.clone(), None);
            let step = immutable_step(&setup);
            assert_eq!(step.status, "done", "{seen:?}");
            assert_eq!(step.detail, None, "{seen:?}");
            assert!(step.commands.is_empty(), "{seen:?}");
        }
        let setup = described("done", "done", Seen::Exists, None);
        assert!(setup.storage.commands.is_empty());
    }

    #[test]
    fn immutable_step_done_on_server_but_off_is_todo() {
        let mut setup = described("done", "done", Seen::Exists, Some(false));
        let step = immutable_step(&setup);
        assert_eq!(step.status, "todo");
        assert!(
            step.detail.as_deref().is_some_and(|d| d.starts_with(
                "acme/crates-store has immutable releases off now, so the registry will refuse the next publish"
            )),
            "{:?}",
            step.detail
        );
        assert_eq!(step.commands, [PROTECT]);
        setup.registry_url = Some("https://acme.privatecrates.dev".into());
        let out = setup.to_string();
        assert!(out.contains(PROTECT), "{out}");
        assert!(!out.contains("The registry is live"), "{out}");
    }

    #[test]
    fn immutable_step_takes_gh_answer() {
        let setup = described("done", "unchecked", Seen::Exists, Some(true));
        let step = immutable_step(&setup);
        assert_eq!(step.status, "done");
        assert_eq!(step.detail, None);

        let setup = described("done", "unchecked", Seen::Exists, Some(false));
        let step = immutable_step(&setup);
        assert_eq!(step.status, "todo");
        assert!(
            step.detail
                .as_deref()
                .is_some_and(|d| d.starts_with("acme/crates-store has immutable releases off")),
            "{:?}",
            step.detail
        );
        assert_eq!(step.commands, [PROTECT]);
        assert_eq!(step.action_url.as_deref(), Some(SETTINGS_URL));
    }

    #[test]
    fn immutable_step_unchecked_without_gh() {
        // gh cannot say, or answers 404 for a repository our Apps see: the server's step, with the commands to check
        // and turn it on.
        for seen in [Seen::NoGh, Seen::Unknown("HTTP 401".into()), Seen::Missing] {
            let setup = described("done", "unchecked", seen.clone(), None);
            let step = immutable_step(&setup);
            assert_eq!(step.status, "unchecked", "{seen:?}");
            assert_eq!(step.detail.as_deref(), Some(SERVER_DETAIL), "{seen:?}");
            assert_eq!(
                step.commands,
                ["gh api repos/acme/crates-store/immutable-releases", PROTECT],
                "{seen:?}"
            );
            assert!(storage_runnable(&setup).is_err(), "{seen:?}");
            let out = setup.to_string();
            let want = format!(
                "  [can't check] Turn on immutable releases in the storage repository\n    {SERVER_DETAIL}\n    \
                 Run (with your own GitHub login):\n      gh api repos/acme/crates-store/immutable-releases\n      \
                 {PROTECT}\n    Or open: {SETTINGS_URL}\n"
            );
            assert!(out.contains(&want), "{seen:?}:\n{out}");
        }
        // A 404 where our Apps see nothing yet: missing, and created; the storage repository's step has the commands.
        let setup = described("todo", "unchecked", Seen::Missing, None);
        let step = immutable_step(&setup);
        assert_eq!(step.status, "unchecked");
        assert!(step.commands.is_empty());
        assert!(storage_runnable(&setup).is_ok());
        assert_eq!(setup.storage.commands.len(), 2);
    }

    #[test]
    fn registry_live_with_an_unchecked_step() {
        let live = |status: &str| {
            let mut setup = setup_with(vec![
                step("reader_app", "done"),
                step("immutable_releases", status),
            ]);
            setup.registry_url = Some("https://acme.privatecrates.dev".into());
            setup
                .to_string()
                .contains("The registry is live: https://acme.privatecrates.dev")
        };
        assert!(live("done"));
        assert!(live("unchecked"));
        assert!(!live("todo"));
    }

    fn gh_lines(commands: &[Vec<String>]) -> Vec<String> {
        commands.iter().map(|args| gh_line(args)).collect()
    }

    #[test]
    fn storage_commands_create_and_protect_a_missing_repository() {
        // gh unable to say is the same: all of them, as a person starting from nothing types them.
        for seen in [
            Seen::Missing,
            Seen::NoGh,
            Seen::Unknown("not signed in".into()),
        ] {
            for immutable in [None, Some(false), Some(true)] {
                assert_eq!(
                    gh_lines(&storage_commands("acme/crates-store", &seen, immutable)),
                    [
                        "gh repo create acme/crates-store --private --description \"PrivateCrates registry \
                         storage: the index and crate releases\"",
                        "gh api -X PUT repos/acme/crates-store/immutable-releases",
                    ],
                    "{seen:?} {immutable:?}"
                );
            }
        }
        // Each argument is passed whole, the description included.
        assert_eq!(
            storage_commands("acme/crates-store", &Seen::Missing, None)[0][5],
            STORAGE_DESCRIPTION
        );
    }

    #[test]
    fn storage_commands_only_protect_an_existing_repository() {
        for immutable in [None, Some(false)] {
            assert_eq!(
                storage_commands("acme/store", &Seen::Exists, immutable),
                [["api", "-X", "PUT", "repos/acme/store/immutable-releases"]],
                "{immutable:?}"
            );
        }
    }

    #[test]
    fn storage_commands_are_empty_once_protected() {
        assert!(storage_commands("acme/crates-store", &Seen::Exists, Some(true)).is_empty());
    }

    #[test]
    fn a_step_warning_survives_the_json_round_trip() {
        let warning = "The storage App can see 3 repositories.";
        let step: Step = serde_json::from_value(serde_json::json!({
            "id": "storage_app", "status": "todo", "warning": warning,
        }))
        .unwrap();
        let json = serde_json::to_value(&step).unwrap();
        assert_eq!(json["warning"], warning);

        let step: Step =
            serde_json::from_value(serde_json::json!({"id": "storage_app", "status": "todo"}))
                .unwrap();
        let json = serde_json::to_value(&step).unwrap();
        assert!(json.get("warning").is_none(), "{json}");
    }

    #[test]
    fn the_human_output_shows_a_warning_above_the_detail() {
        let out =
            setup_with(vec![storage_app("todo", Some("It sees 3 repositories."))]).to_string();
        let warning = out
            .find("    Warning: It sees 3 repositories.\n")
            .expect(&out);
        let detail = out.find("Choose Only select repositories.").expect(&out);
        assert!(warning < detail, "{out}");
    }

    #[test]
    fn setup_lists_no_done_plan_step() {
        let plan = |status: &str| Step {
            id: "plan".into(),
            status: status.into(),
            warning: None,
            detail: Some("Free: 3 of 5 members".into()),
            action_url: None,
            needs_person: false,
            commands: vec!["cargo privatecrates setup acme --start-trial".into()],
        };
        let setup = setup_with(vec![storage_app("done", None), plan("done")]);
        let out = setup.to_string();
        assert!(!out.contains("Plan"), "{out}");
        assert!(!out.contains("Free: 3 of 5 members"), "{out}");
        let json = serde_json::to_value(&setup).unwrap();
        assert_eq!(json["steps"][1]["id"], "plan", "{json}");

        let out = setup_with(vec![plan("todo")]).to_string();
        assert!(out.contains("[to do] Plan\n"), "{out}");
        assert!(
            out.contains("      cargo privatecrates setup acme --start-trial\n"),
            "{out}"
        );
    }

    #[test]
    fn the_human_output_hides_a_warning_once_the_step_is_done() {
        for step in [
            storage_app("done", Some("It sees 3 repositories.")),
            storage_app("todo", None),
        ] {
            let out = setup_with(vec![step]).to_string();
            assert!(!out.contains("Warning:"), "{out}");
        }
    }

    #[test]
    fn terms_note_points_at_a_todo_plan_step_and_otherwise_says_the_registry_keeps_working() {
        let plan = |status: &str, detail: &str| Step {
            detail: Some(detail.into()),
            ..step("plan", status)
        };
        // (steps, plan needs action)
        let cases = [
            (
                vec![
                    step("settings", "done"),
                    plan("todo", "6 members: an admin must accept the terms"),
                ],
                true,
            ),
            // Billing off: the step is to do while the registry works, so the note claims neither.
            (
                vec![
                    step("settings", "done"),
                    plan(
                        "todo",
                        "6 members: billing is not set up on this server, so the registry keeps working.",
                    ),
                ],
                true,
            ),
            (vec![step("settings", "done")], false),
            (
                vec![
                    step("settings", "done"),
                    plan("done", "Free: 3 of 5 members"),
                ],
                false,
            ),
        ];
        for (steps, needs_action) in cases {
            let ids: Vec<String> = steps
                .iter()
                .map(|s| format!("{}:{}", s.id, s.status))
                .collect();
            let onboarding = Onboarding {
                org: Org {
                    id: 1,
                    login: "acme".into(),
                },
                steps,
                suggested_slug: "acme".into(),
                terms: Terms {
                    version: "1".into(),
                    url: "https://privatecrates.dev/terms".into(),
                    accepted: false,
                },
                verifier: None,
            };
            let setup = describe(
                &Domain::default(),
                onboarding,
                Vec::new(),
                "acme/crates-store",
                Seen::Exists,
                Some(true),
            );
            let [note] = setup.notes.as_slice() else {
                panic!("{ids:?}: notes {:?}", setup.notes);
            };
            let out = setup.to_string();
            assert!(
                out.contains("then runs:\n      cargo privatecrates terms acme --accept 1"),
                "{ids:?}: {out}"
            );
            assert!(
                out.contains("\n  Terms (1): not accepted yet. "),
                "{ids:?}: {out}"
            );
            assert!(
                note.starts_with("acme has not accepted the current terms (1). "),
                "{ids:?}: {note}"
            );
            // The Plan step's detail is the server's sentence, passed through; only the terms text
            // is the CLI's own claim.
            let terms = &out[out.find("\n  Terms (1): ").unwrap()..];
            for text in [note.as_str(), terms] {
                assert_eq!(
                    text.contains("see the Plan step"),
                    needs_action,
                    "{ids:?}: {text}"
                );
                assert_eq!(
                    text.contains("keeps working"),
                    !needs_action,
                    "{ids:?}: {text}"
                );
                assert!(!text.contains("stopped"), "{ids:?}: {text}");
                assert_eq!(text.matches("(1)").count(), 1, "{ids:?}: {text}");
                assert!(
                    text.contains("cargo privatecrates terms acme --accept 1"),
                    "{ids:?}: {text}"
                );
            }
        }
    }
}
