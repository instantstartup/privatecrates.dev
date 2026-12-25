//! GitHub's rate limits and outages: what we do when GitHub says wait, or fails for a moment.

use crate::common::{Crate, DiscoverAll, Harness, error_code};
use privatecrates_testkit::ratelimit::Principal;

const ASSETS: &str = "/releases/assets/";

/// A published crate, and a token that can read it.
async fn published(h: &Harness) -> String {
    let repo = h.repo("story-engine");
    h.publish_from_ci(
        "acme/story-engine",
        repo,
        &Crate::new("story_engine", "0.2.0", "acme/story-engine"),
    )
    .await;
    h.fake.add_user("alice", "ghu_", &[(repo, false)])
}

async fn download(h: &Harness, reader: &str) -> reqwest::Response {
    h.get("/api/v1/crates/story_engine/0.2.0/download", Some(reader))
        .await
}

fn asset_calls(h: &Harness) -> usize {
    h.fake.calls().iter().filter(|c| c.contains(ASSETS)).count()
}

#[tokio::test]
async fn a_short_wait_is_taken_inside_the_request() {
    let h = Harness::start().await;
    let reader = published(&h).await;
    h.fake.fail_next(ASSETS, 429, &[("retry-after", "1")], "");
    let response = download(&h, &reader).await;
    assert_eq!(response.status(), 302);
    assert_eq!(asset_calls(&h), 2);
}

#[tokio::test]
async fn a_long_wait_is_passed_to_cargo_and_github_is_left_alone() {
    let h = Harness::start().await;
    let reader = published(&h).await;
    h.fake.fail_next(
        ASSETS,
        403,
        &[("retry-after", "120"), ("x-ratelimit-remaining", "40")],
        r#"{"message":"You have exceeded a secondary rate limit."}"#,
    );
    let response = download(&h, &reader).await;
    assert_eq!(response.status(), 503);
    assert_eq!(response.headers()["retry-after"], "120");
    assert_eq!(error_code(response).await, "github::rate_limited");
    assert_eq!(asset_calls(&h), 1);

    // Until GitHub said, nothing more is sent with that installation's token: the next caller waits too.
    let response = download(&h, &reader).await;
    assert_eq!(response.status(), 503);
    let wait: u64 = response.headers()["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((110..=120).contains(&wait), "{wait}");
    assert_eq!(asset_calls(&h), 1);
}

#[tokio::test]
async fn a_secondary_limit_without_a_time_waits_a_minute() {
    let h = Harness::start().await;
    let reader = published(&h).await;
    h.fake.fail_next(
        ASSETS,
        403,
        &[],
        r#"{"message":"You have exceeded a secondary rate limit. Please wait a few minutes before you try again."}"#,
    );
    let response = download(&h, &reader).await;
    assert_eq!(response.status(), 503);
    assert_eq!(response.headers()["retry-after"], "60");
}

#[tokio::test]
async fn a_permission_refusal_is_not_a_rate_limit() {
    let h = Harness::start().await;
    let reader = published(&h).await;
    h.fake.fail_next(
        ASSETS,
        403,
        &[],
        r#"{"message":"Resource not accessible by integration"}"#,
    );
    let response = download(&h, &reader).await;
    assert_ne!(response.status(), 503);
    assert!(response.headers().get("retry-after").is_none());
    // And nothing was paused: the next download works.
    assert_eq!(download(&h, &reader).await.status(), 302);
}

#[tokio::test]
async fn a_passing_github_outage_is_retried() {
    let h = Harness::start().await;
    let reader = published(&h).await;
    h.fake.fail_next(ASSETS, 502, &[], "Bad gateway");
    h.fake.fail_next(ASSETS, 504, &[], "Gateway timeout");
    let response = download(&h, &reader).await;
    assert_eq!(response.status(), 302);
    assert_eq!(asset_calls(&h), 3);
}

/// Before an organisation runs out of GitHub allowance, the people who would notice are told: in `cargo publish`,
/// and on the account page.
#[tokio::test]
async fn a_low_allowance_is_warned_about_before_it_runs_out() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    let first = Crate::new("story_engine", "0.1.0", "acme/story-engine");
    h.publish_from_ci("acme/story-engine", repo, &first).await;

    // Plenty left: no warning.
    h.fake.set_allowance(4_000, 5_000);
    let second = Crate::new("story_engine", "0.2.0", "acme/story-engine");
    let token = h.publish_token("acme/story-engine", repo, "release.yml", &second);
    let body: serde_json::Value = h.publish(&second, &token).await.json().await.unwrap();
    assert_eq!(body["warnings"]["other"], serde_json::json!([]));

    // 420 of 5,000 left, less each call made since: the tighter of the two installations is reported.
    h.fake.set_allowance(420, 5_000);
    let installations =
        [h.org.reader_installation, h.org.storage_installation].map(Principal::Installation);
    let calls = |h: &Harness| installations.clone().map(|i| h.fake.calls_by(&i));
    let before = calls(&h);
    let left = |h: &Harness| {
        let spent = calls(h)
            .into_iter()
            .zip(&before)
            .map(|(after, before)| after - before);
        420 - spent.max().unwrap()
    };
    let third = Crate::new("story_engine", "0.3.0", "acme/story-engine");
    let token = h.publish_token("acme/story-engine", repo, "release.yml", &third);
    let body: serde_json::Value = h.publish(&third, &token).await.json().await.unwrap();
    let warning = body["warnings"]["other"][0].as_str().unwrap().to_owned();
    let remaining = left(&h);
    let used = (1.0 - remaining as f64 / 5_000.0) * 100.0;
    let expected = format!(
        "acme has used {used:.0}% of its hourly GitHub API allowance ({remaining} of 5000 calls left until"
    );
    assert!(warning.starts_with(&expected), "{warning}");
    assert!(warning.contains(&h.apex("/docs/setup#limits")), "{warning}");

    // The account page says the same.
    let admin = h.fake.add_user("ada", "ghu_", &[(repo, true)]);
    h.fake.add_member(&admin, &h.org, "admin");
    let session = h.sign_in(&admin).await;
    let doc: serde_json::Value = h
        .api_get("/api/session", &session)
        .await
        .json()
        .await
        .unwrap();
    let allowance = &doc["orgs"][0]["tenant"]["github_allowance"];
    assert_eq!(allowance["remaining"], left(&h));
    assert_eq!(allowance["limit"], 5_000);
    assert_eq!(allowance["running_low"], true);
}

