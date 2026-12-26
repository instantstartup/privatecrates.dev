//! GitHub webhooks (SPEC §7), from both Apps, served on the website's host.
//!
//! They keep tenants, permission caches and storage snapshots current without waiting for TTLs. They are an
//! optimisation: GitHub does not guarantee delivery, so the TTLs remain the upper bound on staleness.

use std::{
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use axum::{
    Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::post,
};
use bytes::Bytes;
use hmac::{Hmac, KeyInit, Mac};
use serde::Deserialize;
use sha2::Sha256;

use crate::{
    AppState,
    error::ApiError,
    github,
    tenant::{NotDiscovered, SETTINGS_PATH, Scope, Tenant},
};

pub fn routes() -> Router<Arc<AppState>> {
    Router::new().route("/webhooks/github", post(github))
}

/// Delivery IDs handled in the last hour: GitHub may deliver an event more than once.
pub fn deliveries() -> moka::future::Cache<String, ()> {
    moka::future::Cache::builder()
        .max_capacity(100_000)
        .time_to_live(Duration::from_secs(60 * 60))
        .build()
}

/// Deliveries refused since the server started, for `/api/status`: how many, and when the last one came (Unix
/// seconds). Nothing about who sent them.
#[derive(Default)]
pub struct Refusals(Mutex<RefusalCount>);

/// What [`Refusals`] has counted so far.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RefusalCount {
    pub count: u64,
    /// When the last refused delivery came, in Unix seconds; `None` before the first.
    pub last_at_secs: Option<u64>,
}

impl Refusals {
    fn record(&self, now_secs: u64) {
        let mut refusals = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        refusals.count += 1;
        refusals.last_at_secs = Some(now_secs);
    }

