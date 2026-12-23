//! Concurrent misses of one cache key make one GitHub call: the first request's fetch answers every request waiting
//! on it, so a burst of requests costs no more of an installation's allowance than one.

mod common;

use std::{future::Future, time::Duration};

use common::{Crate, Harness};
use futures_util::future::join_all;
use privatecrates_server::github::AppKind;

const REQUESTS: usize = 16;
/// Holds each fetch open, so that the requests overlap it. The counts asserted hold whether they overlap or not.
const SLOW: Duration = Duration::from_millis(50);
const INDEX: &str = "/index/st/or/story_engine";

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

/// Asserts GitHub was asked for a path containing `part`, and never twice for the same path.
fn assert_each_once(h: &Harness, part: &str) {
    let calls = calls_to(h, part);
    let mut distinct = calls.clone();
    distinct.dedup();
    assert!(!calls.is_empty(), "no call to {part}");
    assert_eq!(calls, distinct, "a call to {part} made more than once");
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
    assert_eq!(calls_to(&h, &path), [format!("POST {path}")]);
}

#[tokio::test]
async fn concurrent_blob_misses_fetch_once() {
    let (h, reader) = registry_with_reader().await;
    h.state.blobs.invalidate_all();
    let statuses = burst(&h, &["/git/blobs/"], || h.get(INDEX, Some(&reader))).await;
    assert_eq!(statuses, [200; REQUESTS]);
    assert_each_once(&h, "/git/blobs/");
}

/// An App user token's repository set.
#[tokio::test]
async fn concurrent_user_misses_fetch_once() {
    let (h, repo) = published().await;
    let reader = h.fake.add_user("alice", "ghu_", &[(repo, false)]);
    let statuses = burst(&h, &["/user"], || h.get(INDEX, Some(&reader))).await;
    assert_eq!(statuses, [200; REQUESTS]);
    assert_each_once(&h, "/user");
}

/// Another GitHub token's access to each repository.
#[tokio::test]
async fn concurrent_repository_access_misses_fetch_once() {
    let (h, repo) = published().await;
    let token = h.fake.add_user("bob", "gho_", &[(repo, false)]);
    let statuses = burst(&h, &["/repositories/"], || h.get(INDEX, Some(&token))).await;
    assert_eq!(statuses, [200; REQUESTS]);
    assert_each_once(&h, "/repositories/");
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
    for part in parts {
        assert_each_once(&h, part);
    }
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
    assert_each_once(&h, "/user");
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
    for part in parts {
        assert_each_once(&h, part);
    }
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
    assert_each_once(&h, "/releases/assets/");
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
    let statuses = burst(&h, &["/crates-store/releases"], || {
        h.api_get("/api/orgs/acme/compliance", &session)
    })
    .await;
    assert_eq!(statuses, [200; REQUESTS]);
    assert_each_once(&h, "/crates-store/releases");
}