/// A developer who can read hundreds of repositories: every page of them is fetched, a few at a time, so a crate
/// owned by the last repository is as readable as one owned by the first.
#[tokio::test]
async fn a_developer_with_many_repositories_reads_crates_on_every_page() {
    let h = Harness::start().await;
    let repos: Vec<u64> = (0..250)
        .map(|i| h.repo(&format!("service-{i:03}")))
        .collect();
    let last = *repos.last().unwrap();
    h.publish_from_ci(
        "acme/service-249",
        last,
        &Crate::new("service_249", "0.1.0", "acme/service-249"),
    )
    .await;
    let access: Vec<(u64, bool)> = repos.iter().map(|&id| (id, false)).collect();
    let developer = h.fake.add_user("dev", "ghu_", &access);
    h.fake.clear_calls();
    let response = h.get("/index/se/rv/service_249", Some(&developer)).await;
    assert_eq!(response.status(), 200);
    let pages = h
        .fake
        .calls()
        .iter()
        .filter(|c| c.contains("/user/installations/"))
        .count();
    assert_eq!(pages, 3);
}

/// Made-up tokens cost us GitHub calls to check; past a burst, the rest are refused without asking GitHub, so a
/// flood of them cannot make GitHub block us.
#[tokio::test]
async fn a_flood_of_made_up_tokens_does_not_reach_github() {
    let h = Harness::start().await;
    // A crate's owning repository is what a token is checked against; with none, no token reaches GitHub.
    let owner = h.repo("story-engine");
    h.publish_from_ci(
        "acme/story-engine",
        owner,
        &Crate::new("story_engine", "0.1.0", "acme/story-engine"),
    )
    .await;
    h.fake.clear_calls();
    let mut refused = 0;
    for i in 0..250 {
        let response = h
            .get("/index/config.json", Some(&format!("gho_madeup{i:04}")))
            .await;
        if response.status() == 429 {
            assert!(response.headers().contains_key("retry-after"));
            assert_eq!(error_code(response).await, "auth::too_many_new_tokens");
            refused += 1;
        }
    }
    // The harness's limits refill too slowly for any token to come back during the loop: exactly the organisation's
    // share is admitted, whatever the runner's speed.
    let burst = crate::common::NEW_TOKENS_PER_ORGANISATION.burst as usize;
    assert_eq!(refused, 250 - burst, "{refused}");
    // Only the share's worth went to GitHub: each admitted token is checked once, by asking whether it can read
    // the crate's owning repository, and GitHub's 401 ends the request there.
    let checks = h
        .fake
        .calls()
        .iter()
        .filter(|c| c.starts_with("GET /repositories/"))
        .count();
    assert_eq!(checks, burst, "{:?}", h.fake.calls());

    // A string that cannot be a GitHub token never reaches it at all.
    h.fake.clear_calls();
    let response = h.get("/index/config.json", Some("not a token!")).await;
    assert_eq!(response.status(), 401);
    assert!(h.fake.calls().is_empty(), "{:?}", h.fake.calls());
}

