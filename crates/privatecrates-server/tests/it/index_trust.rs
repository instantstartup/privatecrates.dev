//! The registry serves an index file only as the registry last wrote it (SPEC §10.3): the blob the server last
//! committed, or one its storage App's verified commit wrote before the server recorded its writes.

use crate::common::{Crate, Harness, error_code};
use privatecrates_common::{
    index,
    storage::{crate_asset_name, index_path, owner_path, release_tag},
};
use privatecrates_server::records::{IndexBlob, IndexBlobSource, IndexHead};
use privatecrates_testkit::STORAGE_APP_LOGIN;

const NAME: &str = "engine";

const STORY: &str = "story_engine";

fn line(version: &str) -> String {
    format!(
        "{{\"name\":\"{NAME}\",\"vers\":\"{version}\",\"deps\":[],\"cksum\":\"{}\",\"features\":{{}},\"yanked\":false}}\n",
        "0".repeat(64)
    )
}

/// A crate repository with an owners file for [`NAME`], and a reader of it.
fn engine(h: &Harness) -> String {
    let repo = h.repo("engine");
    h.fake.write_file(
        h.org.storage_repo,
        &owner_path(NAME),
        &format!("repository_id = {repo}\nrepository = \"acme/engine\"\n"),
    );
    h.fake.add_user("reader", "ghu_", &[(repo, false)])
}

async fn fetch(h: &Harness, reader: &str) -> reqwest::Response {
    h.get(&format!("/index/{}", index::path(NAME)), Some(reader))
        .await
}

/// The blob the storage repository holds at `name`'s index path, as the server sees it.
fn current_sha(h: &Harness, name: &str) -> String {
    h.state
        .tenants
        .by_org(h.org.id)
        .unwrap()
        .unwrap()
        .file_sha(&index_path(name))
        .unwrap()
}

/// The server's record of `name`'s index file.
async fn head(h: &Harness, name: &str) -> Option<IndexHead> {
    h.state
        .terms
        .records()
        .index_head(h.org.storage_repo, &index_path(name))
        .await
        .unwrap()
}

/// The record of [`NAME`]'s current blob judged as `source`.
fn judged(h: &Harness, source: IndexBlobSource) -> Option<IndexHead> {
    Some(IndexHead {
        blob: Some(IndexBlob {
            sha: current_sha(h, NAME),
            source,
        }),
        pending_sha: None,
    })
}

fn commits_calls(h: &Harness) -> usize {
    h.fake
        .calls()
        .iter()
        .filter(|c| c.contains("/commits") || c.contains("/contents/"))
        .count()
}

