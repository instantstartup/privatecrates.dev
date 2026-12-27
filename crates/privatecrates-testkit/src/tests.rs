//! The fake answered through its HTTP routes, as the services under test call it.

use std::{collections::BTreeMap, io::Read, time::Duration};

use serde_json::{Value, json};

use crate::{
    FakeGitHub, Org, READER_CLIENT_ID, READER_CLIENT_SECRET, STORAGE_APP_ID, StorageSelection,
    ratelimit::Principal,
};

/// An App JWT for `app`, signed with the fake Apps' key.
fn app_jwt(app: u64) -> String {
    jsonwebtoken::encode(
        &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256),
        &json!({ "iss": app.to_string(), "exp": crate::now() + 600 }),
        &jsonwebtoken::EncodingKey::from_rsa_pem(crate::app_private_key().as_bytes())
            .expect("the test key"),
    )
    .expect("sign an App JWT")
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

fn header<'r>(response: &'r reqwest::Response, name: &str) -> &'r str {
    response.headers()[name].to_str().expect("a text header")
}

#[tokio::test]
async fn a_files_newest_commit_and_its_blob_at_a_commit_are_answered() {
    let fake = FakeGitHub::start().await;
    let org = fake.add_org("acme", "acme");
    let repo = org.storage_repo;
    fake.commit_file(repo, "index/a", "zero\n", "Edit", Some("alice"));
    fake.commit_as_storage_app(repo, "index/a", "one\n", "Publish a 1.0.0");
    fake.write_file(repo, "owners/a.toml", "repository_id = 1\n");
    // A merge changes the file, and the file's history leaves it out.
    fake.merge_file(repo, "index/a", "two\n");
    let app_commit = fake
        .commits(repo)
        .into_iter()
        .find(|c| c.message == "Publish a 1.0.0")
        .expect("the App's commit")
        .sha;
    let token = installation_token(&fake, STORAGE_APP_ID, org.storage_installation).await;

    let newest = get_json(
        &fake,
        "/repos/acme/crates-store/commits?sha=main&path=index/a&per_page=1",
        &token,
    )
    .await;
    assert_eq!(newest.as_array().map(Vec::len), Some(1));
    assert_eq!(newest[0]["sha"], app_commit.as_str());
    assert_eq!(newest[0]["author"]["login"], crate::STORAGE_APP_LOGIN);
    assert_eq!(newest[0]["commit"]["verification"]["verified"], true);

    let contents = |at: &str| format!("/repos/acme/crates-store/contents/index/a{at}");
    let then = get_json(&fake, &contents(&format!("?ref={app_commit}")), &token).await;
    assert_eq!(then["sha"], crate::blob_sha("one\n").as_str());
    let now = get_json(&fake, &contents(""), &token).await;
    assert_eq!(now["sha"], crate::blob_sha("two\n").as_str());
    let missing = "/repos/acme/crates-store/contents/index/b";
    assert_eq!(get(&fake, missing, &token).await.status(), 404);
}

#[test]
fn blob_shas_are_gits() {
    for (content, sha) in [
        ("", "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"),
        ("hello\n", "ce013625030ba8dba906f756967f9e9ca394464a"),
    ] {
        assert_eq!(crate::blob_sha(content), sha, "{content:?}");
    }
}

#[tokio::test]
async fn check_token_answers_only_tokens_issued_to_the_app_asking() {
    let fake = FakeGitHub::start().await;
    let reader = fake.add_user("alice", "ghu_", &[]);
    let other = fake.add_user_for_client("bob", "Iv1.other", &[]);
    let check = |token: &str, secret: &str| {
        reqwest::Client::new()
            .post(format!(
                "{}/applications/{READER_CLIENT_ID}/token",
                fake.url
            ))
            .basic_auth(READER_CLIENT_ID, Some(secret))
            .json(&json!({ "access_token": token }))
            .send()
    };
    let response = check(&reader, READER_CLIENT_SECRET).await.unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["app"]["client_id"], READER_CLIENT_ID);
    assert_eq!(body["user"]["login"], "alice");
    let statuses = [
        check(&other, READER_CLIENT_SECRET).await.unwrap().status(),
        check("ghu_unknown", READER_CLIENT_SECRET)
            .await
            .unwrap()
            .status(),
        check(&reader, "wrong-secret").await.unwrap().status(),
    ];
    assert_eq!(statuses, [404, 404, 401]);
    assert_eq!(fake.check_token_calls(), 4);
}

