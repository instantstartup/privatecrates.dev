//! Publishes that arrive at once: different crates go ahead in parallel; one crate's versions take turns.

use std::time::Duration;

use tokio::time::timeout;

use crate::common::{Crate, Harness};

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