    pub fn snapshot(&self) -> RefusalCount {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// GitHub's event type as it may be logged: the header is outside input, so anything but a short lowercase name is
/// logged as `unrecognised`.
fn event_label(header: Option<&str>) -> &str {
    match header {
        Some(event)
            if (1..=64).contains(&event.len())
                && event.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') =>
        {
            event
        }
        _ => "unrecognised",
    }
}

/// The log message for a refused delivery, and the variable an operator should check when one could be the cause:
/// `WEBHOOK_SECRET` for a signature refusal, none for an unreadable body, whose signature verified. `None` when the
/// error is not a refusal. Static text only: a payload error's reason can quote the payload.
fn refusal_message(err: &ApiError) -> Option<(&'static str, Option<&'static str>)> {
    const SECRET: Option<&str> = Some("WEBHOOK_SECRET");
    match err {
        ApiError::WebhookSignatureInvalid => Some((
            "refused a GitHub webhook delivery: its signature matches none of WEBHOOK_SECRET's values",
            SECRET,
        )),
        ApiError::WebhooksNotConfigured => Some((
            "refused a GitHub webhook delivery: WEBHOOK_SECRET is not set",
            SECRET,
        )),
        ApiError::WebhookPayloadInvalid { .. } => {
            Some(("refused a GitHub webhook delivery: unreadable body", None))
        }
        _ => None,
    }
}

async fn github(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    let event = event_label(header("x-github-event"));
    // Counts and logs `err` when it refuses the delivery, answering whether it did.
    let refused = |err: &ApiError| {
        let Some((message, check)) = refusal_message(err) else {
            return false;
        };
        state.webhook_refusals.record(github::now_secs());
        match check {
            Some(check) => log::warn!(event, check; "{message}"),
            None => log::warn!(event; "{message}"),
        }
        true
    };
    if let Err(err) = verify(&state.config.webhook_secrets, &headers, &body) {
        refused(&err);
        return Err(err);
    }
    let delivery = header("x-github-delivery").map(str::to_owned);
    let duplicate = delivery
        .as_ref()
        .is_some_and(|id| state.webhook_deliveries.contains_key(id));
    if duplicate {
        log::info!(event, duplicate = true; "accepted a GitHub webhook delivery");
        return Ok(StatusCode::NO_CONTENT);
    }
    let handled = handle(&state, header("x-github-event").unwrap_or_default(), &body).await;
    // One line per delivery: a failure to handle it that is not a refusal leaves the delivery accepted.
    match &handled {
        Err(err) if refused(err) => {}
        _ => log::info!(event, duplicate = false; "accepted a GitHub webhook delivery"),
    }
    handled?;
    // Recorded only once handled, so that a redelivery of a failed event is not ignored.
    if let Some(id) = delivery {
        state.webhook_deliveries.insert(id, ()).await;
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Checks `X-Hub-Signature-256`: an HMAC-SHA256 of the body with one of the webhook secrets (each App has its own),
/// compared in constant time.
fn verify(secrets: &[Vec<u8>], headers: &HeaderMap, body: &[u8]) -> Result<(), ApiError> {
    if secrets.is_empty() {
        return Err(ApiError::WebhooksNotConfigured);
    }
    let signature = headers
        .get("x-hub-signature-256")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("sha256="))
        .and_then(|v| hex::decode(v).ok())
        .ok_or(ApiError::WebhookSignatureInvalid)?;
    let signed_with = |secret: &Vec<u8>| {
        let mut mac =
            Hmac::<Sha256>::new_from_slice(secret).expect("HMAC takes keys of any length");
        mac.update(body);
        mac.verify_slice(&signature).is_ok()
    };
    if secrets.iter().any(signed_with) {
        Ok(())
    } else {
        Err(ApiError::WebhookSignatureInvalid)
    }
}

/// The parts of a payload we use. Which are present depends on the event.
#[derive(Deserialize)]
struct Payload {
    action: Option<String>,
    installation: Option<Installation>,
    organization: Option<Id>,
    /// `organization` events: the member added or removed.
    membership: Option<OrgMembership>,
    /// `membership` (team) and `member` (collaborator) events: the user.
    member: Option<Id>,
    /// Who caused the event; for `github_app_authorization`, the user who revoked it.
    sender: Option<Id>,
    repository: Option<Repository>,
    #[serde(rename = "ref")]
    git_ref: Option<String>,
    /// `push` events: the commits pushed, with the files each changed.
    #[serde(default)]
    commits: Vec<PushCommit>,
}

#[derive(Deserialize)]
struct Id {
    id: u64,
}

#[derive(Deserialize)]
struct Installation {
    id: u64,
    /// `installation` and `installation_repositories` events: the organisation or user that installed the App.
    account: Option<Id>,
}

#[derive(Deserialize)]
struct Repository {
    id: u64,
    default_branch: Option<String>,
    owner: Option<Id>,
}

#[derive(Deserialize)]
struct PushCommit {
    #[serde(default)]
    added: Vec<String>,
    #[serde(default)]
    modified: Vec<String>,
    #[serde(default)]
    removed: Vec<String>,
}

#[derive(Deserialize)]
struct OrgMembership {
    user: Option<Id>,
}

impl Payload {
    /// The user whose access an event changed.
    fn user(&self, event: &str) -> Option<u64> {
        match event {
            "organization" => self.membership.as_ref()?.user.as_ref().map(|u| u.id),
            "membership" | "member" => self.member.as_ref().map(|u| u.id),
            "github_app_authorization" => self.sender.as_ref().map(|u| u.id),
            _ => None,
        }
    }

    /// Whether a push to a storage repository no organisation is served from calls for discovery: it is to the
    /// repository's default branch and changes `privatecrates.toml`, so it may fix the settings that kept the
    /// organisation from being served. Anything the payload leaves out counts as no.
    fn unserved_push_rediscovers(&self) -> bool {
        let default_branch = self
            .repository
            .as_ref()
            .and_then(|r| r.default_branch.as_deref());
        let pushed_branch = self
            .git_ref
            .as_deref()
            .and_then(|r| r.strip_prefix("refs/heads/"));
        let on_default_branch = default_branch.is_some() && pushed_branch == default_branch;
        on_default_branch
            && self.commits.iter().any(|c| {
                c.added
                    .iter()
                    .chain(&c.modified)
                    .chain(&c.removed)
                    .any(|path| path == SETTINGS_PATH)
            })
    }

    /// The account the event is about: the one the installation belongs to, else the owner of the repository, else the
    /// organisation. GitHub names the installation's account only in `installation` and `installation_repositories`
    /// events.
    fn account_id(&self) -> Option<u64> {
        let installed = self.installation.as_ref().and_then(|i| i.account.as_ref());
        let owner = self.repository.as_ref().and_then(|r| r.owner.as_ref());
        installed
            .or(owner)
            .or(self.organization.as_ref())
            .map(|account| account.id)
    }

    /// What a discovery the event calls for loads: the event's account; every organisation when the payload names
    /// none.
    fn discovery_scope(&self) -> Scope {
        self.account_id().map_or(Scope::All, Scope::org)
    }

    /// The tenant of the App installation that sent the event.
    fn tenant(&self, state: &AppState) -> Result<Option<Arc<Tenant>>, NotDiscovered> {
        let Some(installation) = self.installation.as_ref().map(|i| i.id) else {
            return Ok(None);
        };
        Ok(state.tenants.all()?.into_iter().find(|t| {
            t.reader_installation == installation || t.storage_installation == installation
        }))
    }
}

async fn handle(state: &AppState, event: &str, body: &[u8]) -> Result<(), ApiError> {
    let payload = || read_payload(state, body);
    match event {
        // An App was installed, removed, suspended or given other repositories: the tenant may have appeared,
        // gone or changed, and so may what its users can see.
        "installation" | "installation_repositories" => {
            let payload = payload().await?;
            if let Some(tenant) = payload.tenant(state)? {
                state
                    .permissions
                    .forget_installation(tenant.reader_installation)
                    .await;
            }
            state.discover_for(payload.discovery_scope()).await?;
        }
        "organization" | "membership" | "member" | "github_app_authorization" => {
            let payload = payload().await?;
            if let Some(user) = payload.user(event) {
                let installation = payload.tenant(state)?.map(|t| t.reader_installation);
                state.permissions.forget_user(user, installation).await;
            }
            if event == "organization" {
                member_count_changed(state, &payload).await?;
            }
        }
        // Team access, repository renames, transfers, deletions and visibility changes can change what anyone in
        // the tenant can read. Owners files are not rewritten: their `repository_id` is authoritative, and an
        // owning repository deleted or moved out is handled when reading (SPEC §6.2).
        "team" | "repository" => {
            if let Some(tenant) = payload().await?.tenant(state)? {
                state
                    .permissions
                    .forget_installation(tenant.reader_installation)
                    .await;
            }
        }
        "push" => {
            let payload = payload().await?;
            let pushed = payload.repository.as_ref().map(|r| r.id);
            let Some(tenant) = state
                .tenants
                .all()?
                .into_iter()
                .find(|t| pushed == Some(t.storage_repo_id))
            else {
                // Only the storage App, installed on storage repositories alone, receives pushes: this one is to an
                // organisation's storage repository that is not served, perhaps for settings that did not load.
                if payload.unserved_push_rediscovers() {
                    state.discover_for(payload.discovery_scope()).await?;
                }
                return Ok(());
            };
            if payload.git_ref != Some(format!("refs/heads/{}", tenant.branch)) {
                return Ok(());
            }
            let settings = tenant.file_sha(SETTINGS_PATH);
            tenant.refresh(&state.gh, &state.blobs).await?;
            state.compliance.invalidate(tenant.storage_repo_id).await;
            // A changed slug or other setting takes effect only through discovery.
            if tenant.file_sha(SETTINGS_PATH) != settings {
                state.discover_for(Scope::org(tenant.org_id)).await?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Reads a delivery's payload. Whatever the event says changed, the set-up checklist reads its account from GitHub
/// again.
async fn read_payload(state: &AppState, body: &[u8]) -> Result<Payload, ApiError> {
    let payload =
        serde_json::from_slice::<Payload>(body).map_err(|e| ApiError::WebhookPayloadInvalid {
            reason: e.to_string(),
        })?;
    if let Some(account) = payload.account_id() {
        state.setup_views.forget(account);
    }
    Ok(payload)
}

/// Drops an organisation's cached member count as members join and leave (invitations do not count until
/// accepted), so it is read again from GitHub, and starts the trial of a tenant that has just grown past the free
/// limit.
async fn member_count_changed(state: &AppState, payload: &Payload) -> Result<(), ApiError> {
    if !matches!(
        payload.action.as_deref(),
        Some("member_added" | "member_removed")
    ) {
        return Ok(());
    }
    let Some(org) = &payload.organization else {
        return Ok(());
    };
    state.members.forget(org.id).await;
    if let Some(tenant) = state.tenants.by_org(org.id)? {
        state.keep_billing_in_step(&tenant).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn signed(secret: &[u8], body: &[u8]) -> HeaderMap {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret).unwrap();
        mac.update(body);
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-hub-signature-256",
            HeaderValue::from_str(&format!(
                "sha256={}",
                hex::encode(mac.finalize().into_bytes())
            ))
            .unwrap(),
        );
        headers
    }

    #[test]
    fn signatures() {
        let body = br#"{"zen":"Keep it logically awesome."}"#;
        let headers = signed(b"secret", body);
        let secret = [b"secret".to_vec()];
        assert!(verify(&secret, &headers, body).is_ok());
        assert!(matches!(
            verify(&[b"other".to_vec()], &headers, body),
            Err(ApiError::WebhookSignatureInvalid)
        ));
        assert!(matches!(
            verify(&secret, &headers, b"{}"),
            Err(ApiError::WebhookSignatureInvalid)
        ));
        assert!(matches!(
            verify(&secret, &HeaderMap::new(), body),
            Err(ApiError::WebhookSignatureInvalid)
        ));
        assert!(matches!(
            verify(&[], &headers, body),
            Err(ApiError::WebhooksNotConfigured)
        ));
    }

    #[test]
    fn each_app_signs_with_its_own_secret() {
        let body = b"{}";
        let secrets = [b"reader".to_vec(), b"storage".to_vec()];
        assert!(verify(&secrets, &signed(b"reader", body), body).is_ok());
        assert!(verify(&secrets, &signed(b"storage", body), body).is_ok());
        assert!(matches!(
            verify(&secrets, &signed(b"other", body), body),
            Err(ApiError::WebhookSignatureInvalid)
        ));
    }

    #[test]
    fn the_affected_user_depends_on_the_event() {
        let payload: Payload = serde_json::from_str(
            r#"{"action":"member_removed","membership":{"user":{"id":7}},"sender":{"id":1}}"#,
        )
        .unwrap();
        assert_eq!(payload.user("organization"), Some(7));
        let payload: Payload =
            serde_json::from_str(r#"{"action":"removed","member":{"id":8},"sender":{"id":1}}"#)
                .unwrap();
        assert_eq!(payload.user("membership"), Some(8));
        assert_eq!(payload.user("member"), Some(8));
        let payload: Payload =
            serde_json::from_str(r#"{"action":"revoked","sender":{"id":9}}"#).unwrap();
        assert_eq!(payload.user("github_app_authorization"), Some(9));
        assert_eq!(payload.user("team"), None);
    }

    #[test]
    fn a_discovery_an_event_calls_for_loads_the_account_it_names() {
        for (body, scope) in [
            (
                r#"{"installation":{"id":1,"account":{"id":7}},"repository":{"id":2,"owner":{"id":8}}}"#,
                Scope::org(7),
            ),
            (
                r#"{"installation":{"id":1},"repository":{"id":2,"owner":{"id":8}}}"#,
                Scope::org(8),
            ),
            (
                r#"{"installation":{"id":1},"repository":{"id":2,"owner":{"id":8}},"organization":{"id":9}}"#,
                Scope::org(8),
            ),
            (
                r#"{"installation":{"id":1},"organization":{"id":9}}"#,
                Scope::org(9),
            ),
            (
                r#"{"installation":{"id":1},"repository":{"id":2}}"#,
                Scope::All,
            ),
            (r#"{}"#, Scope::All),
        ] {
            let payload: Payload = serde_json::from_str(body).unwrap();
            assert_eq!(payload.discovery_scope(), scope, "{body}");
        }
    }

    #[test]
    fn an_unserved_push_rediscovers_only_when_it_changes_the_settings_on_the_default_branch() {
        let repository = r#""repository":{"id":5,"default_branch":"main"}"#;
        for (case, json, rediscovers) in [
            (
                "modifies the settings",
                format!(
                    r#"{{"ref":"refs/heads/main",{repository},"commits":[{{"modified":["index/st/or/story_engine"]}},{{"modified":["privatecrates.toml"]}}]}}"#
                ),
                true,
            ),
            (
                "adds the settings",
                format!(
                    r#"{{"ref":"refs/heads/main",{repository},"commits":[{{"added":["privatecrates.toml"],"modified":[],"removed":[]}}]}}"#
                ),
                true,
            ),
            (
                "another branch",
                format!(
                    r#"{{"ref":"refs/heads/draft",{repository},"commits":[{{"modified":["privatecrates.toml"]}}]}}"#
                ),
                false,
            ),
            (
                "a tag named like the default branch",
                format!(
                    r#"{{"ref":"refs/tags/main",{repository},"commits":[{{"modified":["privatecrates.toml"]}}]}}"#
                ),
                false,
            ),
            (
                "index files only",
                format!(
                    r#"{{"ref":"refs/heads/main",{repository},"commits":[{{"added":["index/st/or/story_engine"],"modified":["owners/story_engine.toml"]}}]}}"#
                ),
                false,
            ),
            (
                "no commits",
                format!(r#"{{"ref":"refs/heads/main",{repository}}}"#),
                false,
            ),
            (
                "no default branch",
                r#"{"ref":"refs/heads/main","repository":{"id":5},"commits":[{"modified":["privatecrates.toml"]}]}"#.to_owned(),
                false,
            ),
        ] {
            let payload: Payload = serde_json::from_str(&json).unwrap();
            assert_eq!(payload.unserved_push_rediscovers(), rediscovers, "{case}");
        }
    }

    #[test]
    fn only_short_lowercase_event_types_are_logged() {
        for event in ["installation_repositories", "organization"] {
            assert_eq!(event_label(Some(event)), event);
        }
        let long = "a".repeat(65);
        for header in [
            None,
            Some(""),
            Some("Org Name"),
            Some(long.as_str()),
            Some("organización"),
        ] {
            assert_eq!(event_label(header), "unrecognised", "{header:?}");
        }
        assert_eq!(event_label(Some(&"a".repeat(64))), "a".repeat(64));
    }

    #[test]
    fn each_refusal_has_a_static_message_and_signature_refusals_name_the_secret() {
        for (err, says, check) in [
            (
                ApiError::WebhookSignatureInvalid,
                "signature matches none of WEBHOOK_SECRET's values",
                Some("WEBHOOK_SECRET"),
            ),
            (
                ApiError::WebhooksNotConfigured,
                "WEBHOOK_SECRET is not set",
                Some("WEBHOOK_SECRET"),
            ),
            (
                ApiError::WebhookPayloadInvalid {
                    reason: "expected value at line 1 column 1 near \"acme\"".into(),
                },
                "unreadable body",
                None,
            ),
        ] {
            let (message, checks) = refusal_message(&err).unwrap();
            assert!(message.ends_with(says), "{message}");
            assert_eq!(checks, check, "{message}");
            assert!(
                !message.contains('{') && !message.contains("acme"),
                "{message}"
            );
        }
        assert_eq!(refusal_message(&ApiError::IndexContention), None);
    }

    #[test]
    fn refusals_count_and_keep_the_last_time() {
        let refusals = Refusals::default();
        assert_eq!(
            refusals.snapshot(),
            RefusalCount {
                count: 0,
                last_at_secs: None
            }
        );
        refusals.record(1_000);
        refusals.record(2_000);
        assert_eq!(
            refusals.snapshot(),
            RefusalCount {
                count: 2,
                last_at_secs: Some(2_000)
            }
        );
    }
}