#[tokio::test]
async fn handler_time_counts_the_requests_answered() {
    let fake = FakeGitHub::start().await;
    assert_eq!(fake.handler_time(), Duration::ZERO);
    let org = fake.add_org("acme", "acme");
    assert_eq!(fake.handler_time(), Duration::ZERO, "setup answers nothing");
    installation_token(&fake, STORAGE_APP_ID, org.storage_installation).await;
    assert!(fake.handler_time() > Duration::ZERO);
}

#[tokio::test]
async fn user_token_calls_count_user_tokens_alone() {
    let fake = FakeGitHub::start().await;
    let org = fake.add_org("acme", "acme");
    let installation = installation_token(&fake, STORAGE_APP_ID, org.storage_installation).await;
    let alice = fake.add_user("alice", "ghu_", &[]);
    let bob = fake.add_user("bob", "ghu_", &[]);
    get(&fake, "/installation/repositories", &installation).await;
    get(&fake, "/user", &alice).await;
    get(&fake, "/user", &bob).await;
    get(&fake, "/user", &bob).await;
    assert_eq!(fake.user_token_calls(), 3);
}

#[tokio::test]
async fn fail_next_still_answers_once() {
    let fake = FakeGitHub::start().await;
    let org = fake.add_org("acme", "acme");
    let token = installation_token(&fake, STORAGE_APP_ID, org.storage_installation).await;
    fake.fail_next("/installation/repositories", 502, &[], "bad gateway");
    let statuses = [
        get(&fake, "/installation/repositories", &token)
            .await
            .status(),
        get(&fake, "/installation/repositories", &token)
            .await
            .status(),
    ];
    assert_eq!(statuses, [502, 200]);
}

#[tokio::test]
async fn fail_every_answers_until_cleared() {
    let fake = FakeGitHub::start().await;
    let org = fake.add_org("acme", "acme");
    let token = installation_token(&fake, STORAGE_APP_ID, org.storage_installation).await;
    fake.fail_every("", 503, &[("retry-after", "30")], "down");
    for _ in 0..3 {
        let response = get(&fake, "/installation/repositories", &token).await;
        assert_eq!(response.status(), 503);
        assert_eq!(header(&response, "retry-after"), "30");
    }
    fake.clear_faults();
    let response = get(&fake, "/installation/repositories", &token).await;
    assert_eq!(response.status(), 200);
}

#[tokio::test]
async fn peak_in_flight_counts_overlapping_requests() {
    let fake = FakeGitHub::start().await;
    let org = fake.add_org("acme", "acme");
    let token = installation_token(&fake, STORAGE_APP_ID, org.storage_installation).await;
    let hold = fake.hold("/app/installations");
    let jwt = app_jwt(STORAGE_APP_ID);
    let list = || get(&fake, "/app/installations", &jwt);
    let release = async {
        hold.until_held(5).await;
        hold.release();
    };
    let (_, answers) = tokio::join!(release, async {
        tokio::join!(
            list(),
            list(),
            list(),
            list(),
            list(),
            get(&fake, "/installation/repositories", &token),
        )
    });
    for status in [
        answers.0.status(),
        answers.1.status(),
        answers.2.status(),
        answers.3.status(),
        answers.4.status(),
        answers.5.status(),
    ] {
        assert_eq!(status, 200);
    }
    assert_eq!(fake.peak_in_flight("/app/installations"), 5);
    assert_eq!(fake.peak_in_flight("/installation/repositories"), 1);
    assert_eq!(fake.peak_in_flight("/nowhere"), 0);

    // Cleared with the calls: only what overlaps afterwards counts.
    fake.clear_calls();
    assert_eq!(fake.peak_in_flight("/app/installations"), 0);
    let hold = fake.hold("/app/installations");
    let release = async {
        hold.until_held(2).await;
        hold.release();
    };
    let (_, answers) = tokio::join!(release, async { tokio::join!(list(), list()) });
    assert_eq!(answers.0.status(), 200);
    assert_eq!(answers.1.status(), 200);
    assert_eq!(fake.peak_in_flight("/app/installations"), 2);
    assert_eq!(fake.calls().len(), 2);
}

