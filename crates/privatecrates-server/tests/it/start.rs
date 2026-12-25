//! Starting: registry, account and webhook requests wait for the first discovery, and a registry request past the wait
//! answers 503 with `Retry-After`; while GitHub refuses one of our Apps or does not answer, the website and `/healthz`
//! serve, registries answer 503 until tenants are discovered, and a later discovery recovers with no restart. Starting
//! with a registry of many crates: its owners files come from one archive, not one call each.

use std::{collections::BTreeMap, time::Duration};

use crate::common::{DiscoverAll, Harness, READER_WEBHOOK_SECRET, error_code};
use futures_util::StreamExt;
use privatecrates_common::{
    TERMS_VERSION,
    index::{self, IndexFile, IndexLine},
    storage::{index_path, owner_path},
};
use privatecrates_server::{
    config::Config,
    github::{AppKind, GitHubError},
    tenant::{DiscoveryError, NotDiscovered},
};
use privatecrates_testkit::{FakeGitHub, READER_APP_ID, STORAGE_APP_ID};
use serde_json::json;

/// More owners files than one installation may fetch one by one in a minute under GitHub's secondary rate limit.
const MANY_CRATES: usize = 1_000;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_registry_with_many_crates_loads_with_one_archive_call() {
    let h = Harness::start_undiscovered(|_, _| {}).await;
    let engine = h.repo("engine");
    let names: Vec<String> = (0..MANY_CRATES).map(|n| format!("crate{n:04}")).collect();
    for name in &names {
        let owner = format!("# {name}\nrepository_id = {engine}\nrepository = \"acme/engine\"\n");
        h.fake
            .write_file(h.org.storage_repo, &owner_path(name), &owner);
        let mut file = IndexFile::default();
        file.append(&IndexLine {
            name: name.clone(),
            vers: "1.0.0".into(),
            deps: Vec::new(),
            cksum: "0".repeat(64),
            features: BTreeMap::new(),
            yanked: false,
            links: None,
            v: None,
            features2: None,
            rust_version: None,
        });
        h.fake.commit_as_storage_app(
            h.org.storage_repo,
            &index_path(name),
            &file.render(),
            &format!("Publish {name} 1.0.0"),
        );
    }

    h.fake.clear_calls();
    h.state.discover().await.unwrap();
    let calls = h.fake.calls();
    let count = |part: &str| calls.iter().filter(|c| c.contains(part)).count();
    assert_eq!(count("/tarball/"), 1, "one archive");
    assert_eq!(count("/git/blobs/"), 0, "no file read one by one");

    let reader = h.fake.add_user("reader", "ghu_", &[(engine, false)]);
    let (h, reader) = (&h, &reader);
    // Each cold index read fetches its file: the fake's minute moves on between batches, under its secondary limit.
    for batch in names.chunks(MANY_CRATES / 4) {
        let refused: Vec<(&String, u16)> = futures_util::stream::iter(batch)
            .map(|name| async move {
                let path = format!("/index/{}", index::path(name));
                (name, h.get(&path, Some(reader)).await.status().as_u16())
            })
            .buffer_unordered(8)
            .filter(|(_, status)| std::future::ready(*status != 200))
            .collect()
            .await;
        assert_eq!(refused, [], "every crate is served");
        h.fake.advance_clock(Duration::from_secs(60));
    }
}

/// Requests to every router that waits, sent while the first discovery is running: a registry read on the tenant
/// host, and on the apex the account API's session and a webhook that looks up its tenant. Each looks tenants up, so
/// without the wait it answers 503 `server::starting`. Each is named for its router, with the status it answers once
/// discovery has ended.
fn waiting_requests(
    h: &Harness,
    member: &str,
) -> Vec<(&'static str, reqwest::RequestBuilder, u16)> {
    let payload =
        json!({ "action": "edited", "installation": { "id": h.org.reader_installation } });
    let body = serde_json::to_vec(&payload).unwrap();
    let signature = privatecrates_testkit::github_webhook_signature(READER_WEBHOOK_SECRET, &body);
    vec![
        (
            "registry",
            h.client
                .get(h.url("/index/config.json"))
                .header("Authorization", member),
            200,
        ),
        (
            "account",
            h.client
                .get(h.apex("/api/session"))
                .header("Authorization", format!("Bearer {member}")),
            200,
        ),
        (
            "webhooks",
            h.client
                .post(h.apex("/webhooks/github"))
                .header("X-GitHub-Event", "team")
                .header("X-GitHub-Delivery", "team-1")
                .header("X-Hub-Signature-256", signature)
                .header("Content-Type", "application/json")
                .body(body),
            204,
        ),
    ]
}

