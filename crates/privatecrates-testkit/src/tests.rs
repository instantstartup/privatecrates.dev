//! The fake answered through its HTTP routes, as the services under test call it.

use base64::Engine;
use serde_json::{Value, json};

use crate::{FakeGitHub, Org, STORAGE_APP_ID, StorageSelection};

/// An App JWT for `app`: the fake reads its `iss` claim without checking the signature.
fn app_jwt(app: u64) -> String {
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(json!({ "iss": app.to_string() }).to_string());
    format!("eyJhbGciOiJSUzI1NiJ9.{claims}.unsigned")
}

async fn installation_token(fake: &FakeGitHub, app: u64, installation: u64) -> String {
    let response = reqwest::Client::new()
        .post(format!(
            "{}/app/installations/{installation}/access_tokens",
            fake.url
        ))
        .bearer_auth(app_jwt(app))
        .send()
        .await
        .expect("the fake answers");
    assert_eq!(response.status(), 201);
    let body: Value = response.json().await.expect("a JSON answer");
    body["token"].as_str().expect("a token").to_owned()
}

async fn get(fake: &FakeGitHub, path: &str, token: &str) -> reqwest::Response {
    reqwest::Client::new()
        .get(format!("{}{path}", fake.url))
        .bearer_auth(token)
        .send()
        .await
        .expect("the fake answers")
}

async fn get_json(fake: &FakeGitHub, path: &str, token: &str) -> Value {
    let response = get(fake, path, token).await;
    assert_eq!(response.status(), 200, "GET {path}");
    response.json().await.expect("a JSON answer")
}

async fn repository_ids(fake: &FakeGitHub, token: &str) -> Vec<u64> {
    get_json(fake, "/installation/repositories?per_page=100", token).await["repositories"]
        .as_array()
        .expect("repositories")
        .iter()
        .map(|r| r["id"].as_u64().expect("an ID"))
        .collect()
}

#[tokio::test]
async fn an_installation_finds_its_own_repositories_among_two_thousand_organisations() {
    let fake = FakeGitHub::start().await;
    let orgs: Vec<Org> = (0..2_000)
        .map(|i| fake.add_org(&format!("org-{i}"), &format!("slug-{i}")))
        .collect();
    let (org, neighbour) = (&orgs[1_234], &orgs[1_235]);
    fake.set_storage_selection(org, StorageSelection::AllRepositories);
    let engine = fake.add_repo(org, "engine");
    let tools = fake.add_repo(org, "tools");
    fake.add_repo(neighbour, "engine");

    let jwt = app_jwt(STORAGE_APP_ID);
    let installation = get_json(&fake, "/orgs/ORG-1234/installation", &jwt).await;
    assert_eq!(installation["id"], org.storage_installation);
    let token = installation_token(&fake, STORAGE_APP_ID, org.storage_installation).await;

    assert_eq!(
        repository_ids(&fake, &token).await,
        [org.storage_repo, engine, tools]
    );
    assert_eq!(
        get_json(&fake, "/repos/org-1234/engine", &token).await["id"],
        engine
    );
    assert_eq!(
        get(&fake, "/repos/org-1235/engine", &token).await.status(),
        404
    );

    fake.rename_repo(engine, "motor");
    assert_eq!(
        get(&fake, "/repos/org-1234/engine", &token).await.status(),
        404
    );
    assert_eq!(
        get_json(&fake, "/repos/org-1234/motor", &token).await["id"],
        engine
    );

    fake.delete_repo(tools);
    assert_eq!(
        repository_ids(&fake, &token).await,
        [org.storage_repo, engine]
    );
}