#[tokio::test]
async fn an_installation_past_its_hourly_budget_is_refused_until_the_hour_resets() {
    let fake = FakeGitHub::start().await;
    let org = fake.add_org("acme", "acme");
    let token = installation_token(&fake, STORAGE_APP_ID, org.storage_installation).await;
    fake.set_allowance(2, 5_000);

    let mut resets = Vec::new();
    for (remaining, used) in [("1", "4999"), ("0", "5000")] {
        let response = get(&fake, "/installation/repositories", &token).await;
        assert_eq!(response.status(), 200);
        assert_eq!(header(&response, "x-ratelimit-limit"), "5000");
        assert_eq!(header(&response, "x-ratelimit-remaining"), remaining);
        assert_eq!(header(&response, "x-ratelimit-used"), used);
        resets.push(header(&response, "x-ratelimit-reset").to_owned());
    }

    let refused = get(&fake, "/installation/repositories", &token).await;
    assert_eq!(refused.status(), 403);
    assert_eq!(header(&refused, "x-ratelimit-remaining"), "0");
    resets.push(header(&refused, "x-ratelimit-reset").to_owned());
    assert_eq!(resets[0], resets[1]);
    assert_eq!(resets[1], resets[2], "the refusal names the hour's reset");
    let body: Value = refused.json().await.expect("a JSON answer");
    assert_eq!(
        body["message"],
        format!(
            "API rate limit exceeded for installation ID {}.",
            org.storage_installation
        )
    );

    fake.advance_clock(Duration::from_secs(3_600));
    let response = get(&fake, "/installation/repositories", &token).await;
    assert_eq!(response.status(), 200);
    assert_eq!(header(&response, "x-ratelimit-remaining"), "4999");
    let reset: u64 = header(&response, "x-ratelimit-reset")
        .parse()
        .expect("seconds");
    let first: u64 = resets[0].parse().expect("seconds");
    assert!(reset >= first + 3_600, "a new hour: {reset} after {first}");

    assert_eq!(
        fake.calls_by(&Principal::Installation(org.storage_installation)),
        4
    );
}

#[tokio::test]
async fn an_asset_asked_for_with_two_accept_headers_answers_its_description() {
    let fake = FakeGitHub::start().await;
    let org = fake.add_org("acme", "acme");
    fake.add_release(org.storage_repo, "lib-1.0.0", "lib-1.0.0.crate", b"bytes");
    let token = installation_token(&fake, STORAGE_APP_ID, org.storage_installation).await;
    let release = get_json(
        &fake,
        "/repos/acme/crates-store/releases/tags/lib-1.0.0",
        &token,
    )
    .await;
    let id = release["assets"][0]["id"].as_u64().expect("an asset ID");
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("a client");
    let ask = |accept: &[&str]| {
        let mut request = client
            .get(format!(
                "{}/repos/acme/crates-store/releases/assets/{id}",
                fake.url
            ))
            .bearer_auth(&token);
        for value in accept {
            request = request.header("Accept", *value);
        }
        request.send()
    };

    for accept in [
        &["application/vnd.github+json", "application/octet-stream"][..],
        &[],
    ] {
        let response = ask(accept).await.expect("the fake answers");
        assert_eq!(response.status(), 200, "Accept {accept:?}");
        let description: Value = response.json().await.expect("a JSON answer");
        assert_eq!(description["name"], "lib-1.0.0.crate", "Accept {accept:?}");
    }
    let response = ask(&["application/octet-stream"])
        .await
        .expect("the fake answers");
    assert_eq!(response.status(), 302);
    assert!(header(&response, "location").starts_with(&format!("{}/signed/", fake.url)));
}

#[tokio::test]
async fn a_release_takes_an_asset_larger_than_two_megabytes() {
    let fake = FakeGitHub::start().await;
    let org = fake.add_org("acme", "acme");
    let token = installation_token(&fake, STORAGE_APP_ID, org.storage_installation).await;
    let client = reqwest::Client::new();
    let release: Value = client
        .post(format!("{}/repos/acme/crates-store/releases", fake.url))
        .bearer_auth(&token)
        .json(&json!({ "tag_name": "big-1.0.0", "body": "", "draft": true }))
        .send()
        .await
        .expect("the fake answers")
        .json()
        .await
        .expect("a JSON answer");
    let id = release["id"].as_u64().expect("a release ID");

    let upload = client
        .post(format!(
            "{}/uploads/repos/acme/crates-store/releases/{id}/assets?name=big-1.0.0.crate",
            fake.url
        ))
        .bearer_auth(&token)
        .body(vec![0u8; 5_000_000])
        .send()
        .await
        .expect("the fake answers");
    assert_eq!(upload.status(), 201);
    let asset: Value = upload.json().await.expect("a JSON answer");
    assert_eq!(asset["name"], "big-1.0.0.crate");
    assert_eq!(asset["size"], 5_000_000);
}

