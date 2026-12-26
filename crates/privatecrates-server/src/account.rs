//! The website's account API (docs/website-api.md): who is signed in, their organisations, and setting up and
//! paying for an organisation's registry.
//!
//! Every GitHub call about the user is made with their own token, so GitHub decides which organisations they see
//! and whether they are an admin. Our Apps' tokens are used only to check installations and to write the
//! settings file. An admin accepts the terms before a registry is created (docs/preview.md §2); that is recorded in
//! our own database.

use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{Path, Request, State},
    http::{HeaderMap, HeaderValue, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use bytes::Bytes;
use futures_util::future::try_join_all;
use privatecrates_common::{TERMS_VERSION, storage::INDEX_DIR};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::task::JoinSet;

use crate::{
    AppState,
    billing::{self, OrgPlan, Plan, Standing, Subscription, trial_length},
    compliance,
    error::{ApiError, CONTACT_EMAIL},
    github::{
        Account, AppKind, FileWrite, GitHubError, InstallationRepos, Membership, Organization,
        Repo, TreeEntry, User,
    },
    records::{self, Acceptance, Via},
    session::{self, Session, clear_session_cookie},
    tenant::{SETTINGS_PATH, Scope, Tenant, slug_is_valid, storage_repo},
};
use privatecrates_common::settings::{is_reserved, parse_settings};

mod storage_access_step;
mod storage_step;

use storage_access_step::{StorageReaders, storage_access_step};
use storage_step::{Links, StorageApp, StorageSeen, lookalike, settings_checks, storage_app_step};

pub fn routes(state: Arc<AppState>) -> Router<Arc<AppState>> {
    Router::new()
        .route("/auth/github/login", get(session::login))
        .route("/auth/github/callback", get(session::callback))
        .route("/auth/logout", post(session::logout))
        .route("/auth/logout-everywhere", post(session::logout_everywhere))
        .route("/api/session", get(session_info))
        .route("/api/orgs/{org}/onboarding", get(onboarding))
        .route("/api/orgs/{org}/settings", post(settings))
        .route("/api/orgs/{org}/terms", post(terms))
        .route("/api/orgs/{org}/trial", post(trial))
        .route("/api/orgs/{org}/billing-email", post(set_billing_email))
        .route("/api/orgs/{org}/checkout", post(checkout))
        .route("/api/orgs/{org}/portal", post(portal))
        .route("/api/errors", get(errors))
        .merge(compliance::routes())
        .layer(middleware::from_fn(no_store))
        .layer(middleware::from_fn_with_state(state, session::same_origin))
}

/// Answers depend on who is signed in, so no cache may keep them.
async fn no_store(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

pub(crate) fn rfc3339(secs: Option<u64>) -> Option<String> {
    let secs = i64::try_from(secs?).ok()?;
    OffsetDateTime::from_unix_timestamp(secs)
        .ok()?
        .format(&Rfc3339)
        .ok()
}

/// The organisation's registry and its raw subscription status, or `null` when it is not set up.
async fn tenant_json(state: &AppState, org_id: u64, plan: &OrgPlan) -> Result<Value, ApiError> {
    let Some(tenant) = state.tenants.by_org(org_id)? else {
        return Ok(Value::Null);
    };
    let subscription = plan.subscription.as_ref();
    let allowance = state.github_allowance(&tenant).await.map(|a| {
        json!({
            "remaining": a.remaining,
            "limit": a.limit,
            "resets_at": rfc3339(Some(a.resets_at)),
            "running_low": a.running_low(),
        })
    });
    Ok(json!({
        "slug": tenant.slug,
        "registry_url": state.config.tenant_base_url(&tenant.slug),
        "status": subscription.map(|s| &s.status),
        "trial_ends_at": rfc3339(subscription.and_then(Subscription::trial_ends_at)),
        "current_period_end": rfc3339(subscription.and_then(Subscription::current_period_end)),
        // The tighter of its two GitHub App installations' hourly API allowances, as of our latest call; `null`
        // before one.
        "github_allowance": allowance,
    }))
}

/// An organisation in `GET /api/session`: who it is, the user's role, its plan and its registry.
async fn org_json(
    state: &AppState,
    org: &Organization,
    membership: &Membership,
    plan: &OrgPlan,
    terms_accepted: bool,
) -> Result<Value, ApiError> {
    let subscription = plan.subscription.as_ref();
    Ok(json!({
        "id": org.id,
        "login": org.login,
        "avatar_url": org.avatar_url,
        "role": role(membership),
        "members": plan.members,
        "free_member_limit": state.billing.free_member_limit(),
        "plan": plan.plan,
        // What the organisation pays (or would pay) a month at its member count: 0 when free.
        "monthly_price_usd": if membership.personal { 0 } else { state.billing.monthly_price_usd(plan.members) },
        "trial_ends_at": rfc3339(subscription.and_then(Subscription::trial_ends_at)),
        // The trial is a grace period: the organisation grew past the free limit again after an earlier one ended.
        "grace_period": plan.plan == Plan::Trial && subscription.is_some_and(Subscription::is_grace),
        "has_payment_method": subscription.is_some_and(Subscription::has_payment_method),
        "billing_email_missing": subscription.is_some_and(Subscription::billing_email_missing),
        "current_period_end": rfc3339(subscription.and_then(Subscription::current_period_end)),
        "trial_available": plan.trial_available,
        "tenant": tenant_json(state, org.id, plan).await?,
        "terms_accepted": terms_accepted,
        "personal": membership.personal,
    }))
}

/// The terms an organisation admin accepts now, and where to read them.
fn terms_json(state: &AppState) -> Value {
    json!({ "version": TERMS_VERSION, "url": state.config.terms_url() })
}

fn role(membership: &Membership) -> &'static str {
    if membership.is_admin() {
        "admin"
    } else {
        "member"
    }
}

/// `GET /api/session`: the signed-in user and their organisations.
async fn session_info(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    // GitHub App user tokens only see organisations that have installed the App, so a new organisation starts by
    // installing it; `install_url` is how the website offers that.
    let install_url = install_url(&state.config, &state.config.reader_app_slug);
    let preview = state.billing.preview();
    let stripe_test_mode = state.billing.test_mode();
    let terms = terms_json(&state);
    let signed_out = Json(json!({
        "user": null, "orgs": [], "install_url": install_url, "preview": preview,
        "stripe_test_mode": stripe_test_mode, "terms": terms,
    }));
    let Some(session) = Session::from_headers(&state, &headers).await? else {
        return Ok(signed_out.into_response());
    };
    let user = match state.gh.user(&session.token).await {
        Ok(user) => user,
        // A bearer token that expired or was revoked since it was checked: the tool signs in again.
        Err(GitHubError::Unauthorized) if session.bearer => return Err(ApiError::SignInRequired),
        // Revoked on GitHub: the session is over.
        Err(GitHubError::Unauthorized) => {
            return Ok(([(header::SET_COOKIE, clear_session_cookie())], signed_out).into_response());
        }
        Err(e) => return Err(e.into()),
    };
    let mut lookups = JoinSet::new();
    for org in state.gh.user_orgs(&session.token).await? {
        let state = state.clone();
        let token = session.token.clone();
        lookups.spawn(async move {
            let membership = match state.gh.org_membership(&token, &org.login).await {
                Ok(Some(membership)) if membership.state == "active" => membership,
                Ok(_) => return Ok(None),
                Err(e) => return Err(ApiError::from(e)),
            };
            let plan = state.plan(org.id, &org.login, membership.personal).await;
            let terms_accepted = state.terms.accepted(org.id).await;
            Ok(Some((
                org.login.clone(),
                org_json(&state, &org, &membership, &plan, terms_accepted).await?,
            )))
        });
    }
    let mut orgs = Vec::new();
    while let Some(joined) = lookups.join_next().await {
        orgs.extend(joined.map_err(|_| ApiError::internal("a lookup task failed"))??);
    }
    orgs.sort_by_key(|(login, _)| login.to_ascii_lowercase());
    // Their own account comes first, once it has installed the reader App or has a registry.
    let installed = state.tenants.by_org(user.id)?.is_some()
        || state
            .gh
            .user_installation(AppKind::Reader, &user.login)
            .await?
            .is_some();
    if installed {
        let membership = personal_membership(user.clone());
        let plan = state.billing.personal_plan();
        let terms_accepted = state.terms.accepted(user.id).await;
        let account = org_json(
            &state,
            &membership.organization,
            &membership,
            &plan,
            terms_accepted,
        )
        .await?;
        orgs.insert(0, (user.login.clone(), account));
    }
    Ok(Json(json!({
        "user": { "login": user.login, "avatar_url": user.avatar_url, "name": user.name },
        "orgs": orgs.into_iter().map(|(_, org)| org).collect::<Vec<_>>(),
        "install_url": install_url,
        "preview": preview,
        "stripe_test_mode": stripe_test_mode,
        "terms": terms,
    }))
    .into_response())
}

/// The signed-in user's active membership of `org`.
pub(crate) async fn member(
    state: &AppState,
    session: &Session,
    org: &str,
) -> Result<Membership, ApiError> {
    let not_found = || ApiError::OrgNotFound {
        org: org.to_owned(),
    };
    if !is_github_login(org) {
        return Err(not_found());
    }
    match state.gh.org_membership(&session.token, org).await {
        Ok(Some(membership)) if membership.state == "active" => Ok(membership),
        Ok(Some(_)) => Err(not_found()),
        // Not an organisation of theirs: it may be their own account.
        Ok(None) => match state.gh.user(&session.token).await {
            Ok(user) if user.login.eq_ignore_ascii_case(org) => Ok(personal_membership(user)),
            Ok(_) => Err(not_found()),
            Err(GitHubError::Unauthorized) => Err(ApiError::SignInRequired),
            Err(e) => Err(e.into()),
        },
        Err(GitHubError::Unauthorized) => Err(ApiError::SignInRequired),
        Err(e) => Err(e.into()),
    }
}

/// A person's own account, as if it were an organisation they alone administer.
fn personal_membership(user: User) -> Membership {
    Membership {
        state: "active".into(),
        role: "admin".into(),
        organization: Organization {
            id: user.id,
            login: user.login.clone(),
            avatar_url: user.avatar_url,
        },
        user: Account {
            login: user.login,
            id: user.id,
            kind: Some("User".into()),
        },
        personal: true,
    }
}

async fn admin(state: &AppState, session: &Session, org: &str) -> Result<Membership, ApiError> {
    let membership = member(state, session, org).await?;
    if !membership.is_admin() {
        return Err(ApiError::AdminRequired {
            org: membership.organization.login,
        });
    }
    Ok(membership)
}

/// The storage App's installation on an organisation or personal account.
struct Storage {
    installation: u64,
    token: String,
    /// The repositories it is installed on, and how they were chosen.
    listing: InstallationRepos,
}

/// The storage App's installation on an organisation or personal account, if it is installed there.
async fn storage(state: &AppState, org: &str, personal: bool) -> Result<Option<Storage>, ApiError> {
    let Some(installation) = state
        .gh
        .account_installation(AppKind::Storage, org, personal)
        .await?
    else {
        return Ok(None);
    };
    let token = state
        .gh
        .installation_token(AppKind::Storage, installation.id)
        .await?;
    let listing = state.gh.installation_repositories(&token).await?;
    Ok(Some(Storage {
        installation: installation.id,
        token,
        listing,
    }))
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
        let found =
            try_join_all(checks.iter().map(|repo| settings_entry(state, token, repo))).await?;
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

#[derive(Serialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
enum Status {
    Done,
    Todo,
    Blocked,
    /// PrivateCrates cannot check this step, so the admin does it without being told it is done; it turns `Done` once
    /// PrivateCrates has seen it hold. It holds nothing back.
    Unchecked,
}

#[derive(Serialize)]
struct Step {
    id: &'static str,
    status: Status,
    /// A prominent explanation, shown above the detail: something set up wrongly that the admin must change.
    #[serde(skip_serializing_if = "Option::is_none")]
    warning: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    action_url: Option<String>,
}

impl Step {
    /// A step that is done, or to do with a detail saying what to do.
    fn new(id: &'static str, done: bool, todo: impl Into<String>) -> Self {
        Self {
            id,
            status: if done { Status::Done } else { Status::Todo },
            warning: None,
            detail: (!done).then(|| todo.into()),
            action_url: None,
        }
    }

    fn warning(self, warning: String) -> Self {
        Self {
            warning: Some(warning),
            ..self
        }
    }

    fn action(self, url: String) -> Self {
        Self {
            action_url: Some(url),
            ..self
        }
    }

    fn blocked(self, detail: String) -> Self {
        Self {
            status: Status::Blocked,
            detail: Some(detail),
            ..self
        }
    }
}

/// A repository's settings file, when it holds one at its root. It reads the root alone: the repository may be any of
/// the organisation's, however large.
async fn settings_entry(
    state: &AppState,
    token: &str,
    repo: &Repo,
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
        .find(|e| e.path == SETTINGS_PATH && e.kind == "blob"))
}

/// The content of a repository's settings file, when it holds one at its root.
async fn settings_file(
    state: &AppState,
    token: &str,
    repo: &Repo,
) -> Result<Option<Bytes>, ApiError> {
    let Some(entry) = settings_entry(state, token, repo).await? else {
        return Ok(None);
    };
    Ok(Some(
        state.gh.blob(token, &repo.full_name, &entry.sha).await?,
    ))
}

/// Why an existing settings file in `repo` made no registry, for the administrator who must change it. Read after a
/// discovery that left the organisation without a registry, so nothing is pending: the file doesn't parse, or the
/// registry couldn't be set up from it. The second is one text whatever the reason, so that it never tells whether
/// another organisation holds the name.
fn settings_problem(repo: &str, content: &[u8]) -> String {
    match parse_settings(content) {
        Err(e) => format!("{e}. Fix it with a pull request to {repo}."),
        Ok(settings) => format!(
            "The registry name {} in privatecrates.toml couldn't be set up for this organisation. Choose another \
             registry name with a pull request to {repo}, or write to {CONTACT_EMAIL} to keep this one.",
            settings.slug
        ),
    }
}

/// Where an organisation installs one of our Apps.
fn install_url(config: &crate::config::Config, app: &str) -> String {
    let github = config.github_web.as_str().trim_end_matches('/');
    format!("{github}/apps/{app}/installations/new")
}

/// `url`, a link to install one of our Apps, with `login` as GitHub's `state`: GitHub passes it back to the App's
/// setup URL (`/account`) after the install, so the website opens that account's checklist again.
fn with_state(url: &str, login: &str) -> String {
    let mut url = url::Url::parse(url).expect("a GitHub URL");
    url.query_pairs_mut().append_pair("state", login);
    url.into()
}

/// What the set-up checklist knows of an account, read from GitHub and the registry.
struct Setup<'a> {
    org: &'a Organization,
    personal: bool,
    /// Whether the signed-in user is an admin of the account, who alone can take the steps.
    admin: bool,
    /// Whether the reader App is installed.
    reader: bool,
    storage_app: &'a StorageApp,
    /// The repository the reader App sees by the storage repository's conventional name, looked for until the
    /// storage App is installed.
    suggested: Option<&'a Repo>,
    /// The registry's storage repository, `owner/name`, once there is a registry.
    registered: Option<&'a str>,
    /// Whether the registry holds an index file.
    published: bool,
    /// Why the `privatecrates.toml` already in the storage repository made no registry.
    settings_problem: Option<String>,
    storage_readers: &'a StorageReaders,
}

