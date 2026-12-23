//! Concurrent misses of one cache key make one GitHub call: the first request's fetch answers every request waiting
//! on it, so a burst of requests costs no more of an installation's allowance than one.

mod common;

use std::time::Duration;

use common::{Crate, Harness};
use futures_util::future::join_all;
use privatecrates_server::github::AppKind;

const REQUESTS: usize = 16;
/// Holds each fetch open, so that the requests overlap it. The counts asserted hold whether they overlap or not.
const SLOW: Duration = Duration::from_millis(50);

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

/// A registry with one published crate and a reader whose permissions are already cached.
async fn registry_with_reader() -> (Harness, String) {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    h.publish_from_ci(
        "acme/story-engine",
        repo,
        &Crate::new("story_engine", "0.2.0", "acme/story-engine"),
    )
    .await;
    let reader = h.fake.add_user("alice", "ghu_", &[(repo, false)]);
    assert_eq!(
        h.get("/index/config.json", Some(&reader)).await.status(),
        200
    );
    (h, reader)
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
    h.fake.slow_down("/git/blobs/", SLOW);
    h.fake.clear_calls();
    let reads =
        join_all((0..REQUESTS).map(|_| h.get("/index/st/or/story_engine", Some(&reader)))).await;
    assert!(reads.iter().all(|r| r.status() == 200));
    let blobs = calls_to(&h, "/git/blobs/");
    let mut distinct = blobs.clone();
    distinct.dedup();
    assert!(!blobs.is_empty(), "the index file's blob was cached");
    assert_eq!(blobs, distinct, "a blob fetched more than once");
}