#[tokio::test]
async fn tarball_holds_the_branch_files() {
    let fake = FakeGitHub::start().await;
    let org = fake.add_org("acme", "acme");
    fake.write_file(
        org.storage_repo,
        "owners/engine.toml",
        "repository_id = 1\n",
    );
    let token = installation_token(&fake, STORAGE_APP_ID, org.storage_installation).await;
    let redirect = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("a client")
        .get(format!("{}/repos/acme/crates-store/tarball/main", fake.url))
        .bearer_auth(&token)
        .send()
        .await
        .expect("the fake answers");
    assert_eq!(redirect.status(), 302);
    let location = header(&redirect, "location").to_owned();
    let download = reqwest::get(&location).await.expect("the fake answers");
    assert_eq!(download.status(), 200);
    let archive = download.bytes().await.expect("the archive");
    assert_eq!(
        fake.calls_by(&Principal::Installation(org.storage_installation)),
        1,
        "the API call is counted, the download not"
    );
    assert_eq!(
        get(&fake, &location[fake.url.len()..], &token)
            .await
            .status(),
        400,
        "the download refuses credentials"
    );

    let mut files = BTreeMap::new();
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(&archive[..]));
    for entry in archive.entries().expect("a tar.gz") {
        let mut entry = entry.expect("an entry");
        if entry.header().entry_type().is_file() {
            let path = entry
                .path()
                .expect("a path")
                .to_str()
                .expect("UTF-8")
                .to_owned();
            let mut content = String::new();
            entry.read_to_string(&mut content).expect("text");
            files.insert(path, content);
        }
    }
    let commit = fake
        .commits(org.storage_repo)
        .last()
        .expect("a commit")
        .sha
        .clone();
    let top = format!("acme-crates-store-{}", &commit[..7]);
    assert_eq!(
        files,
        BTreeMap::from([
            (
                format!("{top}/owners/engine.toml"),
                "repository_id = 1\n".to_owned()
            ),
            (
                format!("{top}/privatecrates.toml"),
                "slug = \"acme\"\n".to_owned()
            ),
        ])
    );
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
async fn storage_selection_is_reported_as_github_does() {
    let fake = FakeGitHub::start().await;
    let org = fake.add_org("acme", "acme");
    let selection = |app, installation| {
        let fake = &fake;
        async move {
            let token = installation_token(fake, app, installation).await;
            get_json(fake, "/installation/repositories?per_page=100", &token).await
                ["repository_selection"]
                .clone()
        }
    };
    let storage = || selection(STORAGE_APP_ID, org.storage_installation);

    assert_eq!(storage().await, "selected");
    fake.set_storage_selection(&org, StorageSelection::NoRepository);
    assert_eq!(storage().await, "selected");
    fake.set_storage_selection(&org, StorageSelection::AllRepositories);
    assert_eq!(storage().await, "all");
    assert_eq!(
        selection(crate::READER_APP_ID, org.reader_installation).await,
        "all"
    );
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

#[tokio::test]
async fn a_transferred_repository_leaves_the_old_installation_and_keeps_its_collaborators() {
    let fake = FakeGitHub::start().await;
    let org = fake.add_org("acme", "acme");
    let elsewhere = fake.add_org("elsewhere", "elsewhere");
    let engine = fake.add_repo(&org, "engine");
    let pat = fake.add_user("dana", "ghp_", &[(engine, true)]);
    let old = installation_token(&fake, crate::READER_APP_ID, org.reader_installation).await;
    let new = installation_token(&fake, crate::READER_APP_ID, elsewhere.reader_installation).await;

    fake.transfer_repo(engine, &elsewhere);
    assert_eq!(repository_ids(&fake, &old).await, [org.storage_repo]);
    assert_eq!(
        repository_ids(&fake, &new).await,
        [elsewhere.storage_repo, engine]
    );
    let repo = get_json(&fake, &format!("/repositories/{engine}"), &pat).await;
    assert_eq!(repo["full_name"], "elsewhere/engine");
    assert_eq!(repo["owner"]["id"], elsewhere.id);
    assert_eq!(repo["permissions"]["push"], true);
}