/// The checklist's steps in the order an admin takes them; the first not done is the one to do next. Immutable
/// releases come last, as the step before the first publish: nothing else needs the setting.
/// `reader_install` is the reader App's install link.
fn checklist(links: &Links<'_>, reader_install: &str, setup: Setup<'_>, plan: Step) -> Vec<Step> {
    let Setup {
        org,
        personal,
        admin,
        reader,
        storage_app,
        suggested,
        registered,
        published,
        settings_problem,
        storage_readers,
    } = setup;
    let known_repo = known_storage_repo(registered, storage_app, suggested);
    let storage_ready = storage_app.ready();
    // The storage App seeing several repositories, one of them like the storage repository, means it was made: what
    // is left is the App's repository access.
    let storage_repo_made = storage_ready
        || suggested.is_some()
        || matches!(storage_app, StorageApp::Installed(seen) if seen.lookalike.is_some());
    let settings = match (registered, settings_problem) {
        (Some(_), _) => Step::new("settings", true, ""),
        (None, _) if !(reader && storage_ready) => {
            Step::new("settings", false, "").blocked("Install both Apps first.".into())
        }
        (None, Some(problem)) => Step::new(
            "settings",
            false,
            "Fix privatecrates.toml with a pull request.",
        )
        .warning(problem),
        (None, None) => Step::new("settings", false, "Choose your registry name."),
    };
    let steps = vec![
        Step::new(
            "reader_app",
            reader,
            "Install the reader App on the organisation.",
        )
        .action(with_state(reader_install, &org.login)),
        storage_repo_step(links.github, org, storage_repo_made),
        storage_app_step(links, org, personal, storage_app, suggested),
        storage_access_step(links.github, personal, known_repo, storage_readers),
        settings,
        plan,
        immutable_releases_step(links.github, known_repo, published),
    ];
    if admin {
        return steps;
    }
    let ask = format!("Only admins of {} can do this; ask one of them.", org.login);
    steps
        .into_iter()
        .map(|step| match step.status {
            Status::Done | Status::Unchecked => step,
            Status::Todo | Status::Blocked => step.blocked(ask.clone()),
        })
        .collect()
}