/// A token GitHub accepted before is checked again without waiting behind tokens not seen before: its user is served
/// while made-up tokens are refused.
#[tokio::test]
async fn a_known_token_is_served_while_new_tokens_wait() {
    let h = Harness::start().await;
    // Made-up tokens are checked against a crate's owning repository: publish one so they reach the limit.
    let repo = h.repo("story-engine");
    h.publish_from_ci(
        "acme/story-engine",
        repo,
        &Crate::new("story_engine", "0.1.0", "acme/story-engine"),
    )
    .await;
    let alice = h.fake.add_user("alice", "ghu_", &[(repo, false)]);
    assert_eq!(
        h.get("/index/config.json", Some(&alice)).await.status(),
        200
    );
    // Made-up tokens spend acme's share of new-token checks, and the next one is refused.
    let share = crate::common::NEW_TOKENS_PER_ORGANISATION.burst;
    let mut refused = false;
    for i in 0..=share {
        let response = h
            .get("/index/config.json", Some(&format!("gho_madeup{i:04}")))
            .await;
        if response.status() == 429 {
            refused = true;
            break;
        }
    }
    assert!(refused, "no new token was refused");

    // The user's cached access is dropped, as a webhook does: their token is checked with GitHub again, and served.
    h.state
        .permissions
        .forget_installation(h.org.reader_installation)
        .await;
    h.fake.clear_calls();
    assert_eq!(
        h.get("/index/config.json", Some(&alice)).await.status(),
        200
    );
    assert!(
        h.fake
            .calls()
            .iter()
            .any(|c| c.starts_with("GET /user/installations/")),
        "{:?}",
        h.fake.calls()
    );
}

/// One organisation's new tokens past its share are refused; another organisation's new tokens are still checked,
/// and the first organisation's known tokens still served.
#[tokio::test]
async fn one_organisation_spending_its_new_tokens_leaves_another_served() {
    let h = Harness::start().await;
    // Made-up tokens are checked against a crate's owning repository: publish one so they reach the limit.
    let repo = h.repo("story-engine");
    h.publish_from_ci(
        "acme/story-engine",
        repo,
        &Crate::new("story_engine", "0.1.0", "acme/story-engine"),
    )
    .await;
    let alice = h.fake.add_user("alice", "ghu_", &[(repo, false)]);
    let globex = h.fake.add_org("globex", "globex");
    h.state.discover().await.unwrap();
    let tools = h.fake.add_repo(&globex, "tools");
    let gina = h.fake.add_user("gina", "ghu_", &[(tools, false)]);
    assert_eq!(
        h.get("/index/config.json", Some(&alice)).await.status(),
        200
    );

    // Alice's first check took one of acme's share; made-up tokens take the rest, and the next is refused.
    let share = crate::common::NEW_TOKENS_PER_ORGANISATION.burst;
    for i in 1..share {
        let response = h
            .get("/index/config.json", Some(&format!("gho_madeup{i:04}")))
            .await;
        assert_ne!(response.status(), 429, "token {i}");
    }
    let response = h.get("/index/config.json", Some("gho_madeuplast")).await;
    assert_eq!(response.status(), 429);
    assert_eq!(error_code(response).await, "auth::too_many_new_tokens");

    // Globex's new token is checked and served.
    let response = h
        .client
        .get(format!(
            "http://globex.localhost:{}/index/config.json",
            h.port
        ))
        .header("Authorization", &gina)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);

    // Acme's known token, its cached access dropped, is checked again and served.
    h.state
        .permissions
        .forget_installation(h.org.reader_installation)
        .await;
    assert_eq!(
        h.get("/index/config.json", Some(&alice)).await.status(),
        200
    );
}

/// The server's own stack: compressed uploads are refused before anything reads them, and large responses go out
/// compressed when the client accepts it.
#[tokio::test]
async fn compressed_uploads_are_refused_and_large_responses_compressed() {
    let h = Harness::start().await;
    let response = h
        .client
        .put(h.url("/api/v1/crates/new"))
        .header("Authorization", "gho_whoever")
        .header("Content-Encoding", "gzip")
        .body(vec![0u8; 64])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 415);
    assert_eq!(error_code(response).await, "request::compressed_body");

    // The registry's sign-in page is a few kilobytes of HTML.
    let response = h
        .client
        .get(h.url("/login"))
        .header("Accept-Encoding", "gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-encoding"], "gzip");

    // The account API marks its answers no-store, as they concern a signed-in person: never compressed, so a
    // secret in one cannot leak through its compressed length.
    let response = h
        .client
        .get(h.apex("/api/errors"))
        .header("Accept-Encoding", "gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert!(response.headers().get("content-encoding").is_none());
}