#[tokio::test]
async fn an_index_file_edited_outside_the_registry_is_not_served() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    let name = "story_engine";
    h.publish_from_ci(
        "acme/story-engine",
        repo,
        &Crate::new(name, "0.1.0", "acme/story-engine"),
    )
    .await;
    let reader = h.fake.add_user("reader", "ghu_", &[(repo, false)]);
    let path = format!("/index/{}", index::path(name));
    let written = h.get(&path, Some(&reader)).await;
    assert_eq!(written.status(), 200);
    let written = written.text().await.unwrap();
    assert_eq!(searched(&h, &reader).await, vec![name.to_owned()]);

    // Someone with push on the storage repository alone adds a version, its release and its line.
    let added = written.replace("0.1.0", "0.2.0");
    h.fake.add_release(
        h.org.storage_repo,
        &release_tag(name, "0.2.0"),
        &crate_asset_name(name, "0.2.0"),
        b"not the crate",
    );
    h.fake.commit_file(
        h.org.storage_repo,
        &index_path(name),
        &format!("{written}{added}"),
        "Publish story_engine 0.2.0",
        Some("mallory"),
    );
    h.refresh().await;
    let refused = h.get(&path, Some(&reader)).await;
    assert_eq!(refused.status(), 409);
    assert_eq!(error_code(refused).await, "registry::index_not_trusted");
    for version in ["0.1.0", "0.2.0"] {
        let download = format!("/api/v1/crates/{name}/{version}/download");
        assert_eq!(
            h.get(&download, Some(&reader)).await.status(),
            404,
            "{version}"
        );
    }
    // Nor does it feed search, or stand as a dependency.
    assert_eq!(searched(&h, &reader).await, Vec::<String>::new());
    let dependent =
        Crate::new("story_tools", "0.1.0", "acme/story-engine").dep(&h, name, "^0.1", None);
    let token = h.publish_token("acme/story-engine", repo, "release.yml", &dependent);
    let refused = h.publish(&dependent, &token).await;
    assert_eq!(refused.status(), 409);
    assert_eq!(error_code(refused).await, "registry::index_not_trusted");

    // Restoring what the registry last wrote serves it again.
    h.fake.commit_file(
        h.org.storage_repo,
        &index_path(name),
        &written,
        "Restore the index",
        Some("admin"),
    );
    h.refresh().await;
    let restored = h.get(&path, Some(&reader)).await;
    assert_eq!(restored.status(), 200);
    assert_eq!(restored.text().await.unwrap(), written);
    let download = format!("/api/v1/crates/{name}/0.1.0/download");
    assert_eq!(h.get(&download, Some(&reader)).await.status(), 302);
    // A download of a version already asked about reads nothing of the storage repository again.
    h.fake.clear_calls();
    assert_eq!(h.get(&download, Some(&reader)).await.status(), 302);
    let reads = h.fake.calls();
    assert!(
        !reads
            .iter()
            .any(|c| c.contains("/git/") || c.contains("/releases")),
        "{reads:?}"
    );
}

/// The names `cargo search story_engine` finds among the registry's crates.
async fn searched(h: &Harness, reader: &str) -> Vec<String> {
    let found: serde_json::Value = h
        .get("/api/v1/crates?q=story_engine&per_page=10", Some(reader))
        .await
        .json()
        .await
        .unwrap();
    found["crates"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["name"].as_str().map(str::to_owned))
        .collect()
}

#[tokio::test]
async fn an_existing_registry_is_vouched_for_by_its_history() {
    let h = Harness::start().await;
    let reader = engine(&h);
    h.fake.commit_as_storage_app(
        h.org.storage_repo,
        &index_path(NAME),
        &line("1.0.0"),
        "Publish engine 1.0.0",
    );
    h.refresh().await;

    let served = fetch(&h, &reader).await;
    assert_eq!(served.status(), 200);
    assert_eq!(served.text().await.unwrap(), line("1.0.0"));
    assert_eq!(head(&h, NAME).await, judged(&h, IndexBlobSource::History));
    h.fake.clear_calls();
    assert_eq!(fetch(&h, &reader).await.status(), 200);
    assert_eq!(commits_calls(&h), 0, "judged once");
}

#[tokio::test]
async fn a_blob_history_cannot_vouch_for_is_refused_once() {
    // A person's commit, and one claiming our App's bot that GitHub did not verify.
    for author in ["alice", STORAGE_APP_LOGIN] {
        let h = Harness::start().await;
        let reader = engine(&h);
        h.fake.commit_file(
            h.org.storage_repo,
            &index_path(NAME),
            &line("1.0.0"),
            "Publish engine 1.0.0",
            Some(author),
        );
        h.refresh().await;

        let refused = fetch(&h, &reader).await;
        assert_eq!(refused.status(), 409, "{author}");
        assert_eq!(error_code(refused).await, "registry::index_not_trusted");
        assert_eq!(head(&h, NAME).await, judged(&h, IndexBlobSource::Refused));
        h.fake.clear_calls();
        for _ in 0..3 {
            assert_eq!(fetch(&h, &reader).await.status(), 409, "{author}");
        }
        assert_eq!(commits_calls(&h), 0, "{author}: judged once");
    }
}