/// The organisation's set-up checklist.
async fn onboarding_doc(state: &AppState, membership: &Membership) -> Result<Value, ApiError> {
    let org = &membership.organization;
    let config = &state.config;
    let github = config.github_web.as_str().trim_end_matches('/');
    let admin = membership.is_admin();
    let mut tenant = state.tenants.by_org(org.id)?;
    let (reader, storage_app, existing_settings, suggested_repo, storage_readers) = match &tenant {
        Some(tenant) => {
            let readers = if admin {
                StorageReaders::read(
                    &state.gh,
                    tenant.storage_token(&state.gh).await,
                    &tenant.storage_repo,
                )
                .await
            } else {
                StorageReaders::NotAdmin
            };
            (true, StorageApp::Registered, None, None, readers)
        }
        None => {
            let reader = state
                .gh
                .account_installation(AppKind::Reader, &org.login, membership.personal)
                .await?;
            let storage = storage(state, &org.login, membership.personal).await?;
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
            // The storage repository, once the step is ready; until then nothing is read from any repository as if it
            // were that one.
            let ready = storage
                .as_ref()
                .and_then(|(seen, token)| Some((token, seen.repo()?)));
            let settings = match ready {
                Some((token, repo)) => settings_file(state, token, repo)
                    .await?
                    .map(|content| (repo.full_name.clone(), content)),
                None => None,
            };
            // Until the storage App is installed, look for the repository the pre-filled link creates: the reader
            // App can see it, so the checklist moves on by itself and the install link can pre-select it.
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
            let readers = match ready {
                _ if !admin => StorageReaders::NotAdmin,
                Some((token, repo)) => {
                    StorageReaders::read(&state.gh, Ok(token.clone()), &repo.full_name).await
                }
                None => StorageReaders::Unknown,
            };
            let storage_app = match storage {
                Some((seen, _)) => StorageApp::Installed(seen),
                None => StorageApp::NotInstalled,
            };
            (
                reader.is_some(),
                storage_app,
                settings,
                suggested_repo,
                readers,
            )
        }
    };
    // Both Apps are installed and the settings exist, but we have not noticed yet (a missed webhook).
    if tenant.is_none() && reader && existing_settings.is_some() {
        state.discover_for(Scope::org(org.id)).await?;
        tenant = state.tenants.by_org(org.id)?;
    }
    // An index file is written only once its version's release was confirmed immutable (SPEC §6), so it proves the
    // setting was on.
    let published = tenant.as_ref().is_some_and(|t| t.has_path(INDEX_DIR));
    let settings_problem = match existing_settings {
        Some((repo, content)) if tenant.is_none() && reader && storage_app.ready() => {
            Some(settings_problem(&repo, &content))
        }
        _ => None,
    };
    let plan = state.plan(org.id, &org.login, membership.personal).await;
    let terms_accepted = state.terms.accepted(org.id).await;
    let steps = checklist(
        &Links {
            github,
            storage_app_slug: &config.storage_app_slug,
        },
        &install_url(config, &config.reader_app_slug),
        Setup {
            org,
            personal: membership.personal,
            admin,
            reader,
            storage_app: &storage_app,
            suggested: suggested_repo.as_ref(),
            registered: tenant.as_ref().map(|t| t.storage_repo.as_str()),
            published,
            settings_problem,
            storage_readers: &storage_readers,
        },
        plan_step(
            state,
            &plan,
            state.billing.standing(org.id, plan.members),
            membership.personal,
            terms_accepted,
        ),
    );
    let mut terms = terms_json(state);
    terms["accepted"] = terms_accepted.into();
    let verifier = match &tenant {
        Some(tenant) => verifier_json(state, tenant, published).await?,
        None => Value::Null,
    };
    Ok(json!({
        "org": { "id": org.id, "login": org.login },
        "new_registries_paused": state.config.new_registries_paused && tenant.is_none(),
        "personal": membership.personal,
        "steps": steps,
        "storage_readers": storage_readers.json(),
        "suggested_slug": suggested_slug(state, org, tenant.as_deref())?,
        "terms": terms,
        "verifier": verifier,
    }))
}

