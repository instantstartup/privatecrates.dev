//! Concurrent misses of one cache key make one GitHub call: the first request's fetch answers every request waiting
//! on it, so a burst of requests costs no more of an installation's allowance than one.

mod common;

use std::{future::Future, time::Duration};

use common::{Crate, Harness};
use futures_util::future::join_all;
use privatecrates_common::storage::{provenance_asset_name, release_tag};
use privatecrates_server::github::AppKind;

const REQUESTS: usize = 16;
/// Holds each fetch open, so that the requests overlap it. The counts asserted hold whether they overlap or not.
const SLOW: Duration = Duration::from_millis(50);
const INDEX: &str = "/index/st/or/story_engine";
const STORE: &str = "/repos/acme/crates-store";

/// The calls made to GitHub whose path contains `part`, sorted.
fn calls_to(h: &Harness, part: &str) -> Vec<String> {
    let mut calls: Vec<String> = h
        .fake
        .calls()
        .into_iter()
        .filter(|c| c.contains(part))
        .collect();
    calls.sort();
    calls
}

/// Asserts that the calls made to GitHub whose path contains `part` are exactly `expected`, in any order.
fn assert_calls(h: &Harness, part: &str, expected: &[String]) {
    let mut expected = expected.to_vec();
    expected.sort();
    assert_eq!(calls_to(h, part), expected, "calls to {part}");
}

/// The call that signs a download link for the published version's `.crate`, its asset ID as the server cached it.
async fn asset_call(h: &Harness) -> String {
    let tag = release_tag("story_engine", "0.2.0");
    let id = h
        .state
        .asset_ids
        .get(&(h.org.storage_repo, tag))
        .await
        .expect("the asset ID is cached");
    format!("GET {STORE}/releases/assets/{id}")
}

/// A registry with one published crate, and the repository that owns it.
async fn published() -> (Harness, u64) {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    h.publish_from_ci(
        "acme/story-engine",
        repo,
        &Crate::new("story_engine", "0.2.0", "acme/story-engine"),
    )
    .await;
    (h, repo)
}

/// A registry with one published crate and a reader whose permissions are already cached.
async fn registry_with_reader() -> (Harness, String) {
    let (h, repo) = published().await;
    let reader = h.fake.add_user("alice", "ghu_", &[(repo, false)]);
    assert_eq!(
        h.get("/index/config.json", Some(&reader)).await.status(),
        200
    );
    (h, reader)
}

/// Sends `REQUESTS` copies of one request at once, each GitHub path containing one of `slow` held open, and returns
/// their statuses. GitHub's calls are counted from the burst on.
async fn burst<F, Fut>(h: &Harness, slow: &[&str], request: F) -> Vec<u16>
where
    F: Fn() -> Fut,
    Fut: Future<Output = reqwest::Response>,
{
    for part in slow {
        h.fake.slow_down(part, SLOW);
    }
    h.fake.clear_calls();
    join_all((0..REQUESTS).map(|_| request()))
        .await
        .iter()
        .map(|r| r.status().as_u16())
        .collect()
}

#[tokio::test]
async fn concurrent_token_misses_fetch_once() {
    let h = Harness::start_undiscovered(|_, _| {}).await;
    let installation = h.org.storage_installation;
    let path = format!("/app/installations/{installation}/access_tokens");
    h.fake.slow_down(&path, SLOW);
    h.fake.clear_calls();
    let tokens = join_all((0..REQUESTS).map(|_| {
        h.state
            .gh
            .installation_token(AppKind::Storage, installation)
    }))
    .await;
    assert!(tokens.iter().all(Result::is_ok), "{tokens:?}");
    assert_calls(&h, &path, &[format!("POST {path}")]);
}

#[tokio::test]
async fn concurrent_blob_misses_fetch_once() {
    let (h, reader) = registry_with_reader().await;
    let read = h.get(INDEX, Some(&reader)).await;
    let sha = read.headers()["etag"].to_str().unwrap().trim_matches('"');
    let expected = [format!("GET {STORE}/git/blobs/{sha}")];
    h.state.blobs.invalidate_all();
    let statuses = burst(&h, &["/git/blobs/"], || h.get(INDEX, Some(&reader))).await;
    assert_eq!(statuses, [200; REQUESTS]);
    assert_calls(&h, "/git/blobs/", &expected);
}

/// An App user token's repository set.
#[tokio::test]
async fn concurrent_user_misses_fetch_once() {
    let (h, repo) = published().await;
    let reader = h.fake.add_user("alice", "ghu_", &[(repo, false)]);
    let statuses = burst(&h, &["/user"], || h.get(INDEX, Some(&reader))).await;
    assert_eq!(statuses, [200; REQUESTS]);
    let installation = h.org.reader_installation;
    assert_calls(
        &h,
        "/user",
        &[
            "GET /user".into(),
            format!("GET /user/installations/{installation}/repositories"),
        ],
    );
}