#[tokio::test]
async fn a_merge_that_changed_the_file_is_not_vouched_for() {
    let h = Harness::start().await;
    let reader = engine(&h);
    h.fake.commit_as_storage_app(
        h.org.storage_repo,
        &index_path(NAME),
        &line("1.0.0"),
        "Publish engine 1.0.0",
    );
    h.fake.merge_file(
        h.org.storage_repo,
        &index_path(NAME),
        &format!("{}{}", line("1.0.0"), line("2.0.0")),
    );
    h.refresh().await;

    assert_eq!(fetch(&h, &reader).await.status(), 409);
    assert_eq!(head(&h, NAME).await, judged(&h, IndexBlobSource::Refused));
}

#[tokio::test]
async fn a_github_failure_while_judging_is_the_answer_and_judged_again_next_time() {
    let h = Harness::start().await;
    let reader = engine(&h);
    h.fake.commit_as_storage_app(
        h.org.storage_repo,
        &index_path(NAME),
        &line("1.0.0"),
        "Publish engine 1.0.0",
    );
    h.refresh().await;

    // A 500 is not retried inside the request, as a 502 would be.
    h.fake.fail_next("/commits", 500, &[], "{}");
    let failed = fetch(&h, &reader).await;
    assert!(failed.status().is_server_error(), "{}", failed.status());
    assert_eq!(head(&h, NAME).await, None);
    assert_eq!(fetch(&h, &reader).await.status(), 200);
    assert_eq!(head(&h, NAME).await, judged(&h, IndexBlobSource::History));
}

/// Publishes each of `versions` of [`STORY`] from CI: its crate repository, and the index file after each publish.
async fn story(h: &Harness, versions: &[&str]) -> (u64, Vec<String>) {
    let repo = h.repo("story-engine");
    let mut files = Vec::new();
    for version in versions {
        let krate = Crate::new(STORY, version, "acme/story-engine");
        h.publish_from_ci("acme/story-engine", repo, &krate).await;
        files.push(h.fake.file(h.org.storage_repo, &index_path(STORY)).unwrap());
    }
    (repo, files)
}

async fn fetch_story(h: &Harness, reader: &str) -> reqwest::Response {
    h.get(&format!("/index/{}", index::path(STORY)), Some(reader))
        .await
}

/// A commit of [`STORY`]'s index file by someone with push on the storage repository alone.
async fn commit_story(h: &Harness, content: &str) {
    h.fake.commit_file(
        h.org.storage_repo,
        &index_path(STORY),
        content,
        "Edit the index",
        Some("mallory"),
    );
    h.refresh().await;
}