/// The verifier workflow (SPEC §10.3): whether the storage repository has one, where to add it, and whether the
/// registry holds a published crate (`published`), which is when the website offers it: before then there is
/// nothing for it to check. An admin adds it with their own account: GitHub's new-file page, filled in, which they
/// commit themselves (our storage App cannot write workflows, and should not maintain what checks it).
async fn verifier_json(
    state: &AppState,
    tenant: &Tenant,
    published: bool,
) -> Result<Value, ApiError> {
    let installed = crate::compliance::has_verify_workflow(state, tenant).await?;
    let github = state.config.github_web.as_str().trim_end_matches('/');
    let content =
        privatecrates_common::verifier::workflow(&state.config.tenant_base_url(&tenant.slug));
    let mut add_url = url::Url::parse(&format!(
        "{github}/{}/new/{}",
        tenant.storage_repo, tenant.branch
    ))
    .expect("a GitHub URL");
    add_url
        .query_pairs_mut()
        .append_pair("filename", privatecrates_common::verifier::WORKFLOW_PATH)
        .append_pair("value", &content);
    Ok(json!({
        "installed": installed,
        "published": published,
        "repository": tenant.storage_repo,
        "path": privatecrates_common::verifier::WORKFLOW_PATH,
        "add_url": add_url.as_str(),
        "workflow": content,
    }))
}

/// Paying, or not: done while the organisation is free or its subscription is active, trialing or past due. Without
/// the terms accepted it can do neither, so the step says to accept them first. When it is to do, it says what the
/// registry can still do (`standing`) before what to do about it.
fn plan_step(
    state: &AppState,
    plan: &OrgPlan,
    standing: Standing,
    personal: bool,
    terms_accepted: bool,
) -> Step {
    let billing = &state.billing;
    let limit = billing.free_member_limit();
    let subscription = plan.subscription.as_ref();
    let date = |secs: Option<u64>| {
        secs.and_then(|secs| OffsetDateTime::from_unix_timestamp(i64::try_from(secs).ok()?).ok())
            .map_or_else(|| "its end".to_owned(), |t| t.date().to_string())
    };
    let (done, detail) = match plan.plan {
        Plan::Free if personal => (true, "Personal accounts are always free.".to_owned()),
        Plan::Free if billing.preview() => (true, "Free during the preview.".to_owned()),
        Plan::Free => (
            true,
            match plan.members {
                Some(n) => format!("Free: {n} of {limit} members"),
                None => format!("Free for organisations with up to {limit} members"),
            },
        ),
        Plan::Trial => {
            let ends = date(subscription.and_then(Subscription::trial_ends_at));
            let card = if subscription.is_some_and(Subscription::has_payment_method) {
                "then the card on file is charged"
            } else {
                "add a card in the billing portal to keep the registry afterwards"
            };
            (true, format!("Free trial until {ends}; {card}."))
        }
        Plan::Paid => (true, "Subscribed.".to_owned()),
        Plan::PastDue => (
            true,
            "The last payment failed and Stripe is retrying it; update the card in the billing portal.".to_owned(),
        ),
        Plan::Inactive => {
            let members = plan.members.unwrap_or_default();
            let works = inactive_standing(
                standing,
                &date(subscription.and_then(Subscription::reads_until)),
            );
            // Without billing, what to do and what still works are one sentence.
            let detail = if !billing.enabled() {
                format!("{members} members: billing is not set up on this server, so {works}")
            } else {
                let action = if !terms_accepted {
                    let then = if plan.trial_available {
                        format!("to start your {} free trial, no card needed", trial_length(billing.trial_days()))
                    } else {
                        "before subscribing".to_owned()
                    };
                    format!(
                        "An admin must accept the PrivateCrates terms, version {TERMS_VERSION}, at {}, {then}.",
                        state.config.terms_url()
                    )
                } else if plan.trial_available {
                    format!(
                        "Start your {} free trial, no card needed. After it, ${} a month.",
                        trial_length(billing.trial_days()),
                        billing.monthly_price_usd(plan.members)
                    )
                } else {
                    format!(
                        "The subscription is {}. Subscribe with a card to keep using the registry.",
                        subscription.map_or("over", |s| s.status.as_str()).replace('_', " ")
                    )
                };
                format!("{members} members: {works} {action}")
            };
            (false, detail)
        }
    };
    Step {
        id: "plan",
        status: if done { Status::Done } else { Status::Todo },
        warning: None,
        detail: Some(detail),
        action_url: None,
    }
}

