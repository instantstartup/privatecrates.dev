//! Starting while GitHub refuses one of our Apps or does not answer: the website and `/healthz` serve, registries
//! answer 503 until tenants are discovered, and a later discovery recovers with no restart.

mod common;

use common::{Harness, error_code};
use privatecrates_common::TERMS_VERSION;
use privatecrates_server::{
    config::Config,
    discovery::Readiness,
    github::{AppKind, GitHubError},
};
use privatecrates_testkit::{FakeGitHub, READER_APP_ID, STORAGE_APP_ID};
use serde_json::json;

/// A website directory with a home page.
fn website() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("index.html"),
        "<!doctype html><title>Home</title>",
    )
    .unwrap();
    dir
}

/// Starts with the website served and `prepare` applied, returning the first discovery's outcome.
async fn start(
    site: &tempfile::TempDir,
    prepare: impl FnOnce(&FakeGitHub, &mut Config),
) -> (Harness, Result<(), GitHubError>) {
    let dir = site.path().to_owned();
    Harness::start_prepared(|fake, config| {
        config.website_dir = Some(dir);
        prepare(fake, config);
    })
    .await
}

/// What a server that has not discovered its tenants answers: `/healthz` says why, the website serves, and every
/// registry name, real or not, answers the same 503, even to a member's token.
async fn assert_not_ready(h: &Harness, readiness: Readiness, health: &str) {
    assert_eq!(*h.state.readiness.subscribe().borrow(), readiness);

    let response = h.client.get(h.apex("/healthz")).send().await.unwrap();
    assert_eq!(response.status(), 503);
    assert_eq!(response.text().await.unwrap(), health);

    let response = h.client.get(h.apex("/")).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert!(
        response
            .text()
            .await
            .unwrap()
            .contains("<title>Home</title>")
    );

    let repo = h.repo("story-engine");
    let member = h.fake.add_user("alice", "ghu_", &[(repo, false)]);
    for base in [h.base(), format!("http://globex.localhost:{}", h.port)] {
        let response = h
            .client
            .get(format!("{base}/index/config.json"))
            .header("Authorization", &member)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 503, "{base}");
        assert_eq!(error_code(response).await, "github::app_unavailable");
    }
}

async fn refused_at_start(app_id: u64, app: AppKind) {
    let site = website();
    let (h, discovered) = start(&site, |fake, _| fake.set_app_refused(app_id, true)).await;
    assert!(
        matches!(discovered, Err(GitHubError::AppRefused { app: refused }) if refused == app),
        "{discovered:?}"
    );
    assert_not_ready(
        &h,
        Readiness::Refused(app),
        &format!("GitHub refused the {app} App"),
    )
    .await;
}

#[tokio::test]
async fn the_reader_app_refused_at_start() {
    refused_at_start(READER_APP_ID, AppKind::Reader).await;
}

#[tokio::test]
async fn the_storage_app_refused_at_start() {
    refused_at_start(STORAGE_APP_ID, AppKind::Storage).await;
}

#[tokio::test]
async fn github_unreachable_at_start() {
    // A port nobody listens on once the listener is dropped.
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let api = format!("http://{}", closed.local_addr().unwrap());
    drop(closed);
    let site = website();
    let (h, discovered) = start(&site, |_, config| config.github_api = api.parse().unwrap()).await;
    assert!(
        matches!(discovered, Err(GitHubError::Http { .. })),
        "{discovered:?}"
    );
    assert_not_ready(
        &h,
        Readiness::Failed,
        "tenant discovery failed; see the log",
    )
    .await;
}

#[tokio::test]
async fn recovers_once_github_accepts_the_app() {
    let site = website();
    let (h, discovered) = start(&site, |fake, _| fake.set_app_refused(READER_APP_ID, true)).await;
    assert!(discovered.is_err());

    h.fake.set_app_refused(READER_APP_ID, false);
    h.state.discover().await.unwrap();

    assert_eq!(*h.state.readiness.subscribe().borrow(), Readiness::Ready);
    let response = h.client.get(h.apex("/healthz")).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.text().await.unwrap(), "ok");
    let repo = h.repo("story-engine");
    let member = h.fake.add_user("alice", "ghu_", &[(repo, false)]);
    let response = h.get("/index/config.json", Some(&member)).await;
    assert_eq!(response.status(), 200);
}

#[tokio::test]
async fn onboarding_while_the_storage_app_is_refused() {
    let site = website();
    let (h, _) = start(&site, |fake, _| fake.set_app_refused(STORAGE_APP_ID, true)).await;
    let token = h.fake.add_user("alice", "ghu_", &[]);
    h.fake.add_member(&token, &h.org, "admin");
    let session = h.sign_in(&token).await;

    // `acme` is set up, but its registry can't be confirmed: unavailable, never "not set up".
    let response = h.api_get("/api/orgs/acme/onboarding", &session).await;
    assert_eq!(response.status(), 503);
    assert_eq!(error_code(response).await, "github::app_unavailable");
}

/// Before the first discovery succeeds, the account API can't tell a free slug or an organisation not set up from
/// one it hasn't discovered yet, even while GitHub accepts its own calls: it refuses, so no organisation can claim
/// another's slug and none is shown as not set up.
#[tokio::test]
async fn the_account_api_waits_for_the_first_discovery() {
    let site = website();
    let (h, discovered) = start(&site, |fake, _| fake.set_app_refused(STORAGE_APP_ID, true)).await;
    assert!(discovered.is_err());
    // GitHub accepts the App again, but no discovery has run since.
    h.fake.set_app_refused(STORAGE_APP_ID, false);
    let globex = h.fake.add_org_without_apps("globex");
    h.fake.install_app(&globex, READER_APP_ID);
    h.fake.install_app(&globex, STORAGE_APP_ID);
    let token = h.fake.add_user("alice", "ghu_", &[]);
    h.fake.add_member(&token, &h.org, "admin");
    h.fake.add_member(&token, &globex, "admin");
    let session = h.sign_in(&token).await;

    // globex claims acme's slug.
    let response = h
        .api_post("/api/orgs/globex/settings", &session)
        .body(json!({ "slug": "acme", "accept_terms": TERMS_VERSION }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 503);
    assert_eq!(error_code(response).await, "github::app_unavailable");
    assert!(
        h.fake
            .file(globex.storage_repo, "privatecrates.toml")
            .is_none()
    );

    let response = h
        .api_post("/api/orgs/acme/terms", &session)
        .body(json!({ "accept_terms": TERMS_VERSION }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 503);
    assert_eq!(error_code(response).await, "github::app_unavailable");

    for path in [
        "/api/orgs/globex/onboarding",
        "/api/orgs/acme/onboarding",
        "/api/session",
    ] {
        let response = h.api_get(path, &session).await;
        assert_eq!(response.status(), 503, "{path}");
        assert_eq!(
            error_code(response).await,
            "github::app_unavailable",
            "{path}"
        );
    }
}