/// A request to the registry, the account API or the webhooks that reaches a server still on its first discovery is
/// answered once that discovery ends, not refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn requests_during_the_first_discovery_wait_for_it() {
    let h = Harness::start_undiscovered(|_, config| {
        config.first_discovery_wait = Duration::from_secs(30)
    })
    .await;
    let repo = h.repo("story-engine");
    let member = h.fake.add_user("alice", "ghu_", &[(repo, false)]);
    h.fake.add_member(&member, &h.org, "member");
    // Discovery is held at GitHub until every request is waiting for it, so none can arrive after it has ended.
    let installations = h.fake.hold("/app/installations");
    let state = h.state.clone();
    let discovery = tokio::spawn(async move { state.discover().await });
    installations.until_held(1).await;

    let requests: Vec<_> = waiting_requests(&h, &member)
        .into_iter()
        .map(|(router, request, after)| {
            let sent = tokio::spawn(async move { request.send().await.unwrap() });
            (router, sent, after)
        })
        .collect();
    // A request to a router without the wait is never counted: it answers its 503 at once. The bound turns the count
    // it never reaches into a failure naming that router, not a hang.
    let count = requests.len();
    let mut waiting = h.state.tenants.waiting();
    let all_waiting = waiting.wait_for(|n| *n == count);
    if tokio::time::timeout(Duration::from_secs(10), all_waiting)
        .await
        .is_err()
    {
        for (router, sent, _) in requests {
            if sent.is_finished() {
                panic!(
                    "the {router} router answered {} during the first discovery",
                    sent.await.unwrap().status()
                );
            }
        }
        panic!("the requests did not all wait for the first discovery");
    }

    installations.release();
    discovery.await.unwrap().unwrap();
    for (router, sent, after) in requests {
        assert_eq!(sent.await.unwrap().status(), after, "{router}");
    }
}

#[tokio::test]
async fn past_the_wait_a_registry_request_says_when_to_retry() {
    let h = Harness::start_undiscovered(|_, config| {
        config.first_discovery_wait = Duration::from_millis(50)
    })
    .await;
    let repo = h.repo("story-engine");
    let member = h.fake.add_user("alice", "ghu_", &[(repo, false)]);
    let response = h.get("/index/config.json", Some(&member)).await;
    assert_eq!(response.status(), 503);
    assert_eq!(response.headers()["retry-after"], "1");
    assert_eq!(error_code(response).await, "server::starting");
}

/// `/healthz`, which deploys wait on, says at once that discovery is running: it never waits for it.
#[tokio::test]
async fn healthz_does_not_wait_for_the_first_discovery() {
    let h = Harness::start_undiscovered(|_, config| {
        config.first_discovery_wait = Duration::from_secs(30)
    })
    .await;
    let response = tokio::time::timeout(
        Duration::from_secs(5),
        h.client.get(h.apex("/healthz")).send(),
    )
    .await
    .expect("/healthz answers without waiting for the first discovery")
    .unwrap();
    assert_eq!(response.status(), 503);
    assert_eq!(response.text().await.unwrap(), "discovering tenants");
}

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
) -> (Harness, Result<(), DiscoveryError>) {
    let dir = site.path().to_owned();
    Harness::start_prepared(|fake, config| {
        config.website_dir = Some(dir);
        prepare(fake, config);
    })
    .await
}

/// What a server that has not discovered its tenants answers: `/healthz` says why, the website serves, and every
/// registry name, real or not, answers the same 503, even to a member's token.
async fn assert_not_ready(h: &Harness, reason: NotDiscovered, health: &str) {
    assert_eq!(h.state.tenants.status(), Err(reason));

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
        matches!(discovered, Err(DiscoveryError::GitHub { source: GitHubError::AppRefused { app: refused } }) if refused == app),
        "{discovered:?}"
    );
    assert_not_ready(
        &h,
        NotDiscovered::Refused(app),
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
    // A port held by a socket that never listens: connections to it are refused, and no other
    // test can bind it.
    let held = tokio::net::TcpSocket::new_v4().unwrap();
    held.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let api = format!("http://{}", held.local_addr().unwrap());
    let site = website();
    let (h, discovered) = start(&site, |_, config| config.github_api = api.parse().unwrap()).await;
    assert!(
        matches!(
            discovered,
            Err(DiscoveryError::GitHub {
                source: GitHubError::Http { .. }
            })
        ),
        "{discovered:?}"
    );
    assert_not_ready(
        &h,
        NotDiscovered::Failed,
        "tenant discovery failed; see the log",
    )
    .await;
    drop(held);
}

#[tokio::test]
async fn recovers_once_github_accepts_the_app() {
    let site = website();
    let (h, discovered) = start(&site, |fake, _| fake.set_app_refused(READER_APP_ID, true)).await;
    assert!(discovered.is_err());

    h.fake.set_app_refused(READER_APP_ID, false);
    h.state.discover().await.unwrap();

    assert_eq!(h.state.tenants.status(), Ok(()));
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