async fn yank(h: &Harness, token: &str, version: &str) -> reqwest::Response {
    h.client
        .delete(h.url(&format!("/api/v1/crates/{STORY}/{version}/yank")))
        .header("Authorization", token)
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn an_earlier_registry_write_is_not_served() {
    let h = Harness::start().await;
    let (repo, files) = story(&h, &["0.1.0", "0.2.0"]).await;
    let reader = h.fake.add_user("reader", "ghu_", &[(repo, false)]);
    let pusher = h.fake.add_user("alice", "ghu_", &[(repo, true)]);

    commit_story(&h, &files[0]).await;
    let refused = fetch_story(&h, &reader).await;
    assert_eq!(refused.status(), 409);
    assert_eq!(error_code(refused).await, "registry::index_not_trusted");
    let download = format!("/api/v1/crates/{STORY}/0.2.0/download");
    assert_eq!(h.get(&download, Some(&reader)).await.status(), 404);
    // Nothing is written on top of it.
    let commits = h.fake.commits(h.org.storage_repo).len();
    let krate = Crate::new(STORY, "0.3.0", "acme/story-engine");
    let token = h.publish_token("acme/story-engine", repo, "release.yml", &krate);
    let refused = h.publish(&krate, &token).await;
    assert_eq!(refused.status(), 409);
    assert_eq!(error_code(refused).await, "registry::index_not_trusted");
    let refused = yank(&h, &pusher, "0.1.0").await;
    assert_eq!(refused.status(), 409);
    assert_eq!(error_code(refused).await, "registry::index_not_trusted");
    assert_eq!(h.fake.commits(h.org.storage_repo).len(), commits);

    // Restoring the registry's last write serves it again.
    commit_story(&h, &files[1]).await;
    let restored = fetch_story(&h, &reader).await;
    assert_eq!(restored.status(), 200);
    assert_eq!(restored.text().await.unwrap(), files[1]);
    assert_eq!(h.get(&download, Some(&reader)).await.status(), 302);
}

#[tokio::test]
async fn an_undone_yank_is_not_served() {
    let h = Harness::start().await;
    let (repo, files) = story(&h, &["0.1.0"]).await;
    let reader = h.fake.add_user("reader", "ghu_", &[(repo, false)]);
    let pusher = h.fake.add_user("alice", "ghu_", &[(repo, true)]);
    assert_eq!(yank(&h, &pusher, "0.1.0").await.status(), 200);

    commit_story(&h, &files[0]).await;
    let refused = fetch_story(&h, &reader).await;
    assert_eq!(refused.status(), 409);
    assert_eq!(error_code(refused).await, "registry::index_not_trusted");
}

#[tokio::test]
async fn a_commit_github_refused_is_not_trusted() {
    // What publishing 0.2.0 commits over 0.1.0's file, from a registry whose commits all succeed.
    let made = Harness::start().await;
    let (_, expected) = story(&made, &["0.1.0", "0.2.0"]).await;
    // (GitHub's answer to each commit of the file, the answer to a fetch once its content is committed by hand)
    for (status, fetched) in [(409, 409), (403, 409), (500, 200)] {
        let h = Harness::start().await;
        let (repo, files) = story(&h, &["0.1.0"]).await;
        assert_eq!(files[0], expected[0]);
        let reader = h.fake.add_user("reader", "ghu_", &[(repo, false)]);
        h.fake.fail_every(
            &format!("/contents/{}", index_path(STORY)),
            status,
            &[],
            "{}",
        );
        let lost = Crate::new(STORY, "0.2.0", "acme/story-engine");
        let token = h.publish_token("acme/story-engine", repo, "release.yml", &lost);
        let failed = h.publish(&lost, &token).await;
        assert!(
            !failed.status().is_success(),
            "{status}: {}",
            failed.status()
        );
        h.fake.clear_faults();

        // After a 5xx the commit may have been made, so it is still the registry's own.
        commit_story(&h, &expected[1]).await;
        assert_eq!(fetch_story(&h, &reader).await.status(), fetched, "{status}");
    }
}

#[tokio::test]
async fn a_commit_whose_head_was_not_recorded_is_served_and_recorded() {
    let h = Harness::start().await;
    let (repo, files) = story(&h, &["0.1.0"]).await;
    let reader = h.fake.add_user("reader", "ghu_", &[(repo, false)]);
    let path = index_path(STORY);

    // The server committed a yank and stopped before recording the commit.
    let yanked = files[0].replace("\"yanked\":false", "\"yanked\":true");
    h.fake.commit_as_storage_app(
        h.org.storage_repo,
        &path,
        &yanked,
        "Yank story_engine 0.1.0",
    );
    h.refresh().await;
    let sha = current_sha(&h, STORY);
    h.state
        .terms
        .records()
        .record_pending(h.org.id, h.org.storage_repo, &path, &sha)
        .await
        .unwrap();

    let served = fetch_story(&h, &reader).await;
    assert_eq!(served.status(), 200);
    assert_eq!(served.text().await.unwrap(), yanked);
    let recorded = Some(IndexHead {
        blob: Some(IndexBlob {
            sha,
            source: IndexBlobSource::Written,
        }),
        pending_sha: None,
    });
    assert_eq!(head(&h, STORY).await, recorded);

    // Served from memory from then on, with no records call: the row is changed behind the server's back, so a fetch
    // that read it would refuse, and one that recorded the commit again would put it in memory for the next to refuse.
    let records = h.state.terms.records();
    records
        .record_committed(h.org.id, h.org.storage_repo, &path, &"0".repeat(40))
        .await
        .unwrap();
    h.fake.clear_calls();
    for _ in 0..2 {
        assert_eq!(fetch_story(&h, &reader).await.status(), 200);
    }
    assert_eq!(commits_calls(&h), 0);
}