/// Another GitHub token's access to each repository.
#[tokio::test]
async fn concurrent_repository_access_misses_fetch_once() {
    let (h, repo) = published().await;
    let token = h.fake.add_user("bob", "gho_", &[(repo, false)]);
    let statuses = burst(&h, &["/repositories/"], || h.get(INDEX, Some(&token))).await;
    assert_eq!(statuses, [200; REQUESTS]);
    assert_calls(&h, "/repositories/", &[format!("GET /repositories/{repo}")]);
}

/// Whether the owning repository still exists, and whether the caller owns the organisation.
#[tokio::test]
async fn concurrent_owner_check_misses_fetch_once() {
    let (h, repo) = published().await;
    let owner = h
        .fake
        .add_user("olivia", "ghu_", &[(h.repo("other"), true)]);
    h.fake.add_member(&owner, &h.org, "admin");
    h.fake.delete_repo(repo);
    let parts = ["/installation/repositories", "/memberships/"];
    let statuses = burst(&h, &parts, || h.get(INDEX, Some(&owner))).await;
    assert_eq!(statuses, [200; REQUESTS]);
    assert_calls(
        &h,
        "/installation/repositories",
        &["GET /installation/repositories".into()],
    );
    assert_calls(
        &h,
        "/memberships/",
        &["GET /user/memberships/orgs/acme".into()],
    );
}

/// Another GitHub token's login, for the audit trail.
#[tokio::test]
async fn concurrent_login_misses_fetch_once() {
    let (h, repo) = published().await;
    let token = h.fake.add_user("bob", "gho_", &[(repo, true)]);
    let yank = || async {
        h.client
            .delete(h.url("/api/v1/crates/story_engine/0.2.0/yank"))
            .header("Authorization", &token)
            .send()
            .await
            .unwrap()
    };
    let statuses = burst(&h, &["/user"], yank).await;
    assert_eq!(statuses, [200; REQUESTS]);
    assert_calls(&h, "/user", &["GET /user".into()]);
}

/// A version's `.crate` asset ID and its signed download URL.
#[tokio::test]
async fn concurrent_download_misses_fetch_once() {
    let (h, reader) = registry_with_reader().await;
    h.state.asset_ids.invalidate_all();
    h.state.download_urls.invalidate_all();
    let parts = ["/releases/tags/", "/releases/assets/"];
    let statuses = burst(&h, &parts, || {
        h.get("/api/v1/crates/story_engine/0.2.0/download", Some(&reader))
    })
    .await;
    assert_eq!(statuses, [302; REQUESTS]);
    let tag = release_tag("story_engine", "0.2.0");
    assert_calls(
        &h,
        "/releases/tags/",
        &[format!("GET {STORE}/releases/tags/{tag}")],
    );
    assert_calls(&h, "/releases/assets/", &[asset_call(&h).await]);
}

/// A version's description and keywords, for search.
#[tokio::test]
async fn concurrent_search_metadata_misses_fetch_once() {
    let (h, reader) = registry_with_reader().await;
    let statuses = burst(&h, &["/releases/assets/"], || {
        h.get("/api/v1/crates?q=story&per_page=10", Some(&reader))
    })
    .await;
    assert_eq!(statuses, [200; REQUESTS]);
    assert_calls(&h, "/releases/assets/", &[asset_call(&h).await]);
}

/// The compliance report, built from the storage repository's releases.
#[tokio::test]
async fn concurrent_report_misses_build_once() {
    let (h, _) = published().await;
    let member = h.fake.add_user("carol", "ghu_", &[]);
    h.fake.add_member(&member, &h.org, "member");
    for repo in h.fake.org_repos(&h.org) {
        h.fake.set_repo_role(&member, repo, "read");
    }
    let session = h.sign_in(&member).await;
    // The report downloads the version's provenance, to verify it.
    let token = h
        .state
        .gh
        .installation_token(AppKind::Storage, h.org.storage_installation)
        .await
        .unwrap();
    let release = h
        .state
        .gh
        .release_by_tag(
            &token,
            "acme/crates-store",
            &release_tag("story_engine", "0.2.0"),
        )
        .await
        .unwrap()
        .expect("the release is published");
    let provenance = provenance_asset_name("story_engine", "0.2.0");
    let provenance = release
        .assets
        .iter()
        .find(|a| a.name == provenance)
        .expect("the release has provenance")
        .id;
    let statuses = burst(&h, &["/crates-store/releases"], || {
        h.api_get("/api/orgs/acme/compliance", &session)
    })
    .await;
    assert_eq!(statuses, [200; REQUESTS]);
    assert_calls(
        &h,
        "/crates-store/releases",
        &[
            format!("GET {STORE}/releases"),
            format!("GET {STORE}/releases/assets/{provenance}"),
        ],
    );
}
