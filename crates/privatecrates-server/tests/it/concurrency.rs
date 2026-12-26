//! Publishes that arrive at once: different crates go ahead in parallel; one crate's versions take turns.

use std::time::Duration;

use tokio::time::timeout;

use crate::common::{Crate, Harness, error_code};

/// How long a held wait may go unmet before the test fails naming the rule that broke: far past any real run.
const BOUND_BROKEN: Duration = Duration::from_secs(10);

#[tokio::test]
async fn different_crates_upload_in_parallel() {
    let h = Harness::start().await;
    // Each publish uploads its crate one asset at a time, under its crate's lock: four uploads held at once are four
    // crates past their locks together.
    let uploads = h.fake.hold("/uploads/");
    let repo = h.repo("engine");
    let crates: Vec<Crate> = (0..4)
        .map(|i| Crate::new(&format!("engine_part{i}"), "0.1.0", "acme/engine"))
        .collect();
    let publish = |i: usize| h.publish_from_ci("acme/engine", repo, &crates[i]);
    // The deadline only turns crates waiting on each other, which would leave the uploads held for good, into a
    // failure that names it; passing never waits on it.
    let release = async {
        timeout(BOUND_BROKEN, uploads.until_held(4)).await.expect(
            "fewer than 4 crates' uploads in flight at once: different crates waited on each other",
        );
        uploads.release();
    };
    tokio::join!(publish(0), publish(1), publish(2), publish(3), release);
    for krate in &crates {
        let index = h
            .fake
            .file(h.org.storage_repo, &format!("index/en/gi/{}", krate.name));
        assert!(index.is_some(), "{}", krate.name);
    }
}

#[tokio::test]
async fn racing_first_publishes_leave_one_owner_and_one_release() {
    let h = Harness::start().await;
    let engine = h.repo("engine");
    let tools = h.repo("tools");
    // Names Cargo takes for one crate, from two repositories.
    let dashed = Crate::new("shared-name", "0.1.0", "acme/engine");
    let underscored = Crate::new("shared_name", "0.1.0", "acme/tools");
    // Both look the name up on crates.io after they are authorised and before the crate's lock: holding the lookups
    // until both are in it has each authorised while neither owns the name.
    let lookups = h.fake.hold("/api/v1/crates/shared");
    h.fake.clear_calls();
    let h = &h;
    let publish = |repo: &str, repo_id: u64, krate: &Crate| {
        let token = h.publish_token(repo, repo_id, "release.yml", krate);
        let krate = krate.clone();
        async move { h.publish(&krate, &token).await }
    };
    let release = async {
        timeout(BOUND_BROKEN, lookups.until_held(2))
            .await
            .expect("both first publishes reach their crates.io lookup");
        lookups.release();
    };
    let (first, second, ()) = tokio::join!(
        publish("acme/engine", engine, &dashed),
        publish("acme/tools", tools, &underscored),
        release
    );
    let (winner, loser) = match (first.status().as_u16(), second.status().as_u16()) {
        (200, 409) => (&dashed, second),
        (409, 200) => (&underscored, first),
        statuses => panic!("one first publish wins and the other is refused, not {statuses:?}"),
    };
    assert_eq!(error_code(loser).await, "publish::created_concurrently");
    let storage = h.org.storage_repo;
    let owners: Vec<_> = ["owners/shared-name.toml", "owners/shared_name.toml"]
        .into_iter()
        .filter(|path| h.fake.file(storage, path).is_some())
        .collect();
    assert_eq!(owners.len(), 1, "{owners:?}");
    let tags: Vec<_> = h.fake.releases(storage).into_iter().map(|r| r.0).collect();
    assert_eq!(tags, [format!("{}-0.1.0", winner.name)]);
    // A draft is a release created and never published: the loser created none.
    let created = h
        .fake
        .calls()
        .into_iter()
        .filter(|c| c.starts_with("POST /repos/") && c.ends_with("/releases"))
        .count();
    assert_eq!(created, 1, "releases created: the loser stored one");
}

#[tokio::test]
async fn one_crates_versions_take_turns_and_all_land() {
    let h = Harness::start().await;
    let repo = h.repo("engine");
    // The first publish creates the owners file; the rest follow it.
    h.publish_from_ci(
        "acme/engine",
        repo,
        &Crate::new("engine", "0.1.0", "acme/engine"),
    )
    .await;
    h.fake.clear_calls();
    let versions: Vec<Crate> = (2..6)
        .map(|minor| Crate::new("engine", &format!("0.{minor}.0"), "acme/engine"))
        .collect();
    let publish = |i: usize| h.publish_from_ci("acme/engine", repo, &versions[i]);
    tokio::join!(publish(0), publish(1), publish(2), publish(3));
    let index = h
        .fake
        .file(h.org.storage_repo, "index/en/gi/engine")
        .unwrap();
    assert_eq!(index.lines().count(), 5, "{index}");
    assert_eq!(
        h.fake.peak_in_flight("/uploads/"),
        1,
        "one crate's versions uploaded at once: they did not take turns"
    );
}