/// What the registry can still do while its plan needs action, as the plan step says it: `reads_until` is the date
/// reads stop in the grace period.
fn inactive_standing(standing: Standing, reads_until: &str) -> String {
    match standing {
        Standing::Active => "the registry keeps working.".to_owned(),
        Standing::Grace => format!("builds can read until {reads_until}; publishing is paused."),
        Standing::Lapsed => {
            "the registry has stopped: builds can't read and nobody can publish.".to_owned()
        }
    }
}

/// The storage repository's conventional name, which the pre-filled create link uses.
const STORAGE_REPO_NAME: &str = "crates-store";

/// Creating the storage repository. Our Apps cannot create repositories (that needs administration rights, which
/// could also turn immutable releases off), so the step links to GitHub's create page, pre-filled. It is done once
/// the storage App sees its one repository or one like it among several, or the reader App sees one by the
/// conventional name.
fn storage_repo_step(github: &str, org: &Organization, done: bool) -> Step {
    let mut create = url::Url::parse(&format!("{github}/new")).expect("a valid URL");
    create
        .query_pairs_mut()
        .append_pair("owner", &org.login)
        .append_pair("name", STORAGE_REPO_NAME)
        .append_pair("visibility", "private")
        .append_pair(
            "description",
            "PrivateCrates registry storage: the index and crate releases",
        );
    Step::new(
        "storage_repo",
        done,
        format!(
            "Create {}/{STORAGE_REPO_NAME} (the link fills in the form), or use an existing empty repository: it \
             must hold nothing but PrivateCrates' index and releases.",
            org.login
        ),
    )
    .action(create.to_string())
}

/// The storage repository's `owner/name`, as far as the checklist knows it: the registry's own, else the one
/// repository the storage App sees, else the one the reader App found by the conventional name.
fn known_storage_repo<'a>(
    registered: Option<&'a str>,
    app: &'a StorageApp,
    suggested: Option<&'a Repo>,
) -> Option<&'a str> {
    let seen = match app {
        StorageApp::Installed(seen) => seen.repo().map(|repo| repo.full_name.as_str()),
        _ => None,
    };
    registered
        .or(seen)
        .or_else(|| suggested.map(|repo| repo.full_name.as_str()))
}

/// Turning on immutable releases in the storage repository. Neither App can read the setting (it needs
/// administration rights), so the step is `Unchecked` until a publish, which is refused while it is off, has
/// succeeded. `github` is GitHub's web root without a trailing slash.
fn immutable_releases_step(github: &str, repo: Option<&str>, published: bool) -> Step {
    let whose = repo.map_or_else(
        || "the storage repository's".to_owned(),
        |repo| format!("{repo}'s"),
    );
    Step {
        id: "immutable_releases",
        status: if published {
            Status::Done
        } else {
            Status::Unchecked
        },
        warning: None,
        detail: (!published).then(|| {
            format!(
                "Before your first publish, turn on immutable releases in {whose} Settings → General → Releases, \
                 so published versions can never change. PrivateCrates can't read this setting, so this step is \
                 ticked after your first successful publish; until then, a publish with it off is refused and \
                 no version is published."
            )
        }),
        action_url: repo.map(|repo| format!("{github}/{repo}/settings")),
    }
}

/// The organisation's own name, lowercased (a GitHub login is always a valid slug), unless it is reserved or
/// taken. GitHub logins are unique across users and organisations, so only that login's own account learns whether
/// another organisation holds it.
fn suggested_slug(
    state: &AppState,
    org: &Organization,
    tenant: Option<&Tenant>,
) -> Result<String, ApiError> {
    if let Some(tenant) = tenant {
        return Ok(tenant.slug.clone());
    }
    let slug = org.login.to_ascii_lowercase();
    if is_reserved(&slug) || state.tenants.taken_for(&slug, org.id)? {
        Ok(format!("{slug}-crates"))
    } else {
        Ok(slug)
    }
}

async fn onboarding(
    State(state): State<Arc<AppState>>,
    session: Session,
    Path(org): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let membership = member(&state, &session, &org).await?;
    Ok(Json(onboarding_doc(&state, &membership).await?))
}

/// `accept_terms` is any JSON value, so that a wrong one is refused as not accepting the terms.
#[derive(Deserialize)]
struct SettingsRequest {
    slug: String,
    accept_terms: Option<Value>,
    /// The admin's choice: may developers publish from their own machines? Off unless chosen.
    #[serde(default)]
    allow_manual_publish: bool,
}

#[derive(Deserialize)]
struct TermsRequest {
    accept_terms: Option<Value>,
}

/// Checks that the request accepts the current terms: the admin sends the version they were shown.
fn check_terms(state: &AppState, accept_terms: Option<&Value>) -> Result<(), ApiError> {
    if accept_terms.and_then(Value::as_str) == Some(TERMS_VERSION) {
        Ok(())
    } else {
        Err(ApiError::TermsNotAccepted {
            version: TERMS_VERSION,
            terms_url: state.config.terms_url(),
        })
    }
}

/// Records that the signed-in admin accepted the current terms on behalf of the organisation.
async fn record_terms(
    state: &AppState,
    session: &Session,
    membership: &Membership,
) -> Result<(), ApiError> {
    let org = &membership.organization;
    let statement = records::statement(TERMS_VERSION, &org.login);
    let acceptance = Acceptance {
        org_id: org.id,
        org_login: &org.login,
        user_id: membership.user.id,
        user_login: &membership.user.login,
        version: TERMS_VERSION,
        via: if session.bearer {
            Via::Cli
        } else {
            Via::Website
        },
        statement: &statement,
    };
    Ok(state.terms.accept(&acceptance).await?)
}

