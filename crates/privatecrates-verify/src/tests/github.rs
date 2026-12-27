//! The real GitHub client, asking the fake GitHub over HTTP.

use privatecrates_common::storage::{provenance_asset_name, release_tag};
use privatecrates_testkit::{FakeGitHub, STORAGE_APP_ID, app_private_key};
use serde_json::{Value, json};

use crate::remote::{GitHub, MAX_PROVENANCE_BYTES, Remote};

/// An installation token for the storage App, minted as the server mints one.
fn storage_token(http: &reqwest::blocking::Client, fake_url: &str, installation: u64) -> String {
    // An expiry far ahead keeps the test off the wall clock.
    let jwt = jsonwebtoken::encode(
        &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256),
        &json!({ "iss": STORAGE_APP_ID.to_string(), "exp": 4_000_000_000u64 }),
        &jsonwebtoken::EncodingKey::from_rsa_pem(app_private_key().as_bytes())
            .expect("the test key"),
    )
    .expect("sign an App JWT");
    let body: Value = http
        .post(format!(
            "{fake_url}/app/installations/{installation}/access_tokens"
        ))
        .bearer_auth(jwt)
        .send()
        .and_then(|r| r.error_for_status())
        .and_then(|r| r.json())
        .expect("the fake issues a token");
    body["token"].as_str().expect("a token").to_owned()
}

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

    let bytes = tokio::task::spawn_blocking(move || {
        let http = GitHub::client();
        let token = storage_token(&http, &fake.url, org.storage_installation);
        // GitHub's signed download is on another host, so reqwest drops the token when it follows the redirect. The
        // fake signs on its own host, so the client reaches the API under another name for the same address.
        let github = GitHub {
            http,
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
