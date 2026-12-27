//! The real GitHub client, asking the fake GitHub over HTTP.

use privatecrates_common::storage::{provenance_asset_name, release_tag};
use privatecrates_testkit::FakeGitHub;

use crate::remote::{GitHub, MAX_PROVENANCE_BYTES, Remote};

#[tokio::test(flavor = "multi_thread")]
async fn the_github_client_downloads_a_release_asset_through_its_redirect() {
    let fake = FakeGitHub::start().await;
    let org = fake.add_org("acme", "acme");
    let tag = release_tag("story_engine", "1.0.0");
    fake.add_release(
        org.storage_repo,
        &tag,
        &provenance_asset_name("story_engine", "1.0.0"),
        b"token-bytes",
    );

    let token = fake.installation_token(org.storage_installation);

    let bytes = tokio::task::spawn_blocking(move || {
        let github = GitHub {
            http: GitHub::client(),
            // GitHub's signed download is on another host, so reqwest drops the token when it follows the
            // redirect. The fake signs on its own host, so the client reaches the API under another name.
            api: fake.url.replace("127.0.0.1", "localhost"),
            repo: "acme/crates-store".into(),
            token,
            jwks_url: fake.oidc_jwks_url(),
            crates_io: fake.url.clone(),
        };
        let release = github
            .release(&tag)
            .expect("the release is read")
            .expect("the release exists");
        let asset = release
            .provenance_asset("story_engine", "1.0.0")
            .expect("the provenance asset is listed");
        github.asset(asset, MAX_PROVENANCE_BYTES)
    })
    .await
    .expect("the blocking task finishes")
    .expect("the asset is downloaded");

    assert_eq!(bytes, b"token-bytes");
}