/// Sets the organisation's registry up: the admin's acceptance of the terms is recorded, then the storage App
/// creates `privatecrates.toml`, and only creates it. Any later change is the organisation's own pull request.
/// A `billing_email` sent with them is checked before anything is written, and, once the settings have made the
/// organisation's registry, starts its trial when one is available, as accepting the terms does. Once the file is
/// written the request succeeds whatever the trial does; without the email no trial starts here, so that a `/trial`
/// request following it has the email.
async fn settings(
    State(state): State<Arc<AppState>>,
    session: Session,
    Path(org): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let membership = admin(&state, &session, &org).await?;
    let org = &membership.organization;
    if let Some(tenant) = state.tenants.by_org(org.id)? {
        return Err(ApiError::SettingsExist {
            repository: tenant.storage_repo.clone(),
        });
    }
    if state.config.new_registries_paused {
        return Err(ApiError::NewRegistriesPaused);
    }
    let request =
        serde_json::from_slice::<SettingsRequest>(&body).map_err(|_| ApiError::SlugInvalid)?;
    let slug = request.slug;
    if !slug_is_valid(&slug) {
        return Err(ApiError::SlugInvalid);
    }
    if is_reserved(&slug) {
        return Err(ApiError::SlugReserved { slug });
    }
    check_terms(&state, request.accept_terms.as_ref())?;
    let email = optional_billing_email(&body)?;
    let storage_not_ready = || ApiError::StorageNotReady {
        org: org.login.clone(),
    };
    let Storage { token, listing, .. } = storage(&state, &org.login, membership.personal)
        .await?
        .ok_or_else(storage_not_ready)?;
    let repo = storage_repo(&listing).map_err(|_| storage_not_ready())?;
    let registry = state.config.tenant_base_url(&slug);
    let apex = state.config.apex_url();
    let content = format!(
        "# PrivateCrates settings: {apex}/docs/setup. Change them with a pull request.\nslug = \"{slug}\"\n\n\
         # Whether crates may also be published from developers' machines, first versions included. Those versions\n\
         # have no provenance: {apex}/docs/publishing#laptop. When false, crates are published from GitHub Actions.\n\
         # This is the default for every repository.\n\
         allow_manual_publish = {}\n\n\
         # A repository's own setting overrides the default, by its name:\n\
         # [repositories.my-repository]\n\
         # allow_manual_publish = {}\n",
        request.allow_manual_publish, !request.allow_manual_publish
    );
    let message = format!(
        "Create privatecrates.toml\n\nSet up the registry {registry}, requested by {}.\n",
        membership.user.login
    );
    // Recorded first: without the acceptance on record, no registry is created.
    record_terms(&state, &session, &membership).await?;
    let write = FileWrite {
        path: SETTINGS_PATH,
        content: content.as_bytes(),
        // Create only: GitHub refuses the write if the file already exists.
        sha: None,
        message: &message,
    };
    match state
        .gh
        // The default branch: a new storage repository is empty, and this becomes its first commit.
        .put_file(&token, &repo.full_name, None, write)
        .await
    {
        Ok(_) => {}
        Err(GitHubError::Conflict) => {
            return Err(ApiError::SettingsExist {
                repository: repo.full_name.clone(),
            });
        }
        Err(e) => return Err(e.into()),
    }
    log::info!(org_id = org.id, user_id = membership.user.id; "registry set up");
    state.discover_for(Scope::org(org.id)).await?;
    // A trial runs against a registry: settings that made none leave it to `/trial` once corrected settings make one.
    if let (Some(email), Some(_)) = (&email, state.tenants.by_org(org.id)?) {
        start_trial_with_terms(&state, &membership, email).await;
        // The refresh may have started it without the email in between.
        give_the_trial_its_email(&state, &membership, email).await;
    }
    Ok(Json(onboarding_doc(&state, &membership).await?))
}

/// Accepts the current terms for an organisation whose registry exists: set up before the terms, or before their
/// current version. Accepting again records nothing new. An organisation over the free limit, held back without
/// them, starts its trial at once; a `billing_email` sent with them goes to that trial's Stripe customer, so that the
/// reminder before it ends reaches someone.
async fn terms(
    State(state): State<Arc<AppState>>,
    session: Session,
    Path(org): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let membership = admin(&state, &session, &org).await?;
    let accept_terms = serde_json::from_slice::<TermsRequest>(&body)
        .ok()
        .and_then(|r| r.accept_terms);
    check_terms(&state, accept_terms.as_ref())?;
    let email = optional_billing_email(&body)?;
    let org = &membership.organization;
    let Some(tenant) = state.tenants.by_org(org.id)? else {
        return Err(ApiError::NotSetUp {
            org: org.login.clone(),
        });
    };
    record_terms(&state, &session, &membership).await?;
    // The terms are accepted from here on: what follows is billing catching up with them, which the onboarding
    // document reports and nothing in it fails the request.
    if let Some(email) = &email {
        start_trial_with_terms(&state, &membership, email).await;
    }
    state.keep_billing_in_step(&tenant).await;
    if let Some(email) = &email {
        give_the_trial_its_email(&state, &membership, email).await;
    }
    Ok(Json(onboarding_doc(&state, &membership).await?))
}

/// Starts the trial the terms were holding back, with the billing email sent with them. A failure is logged, not
/// returned: another request or the refresh may have started it first, and a trial that Stripe refused now is
/// started by keeping billing in step, then given the email by [`give_the_trial_its_email`].
async fn start_trial_with_terms(state: &AppState, membership: &Membership, email: &str) {
    let org = &membership.organization;
    let plan = state.plan(org.id, &org.login, membership.personal).await;
    if !plan.trial_available {
        return;
    }
    match state
        .billing
        .start_trial(org.id, &org.login, plan.members, Some(email))
        .await
    {
        Ok(()) => {
            log::info!(org_id = org.id, user_id = membership.user.id; "trial started with the terms");
        }
        Err(e) => {
            log::warn!(org_id = org.id, error:% = crate::log_chain::LogChain(&e); "the trial did not start with the terms");
        }
    }
}

/// Sets the billing email sent with the terms on the organisation's subscription when that has none, as a trial
/// started without it does. A failure is logged: the account page then asks for the email again.
async fn give_the_trial_its_email(state: &AppState, membership: &Membership, email: &str) {
    let org = &membership.organization;
    let Some(subscription) = state.billing.subscription(org.id) else {
        return;
    };
    if !subscription.is_active() || !subscription.billing_email_missing() {
        return;
    }
    match state
        .billing
        .set_billing_email(org.id, &org.login, email)
        .await
    {
        Ok(()) => {
            log::info!(org_id = org.id, user_id = membership.user.id; "billing email set with the terms")
        }
        Err(e) => {
            log::warn!(org_id = org.id, error:% = crate::log_chain::LogChain(&e); "setting the billing email with the terms failed")
        }
    }
}

/// A GitHub login is letters, digits and hyphens; anything else must not reach a GitHub API path.
fn is_github_login(login: &str) -> bool {
    !login.is_empty()
        && login.len() <= 39
        && login
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Billing is off during the preview: there is nothing to pay.
fn billing_on(state: &AppState) -> Result<(), ApiError> {
    if state.billing.preview() {
        Err(ApiError::BillingPreview)
    } else {
        Ok(())
    }
}

/// Personal accounts are always free: there is nothing to pay for.
fn not_personal(membership: &Membership) -> Result<(), ApiError> {
    if membership.personal {
        Err(ApiError::PersonalAccountFree {
            account: membership.organization.login.clone(),
        })
    } else {
        Ok(())
    }
}

/// Billing is under the terms: no trial, subscription or portal until an admin of the organisation has accepted
/// them.
async fn require_terms(state: &AppState, org: &Organization) -> Result<(), ApiError> {
    if state.terms.accepted(org.id).await {
        Ok(())
    } else {
        Err(ApiError::BillingTermsRequired {
            org: org.login.clone(),
            version: TERMS_VERSION,
            terms_url: state.config.terms_url(),
            account_url: state.config.account_url(&org.login),
        })
    }
}

async fn checkout(
    State(state): State<Arc<AppState>>,
    session: Session,
    Path(org): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let membership = admin(&state, &session, &org).await?;
    billing_on(&state)?;
    not_personal(&membership)?;
    let org = &membership.organization;
    require_terms(&state, org).await?;
    let back = state.config.account_url(&org.login);
    let url = state
        .billing
        .checkout(
            org.id,
            &org.login,
            state.members(org.id, &org.login).await,
            &format!("{back}&checkout=success"),
            &back,
        )
        .await?;
    Ok(Json(json!({ "url": url })))
}

#[derive(Deserialize)]
struct BillingEmailRequest {
    billing_email: Option<String>,
}

/// The `{"billing_email": …}` of a request body, checked. It is kept by Stripe, and never logged.
fn billing_email(body: &[u8]) -> Result<String, ApiError> {
    serde_json::from_slice::<BillingEmailRequest>(body)
        .ok()
        .and_then(|r| r.billing_email)
        .map(|e| e.trim().to_owned())
        .filter(|e| billing::email_is_valid(e))
        .ok_or(ApiError::BillingEmailInvalid)
}

/// The `billing_email` of a request body that may leave it out or send `null`, checked when it is there.
fn optional_billing_email(body: &[u8]) -> Result<Option<String>, ApiError> {
    let sent = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|doc| doc.get("billing_email").cloned())
        .is_some_and(|email| !email.is_null());
    sent.then(|| billing_email(body)).transpose()
}

/// Starts the organisation's no-card trial. The billing email is required, so that Stripe's reminder before the
/// trial ends reaches someone.
async fn trial(
    State(state): State<Arc<AppState>>,
    session: Session,
    Path(org): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let membership = admin(&state, &session, &org).await?;
    billing_on(&state)?;
    not_personal(&membership)?;
    let org = &membership.organization;
    require_terms(&state, org).await?;
    let email = billing_email(&body)?;
    state
        .billing
        .start_trial(
            org.id,
            &org.login,
            state.members(org.id, &org.login).await,
            Some(&email),
        )
        .await?;
    log::info!(org_id = org.id, user_id = membership.user.id; "trial requested");
    Ok(Json(onboarding_doc(&state, &membership).await?))
}

/// Sets the billing email of an organisation that has a subscription, such as a trial started automatically when it
/// grew past the free limit, which has none.
async fn set_billing_email(
    State(state): State<Arc<AppState>>,
    session: Session,
    Path(org): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let membership = admin(&state, &session, &org).await?;
    billing_on(&state)?;
    not_personal(&membership)?;
    let org = &membership.organization;
    let email = billing_email(&body)?;
    state
        .billing
        .set_billing_email(org.id, &org.login, &email)
        .await?;
    log::info!(org_id = org.id, user_id = membership.user.id; "billing email set");
    Ok(Json(onboarding_doc(&state, &membership).await?))
}

async fn portal(
    State(state): State<Arc<AppState>>,
    session: Session,
    Path(org): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let membership = admin(&state, &session, &org).await?;
    billing_on(&state)?;
    not_personal(&membership)?;
    let org = &membership.organization;
    require_terms(&state, org).await?;
    let url = state
        .billing
        .portal(org.id, &org.login, &state.config.account_url(&org.login))
        .await?;
    Ok(Json(json!({ "url": url })))
}

/// Every error the registry and the account API can return, for the documentation's error reference.
async fn errors() -> Json<Vec<Value>> {
    Json(
        apollo_errors::error_catalog()
            .into_iter()
            .filter(|e| e.type_name == "ApiError")
            .flat_map(|e| e.variants)
            .map(|v| {
                json!({ "code": v.code.default, "message": v.message, "http_status": v.http_status.as_u16() })
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::{Account, RepositorySelection};

    const GITHUB: &str = "https://github.example";

    fn repo(name: &str) -> Repo {
        Repo {
            id: 1,
            name: name.into(),
            full_name: format!("acme/{name}"),
            owner: Account {
                login: "acme".into(),
                id: 7,
                kind: None,
            },
            default_branch: "main".into(),
            permissions: None,
        }
    }

    fn installed(names: &[&str]) -> StorageApp {
        StorageApp::Installed(StorageSeen {
            installation_id: 42,
            listing: InstallationRepos {
                selection: RepositorySelection::Selected,
                repos: names.iter().map(|name| repo(name)).collect(),
            },
            lookalike: None,
        })
    }

    /// An account whose reader App is installed, and nothing more, as its admin sees it.
    fn setup<'a>(
        org: &'a Organization,
        storage_app: &'a StorageApp,
        suggested: Option<&'a Repo>,
    ) -> Setup<'a> {
        Setup {
            org,
            personal: false,
            admin: true,
            reader: true,
            storage_app,
            suggested,
            registered: None,
            published: false,
            settings_problem: None,
            storage_readers: &StorageReaders::Unknown,
        }
    }

    #[test]
    fn each_half_done_state_names_its_next_step() {
        let links = Links {
            github: GITHUB,
            storage_app_slug: "privatecrates-storage",
        };
        let reader_install = format!("{GITHUB}/apps/privatecrates-reader/installations/new");
        let account = |id, login: &str| Organization {
            id,
            login: login.into(),
            avatar_url: None,
        };
        let (acme, alice) = (account(7, "acme"), account(9, "alice"));
        let store = repo("crates-store");
        let several = StorageApp::Installed(StorageSeen {
            installation_id: 42,
            listing: InstallationRepos {
                selection: RepositorySelection::Selected,
                repos: vec![repo("web"), repo("crates-store")],
            },
            lookalike: Some(repo("crates-store")),
        });
        let create = format!(
            "{GITHUB}/new?owner=acme&name=crates-store&visibility=private&description=PrivateCrates+registry+\
             storage%3A+the+index+and+crate+releases"
        );
        let create_detail = "Create acme/crates-store (the link fills in the form), or use an existing empty \
                             repository: it must hold nothing but PrivateCrates' index and releases.";
        let install_detail = "Install the storage App on the storage repository only.";
        let ask = "Only admins of acme can do this; ask one of them.";
        // (case, the setup, the next step's id, warning, detail and link)
        type Case<'a> = (
            &'a str,
            Setup<'a>,
            &'a str,
            Option<&'a str>,
            &'a str,
            String,
        );
        let cases: [Case; 5] = [
            (
                "the reader App only",
                setup(&acme, &StorageApp::NotInstalled, None),
                "storage_repo",
                None,
                create_detail,
                create.clone(),
            ),
            (
                "the storage repository made, no storage App",
                setup(&acme, &StorageApp::NotInstalled, Some(&store)),
                "storage_app",
                None,
                install_detail,
                format!(
                    "{GITHUB}/apps/privatecrates-storage/installations/new/permissions?suggested_target_id=7&\
                     repository_ids[]=1&state=acme"
                ),
            ),
            (
                "a personal account, the same",
                Setup {
                    personal: true,
                    ..setup(&alice, &StorageApp::NotInstalled, Some(&store))
                },
                "storage_app",
                None,
                install_detail,
                format!(
                    "{GITHUB}/apps/privatecrates-storage/installations/new/permissions?suggested_target_id=9&\
                     repository_ids[]=1&state=alice"
                ),
            ),
            (
                "the storage App on several repositories",
                setup(&acme, &several, None),
                "storage_app",
                Some(
                    "The storage App can see 2 repositories. It has write access, so it must see the storage \
                     repository alone.",
                ),
                "Open the installation's settings, choose Repository access → Only select repositories, and \
                 select only acme/crates-store.",
                format!("{GITHUB}/organizations/acme/settings/installations/42"),
            ),
            (
                "not an admin",
                Setup {
                    admin: false,
                    ..setup(&acme, &StorageApp::NotInstalled, None)
                },
                "storage_repo",
                None,
                ask,
                create,
            ),
        ];
        for (case, setup, id, warning, detail, action) in cases {
            let admin = setup.admin;
            let plan = Step::new("plan", true, "");
            let steps = checklist(&links, &reader_install, setup, plan);
            let ids: Vec<_> = steps.iter().map(|step| step.id).collect();
            assert_eq!(
                ids,
                [
                    "reader_app",
                    "storage_repo",
                    "storage_app",
                    "storage_access",
                    "settings",
                    "plan",
                    "immutable_releases"
                ],
                "{case}"
            );
            let mut open = steps
                .iter()
                .filter(|step| matches!(step.status, Status::Todo | Status::Blocked));
            let next = open.next().unwrap();
            assert_eq!(next.id, id, "{case}");
            assert_eq!(next.warning.as_deref(), warning, "{case}");
            assert_eq!(next.detail.as_deref(), Some(detail), "{case}");
            assert_eq!(next.action_url.as_deref(), Some(action.as_str()), "{case}");
            if !admin {
                for step in open {
                    assert_eq!(step.detail.as_deref(), Some(ask), "{case}: {}", step.id);
                }
            }
        }
    }

    #[test]
    fn the_state_is_the_login_query_escaped() {
        let install = "https://github.example/apps/privatecrates-storage/installations/new";
        assert_eq!(with_state(install, "acme"), format!("{install}?state=acme"));
        assert_eq!(
            with_state(
                &format!("{install}/permissions?repository_ids[]=5"),
                "a c&d=e#f"
            ),
            format!("{install}/permissions?repository_ids[]=5&state=a+c%26d%3De%23f")
        );
    }

    #[test]
    fn inactive_plan_says_what_still_works() {
        for (standing, want) in [
            (Standing::Active, "the registry keeps working."),
            (
                Standing::Grace,
                "builds can read until 2027-01-05; publishing is paused.",
            ),
            (
                Standing::Lapsed,
                "the registry has stopped: builds can't read and nobody can publish.",
            ),
        ] {
            assert_eq!(
                inactive_standing(standing, "2027-01-05"),
                want,
                "{standing:?}"
            );
        }
    }

    #[test]
    fn immutable_releases_step_is_unchecked_until_published() {
        let suggested = repo("crates-store");
        // (case, the registry's repository, the storage App, the reader App's find, the repository named)
        type Case<'a> = (
            &'a str,
            Option<&'a str>,
            StorageApp,
            Option<&'a Repo>,
            Option<&'a str>,
        );
        let cases: [Case; 6] = [
            (
                "the registry's",
                Some("acme/store"),
                StorageApp::Registered,
                None,
                Some("acme/store"),
            ),
            (
                "the storage App's one repository, before the reader App's find",
                None,
                installed(&["own-store"]),
                Some(&suggested),
                Some("acme/own-store"),
            ),
            (
                "the storage App sees several: the reader App's find",
                None,
                installed(&["a", "b"]),
                Some(&suggested),
                Some("acme/crates-store"),
            ),
            (
                "the reader App's find",
                None,
                StorageApp::NotInstalled,
                Some(&suggested),
                Some("acme/crates-store"),
            ),
            (
                "the storage App sees none",
                None,
                installed(&[]),
                None,
                None,
            ),
            ("nothing known", None, StorageApp::NotInstalled, None, None),
        ];
        for (case, registered, app, suggested, want) in cases {
            let known = known_storage_repo(registered, &app, suggested);
            assert_eq!(known, want, "{case}");

            let step = immutable_releases_step(GITHUB, known, false);
            assert_eq!(step.id, "immutable_releases");
            assert_eq!(step.status, Status::Unchecked, "{case}");
            let whose = want.map_or("the storage repository's".to_owned(), |r| format!("{r}'s"));
            assert_eq!(
                step.detail.as_deref(),
                Some(
                    format!(
                        "Before your first publish, turn on immutable releases in {whose} Settings → General → \
                         Releases, so published versions can never change. PrivateCrates can't read this \
                         setting, so this step is ticked after your first successful publish; until then, a \
                         publish with it off is refused and no version is published."
                    )
                    .as_str()
                ),
                "{case}"
            );
            assert_eq!(
                step.action_url,
                want.map(|r| format!("{GITHUB}/{r}/settings")),
                "{case}"
            );

            let step = immutable_releases_step(GITHUB, known, true);
            assert_eq!(step.status, Status::Done, "{case}");
            assert_eq!(step.detail, None, "{case}");
        }
    }

    #[test]
    fn settings_that_parse_are_one_problem_whatever_kept_the_registry_from_them() {
        assert_eq!(
            settings_problem("globex/crates-store", b"slug = \"globex\"\nunknown = 1\n"),
            "privatecrates.toml is invalid at line 2. Fix it with a pull request to globex/crates-store."
        );
        assert_eq!(
            settings_problem("globex/crates-store", b"slug = \"acme\"\n"),
            "The registry name acme in privatecrates.toml couldn't be set up for this organisation. Choose another \
         registry name with a pull request to globex/crates-store, or write to contact@privatecrates.dev to keep \
         this one."
        );
    }
}
