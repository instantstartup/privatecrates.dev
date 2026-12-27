//! The website's sign-in, session and account API (docs/website-api.md).

use crate::common::{Crate, DiscoverAll, Harness, Options, cookie, error_code};
use privatecrates_common::TERMS_VERSION;
use privatecrates_server::{
    github::AppKind,
    records::{Accepted, StoredRepo},
};
use privatecrates_testkit::{Org, READER_APP_ID, STORAGE_APP_ID, StorageSelection};
use serde_json::{Value, json};

/// A signed-in admin of the harness's `acme` organisation.
async fn admin(h: &Harness) -> (String, String) {
    let token = h.fake.add_user("alice", "ghu_", &[]);
    h.fake.add_member(&token, &h.org, "admin");
    let session = h.sign_in(&token).await;
    (token, session)
}

fn steps(onboarding: &Value) -> Vec<(String, String)> {
    onboarding["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["id"].as_str().unwrap().to_owned(),
                s["status"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

fn statuses(onboarding: &Value) -> Vec<String> {
    steps(onboarding).into_iter().map(|(_, s)| s).collect()
}

/// `terms_accepted` for the first organisation in the session.
async fn terms_accepted(h: &Harness, session: &str) -> Value {
    let doc: Value = h
        .api_get("/api/session", session)
        .await
        .json()
        .await
        .unwrap();
    doc["orgs"][0]["terms_accepted"].clone()
}

/// The organisation's recorded acceptance of the current terms.
async fn acceptance(h: &Harness, org_id: u64) -> Option<Accepted> {
    h.state
        .terms
        .records()
        .acceptance(org_id, TERMS_VERSION)
        .await
        .unwrap()
}

#[tokio::test]
async fn sign_in_round_trip() {
    let h = Harness::start().await;
    let response = h.api_get("/api/session", "").await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let body: Value = response.json().await.unwrap();
    let install_url = format!("{}/apps/privatecrates-reader/installations/new", h.fake.url);
    let terms = json!({ "version": TERMS_VERSION, "url": h.apex("/legal/terms") });
    assert_eq!(
        body,
        json!({
            "user": null, "orgs": [], "install_url": install_url, "preview": true,
            "stripe_test_mode": false, "terms": terms,
        })
    );

    let (_, session) = admin(&h).await;
    let body: Value = h
        .api_get("/api/session", &session)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(body["user"]["login"], "alice");
    assert_eq!(body["install_url"], install_url);
    assert_eq!(body["preview"], true);
    assert_eq!(body["terms"], terms);
    let orgs = body["orgs"].as_array().unwrap();
    assert_eq!(orgs.len(), 1);
    assert_eq!(orgs[0]["login"], "acme");
    assert_eq!(orgs[0]["id"], h.org.id);
    assert_eq!(orgs[0]["role"], "admin");
    assert_eq!(orgs[0]["tenant"]["slug"], "acme");
    assert_eq!(orgs[0]["tenant"]["registry_url"], h.base());
    // Billing is not configured: there is no Stripe status, and the plan follows the member count.
    assert_eq!(orgs[0]["tenant"]["status"], Value::Null);
    assert_eq!(orgs[0]["members"], 1);
    assert_eq!(orgs[0]["plan"], "free");
    // Set up before the terms: it keeps working, and an admin is asked to accept them.
    assert_eq!(orgs[0]["terms_accepted"], false);

    let logout = h.api_post("/auth/logout", &session).send().await.unwrap();
    assert_eq!(logout.status(), 204);
    let cleared = cookie(&logout, "__Host-pc_session").unwrap();
    assert_eq!(cleared, "__Host-pc_session=");
    let header = logout.headers()["set-cookie"].to_str().unwrap();
    assert!(header.contains("Max-Age=0"), "{header}");
    assert_host_only(&logout);
}

/// Every cookie the response sets meets the `__Host-` prefix's rules, so browsers keep it to this host alone.
fn assert_host_only(response: &reqwest::Response) {
    let set_cookies: Vec<_> = response
        .headers()
        .get_all("set-cookie")
        .iter()
        .map(|v| v.to_str().unwrap())
        .collect();
    assert!(!set_cookies.is_empty());
    for set_cookie in set_cookies {
        assert!(set_cookie.starts_with("__Host-"), "{set_cookie}");
        assert!(set_cookie.contains("; Path=/; "), "{set_cookie}");
        assert!(set_cookie.contains("; Secure"), "{set_cookie}");
        assert!(!set_cookie.contains("Domain="), "{set_cookie}");
    }
}

#[tokio::test]
async fn the_session_says_when_billing_is_in_stripe_test_mode() {
    for (preview, expected) in [(false, true), (true, false)] {
        let h = Harness::start_with(Options {
            preview,
            stripe: true,
            ..Options::default()
        })
        .await;
        let (_, session) = admin(&h).await;
        for signed_in in ["", session.as_str()] {
            let body: Value = h
                .api_get("/api/session", signed_in)
                .await
                .json()
                .await
                .unwrap();
            assert_eq!(body["stripe_test_mode"], expected, "preview {preview}");
        }
    }
}

#[tokio::test]
async fn signing_out_everywhere_ends_every_device_and_nobody_elses() {
    let h = Harness::start().await;
    // Reading the storage repository alone does not make a registry user.
    h.repo("story-engine");
    let repos = h.fake.org_repos(&h.org);
    let read: Vec<(u64, bool)> = repos.iter().map(|&id| (id, false)).collect();
    let laptop = h.fake.add_user("alice", "ghu_", &read);
    h.fake.add_member(&laptop, &h.org, "member");
    let browser = h.fake.another_token(&laptop);
    let colleague = h.fake.add_user("bob", "ghu_", &read);
    let session = h.sign_in(&browser).await;
    // Cached, as during a build.
    for token in [&laptop, &colleague] {
        assert_eq!(h.get("/index/config.json", Some(token)).await.status(), 200);
    }

    let response = h
        .api_post("/auth/logout-everywhere", &session)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 204);
    assert_eq!(
        cookie(&response, "__Host-pc_session").unwrap(),
        "__Host-pc_session="
    );

    // The stolen laptop's token stops working at once, without waiting for the cache or GitHub's webhook.
    let response = h.get("/index/config.json", Some(&laptop)).await;
    assert_eq!(response.status(), 401);
    // The old session cookie is no longer signed in.
    let doc: Value = h
        .api_get("/api/session", &session)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(doc["user"], Value::Null);
    // A colleague is unaffected.
    assert_eq!(
        h.get("/index/config.json", Some(&colleague)).await.status(),
        200
    );
    // Signed out already: asking again needs a sign-in.
    let response = h
        .api_post("/auth/logout-everywhere", &session)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
}

#[tokio::test]
async fn signing_out_ends_this_session_and_no_other() {
    let h = Harness::start().await;
    h.repo("story-engine");
    let repos = h.fake.org_repos(&h.org);
    let read: Vec<(u64, bool)> = repos.iter().map(|&id| (id, false)).collect();
    let cli = h.fake.add_user("alice", "ghu_", &read);
    h.fake.add_member(&cli, &h.org, "member");
    let browser_a = h.sign_in(&h.fake.another_token(&cli)).await;
    let browser_b = h.sign_in(&h.fake.another_token(&cli)).await;
    let copied = browser_a.clone();

    let response = h.api_post("/auth/logout", &browser_a).send().await.unwrap();
    assert_eq!(response.status(), 204);
    assert_eq!(
        cookie(&response, "__Host-pc_session").unwrap(),
        "__Host-pc_session="
    );

    // GitHub no longer accepts the copy's token, so it is signed out.
    let doc: Value = h
        .api_get("/api/session", &copied)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(doc["user"], Value::Null);
    let doc: Value = h
        .api_get("/api/session", &browser_b)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(doc["user"]["login"], "alice");
    assert_eq!(h.get("/index/config.json", Some(&cli)).await.status(), 200);
    let revoke_token = format!(
        "DELETE /applications/{}/token",
        privatecrates_testkit::READER_CLIENT_ID
    );
    let calls = h.fake.calls();
    assert_eq!(calls.iter().filter(|c| **c == revoke_token).count(), 1);
    assert!(!calls.iter().any(|c| c.ends_with("/grant")), "{calls:?}");

    // GitHub ended the copy's token already: signing it out still clears the cookie.
    let response = h.api_post("/auth/logout", &copied).send().await.unwrap();
    assert_eq!(response.status(), 204);
    assert_eq!(
        cookie(&response, "__Host-pc_session").unwrap(),
        "__Host-pc_session="
    );
    let revokes = |calls: &[String]| calls.iter().filter(|c| **c == revoke_token).count();
    assert_eq!(revokes(&h.fake.calls()), 2);

    // A bearer token is the tool's own to end: the cookie beside it keeps its token.
    let response = h
        .api_post("/auth/logout", &browser_b)
        .bearer_auth(&cli)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 204);
    assert_eq!(revokes(&h.fake.calls()), 2);

    // GitHub failing: the error is answered and the cookie kept, so signing out can be tried again.
    h.fake.fail_every("/token", 502, &[], "");
    let response = h.api_post("/auth/logout", &browser_b).send().await.unwrap();
    assert!(!response.status().is_success(), "{}", response.status());
    assert!(response.headers().get("set-cookie").is_none());
    h.fake.clear_faults();
    let doc: Value = h
        .api_get("/api/session", &browser_b)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(doc["user"]["login"], "alice");

    // Signed out already: nothing to end.
    let calls = h.fake.calls();
    let response = h.api_post("/auth/logout", "").send().await.unwrap();
    assert_eq!(response.status(), 204);
    assert_eq!(h.fake.calls().len(), calls.len());
}

#[tokio::test]
async fn the_session_cookie_is_sealed() {
    let h = Harness::start().await;
    let token = h.fake.add_user("alice", "ghu_", &[]);
    h.fake.add_member(&token, &h.org, "admin");
    let login = h
        .client
        .get(h.apex("/auth/github/login"))
        .send()
        .await
        .unwrap();
    let location = reqwest::Url::parse(login.headers()["location"].to_str().unwrap()).unwrap();
    assert_eq!(location.path(), "/login/oauth/authorize");
    let query: std::collections::HashMap<_, _> = location.query_pairs().into_owned().collect();
    assert_eq!(query["client_id"], privatecrates_testkit::READER_CLIENT_ID);
    assert_eq!(query["redirect_uri"], h.apex("/auth/github/callback"));
    let callback = h
        .client
        .get(h.apex("/auth/github/callback"))
        .query(&[
            ("code", h.fake.web_flow_code(&token).as_str()),
            ("state", &query["state"]),
        ])
        .header("Cookie", cookie(&login, "__Host-pc_sign_in").unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(callback.status(), 302);
    assert_host_only(&login);
    assert_host_only(&callback);
    assert_eq!(callback.headers()["location"], "/account");
    let set_cookie = callback
        .headers()
        .get_all("set-cookie")
        .iter()
        .map(|v| v.to_str().unwrap().to_owned())
        .find(|v| v.starts_with("__Host-pc_session="))
        .unwrap();
    for attribute in [
        "HttpOnly",
        "Secure",
        "SameSite=Lax",
        "Path=/",
        "Max-Age=28800",
    ] {
        assert!(set_cookie.contains(attribute), "{set_cookie}");
    }
    // The token is not readable in the cookie.
    assert!(!set_cookie.contains(&token));

    let session = cookie(&callback, "__Host-pc_session").unwrap();
    let mut tampered = session.clone().into_bytes();
    let last = tampered.len() - 2;
    tampered[last] = if tampered[last] == b'A' { b'B' } else { b'A' };
    let tampered = String::from_utf8(tampered).unwrap();
    let body: Value = h
        .api_get("/api/session", &tampered)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(body["user"], Value::Null);
    let response = h.api_get("/api/orgs/acme/onboarding", &tampered).await;
    assert_eq!(response.status(), 401);
    assert_eq!(error_code(response).await, "account::sign_in_required");

    // A session from another deployment (another secret) is not accepted either.
    let forged = "__Host-pc_session=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    let body: Value = h
        .api_get("/api/session", forged)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(body["user"], Value::Null);
}

#[tokio::test]
async fn the_sign_in_state_is_checked() {
    let h = Harness::start().await;
    let token = h.fake.add_user("alice", "ghu_", &[]);
    // An off-site return_to is replaced with the account page.
    let login = h
        .client
        .get(h.apex("/auth/github/login?return_to=//evil.example/"))
        .send()
        .await
        .unwrap();
    let location = reqwest::Url::parse(login.headers()["location"].to_str().unwrap()).unwrap();
    let state = location
        .query_pairs()
        .find(|(k, _)| k == "state")
        .unwrap()
        .1
        .into_owned();
    let sign_in = cookie(&login, "__Host-pc_sign_in").unwrap();
    let callback = |state: String, cookie: Option<String>, code: String| {
        let mut request = h
            .client
            .get(h.apex("/auth/github/callback"))
            .query(&[("code", code), ("state", state)]);
        if let Some(cookie) = cookie {
            request = request.header("Cookie", cookie);
        }
        request.send()
    };

    // Started in another browser: no matching sign-in cookie.
    let response = callback(state.clone(), None, h.fake.web_flow_code(&token))
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    assert_eq!(error_code(response).await, "account::sign_in_state_invalid");
    let response = callback(
        state.clone(),
        Some("__Host-pc_sign_in=00000000000000000000000000000000".into()),
        h.fake.web_flow_code(&token),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), 400);
    // A forged state.
    let response = callback(
        "forged".into(),
        Some(sign_in.clone()),
        h.fake.web_flow_code(&token),
    )
    .await
    .unwrap();
    assert_eq!(error_code(response).await, "account::sign_in_state_invalid");
    // A code GitHub does not know.
    let response = callback(state.clone(), Some(sign_in.clone()), "stale".into())
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    assert_eq!(error_code(response).await, "account::sign_in_failed");

    let response = callback(state, Some(sign_in), h.fake.web_flow_code(&token))
        .await
        .unwrap();
    assert_eq!(response.status(), 302);
    assert_eq!(response.headers()["location"], "/account");
}

#[tokio::test]
async fn state_changing_requests_must_come_from_the_website() {
    let h = Harness::start().await;
    let (_, session) = admin(&h).await;
    let post = |origin: Option<&str>, content_type: &str| {
        let mut request = h
            .client
            .post(h.apex("/api/orgs/acme/checkout"))
            .header("Cookie", &session)
            .header("Content-Type", content_type)
            .body("{}");
        if let Some(origin) = origin {
            request = request.header("Origin", origin);
        }
        request.send()
    };
    for (origin, content_type) in [
        (None, "application/json"),
        (Some("http://evil.example"), "application/json"),
        (Some("http://acme.localhost"), "application/json"),
        (
            Some(h.apex("").as_str()),
            "application/x-www-form-urlencoded",
        ),
        (Some(h.apex("").as_str()), "text/plain"),
    ] {
        let response = post(origin, content_type).await.unwrap();
        assert_eq!(response.status(), 403, "{origin:?} {content_type}");
        assert_eq!(error_code(response).await, "account::cross_site_request");
    }
    let logout = h
        .client
        .post(h.apex("/auth/logout"))
        .header("Cookie", &session)
        .send()
        .await
        .unwrap();
    assert_eq!(logout.status(), 403);
    // From the website, the request goes through (and fails only because billing is off in the preview).
    let response = post(Some(&h.apex("")), "application/json; charset=utf-8")
        .await
        .unwrap();
    assert_eq!(error_code(response).await, "billing::preview");
}

#[tokio::test]
async fn onboarding_checklist() {
    let h = Harness::start().await;
    let globex = h.fake.add_org_without_apps("globex");
    let admin_token = h.fake.add_user("alice", "ghu_", &[]);
    h.fake.add_member(&admin_token, &globex, "admin");
    let member_token = h.fake.add_user("bob", "ghu_", &[]);
    h.fake.add_member(&member_token, &globex, "member");
    let admin = h.sign_in(&admin_token).await;
    let member = h.sign_in(&member_token).await;
    let onboarding = || async {
        let response = h.api_get("/api/orgs/globex/onboarding", &admin).await;
        assert_eq!(response.status(), 200);
        response.json::<Value>().await.unwrap()
    };

    let doc = onboarding().await;
    assert_eq!(doc["org"], json!({ "id": globex.id, "login": "globex" }));
    assert_eq!(doc["suggested_slug"], "globex");
    assert_eq!(
        steps(&doc),
        [
            ("reader_app".to_owned(), "todo".to_owned()),
            ("storage_repo".into(), "todo".into()),
            ("storage_app".into(), "todo".into()),
            ("storage_access".into(), "unchecked".into()),
            ("settings".into(), "blocked".into()),
            ("plan".into(), "done".into()),
            ("immutable_releases".into(), "unchecked".into()),
        ]
    );
    assert_eq!(doc["steps"][5]["detail"], "Free during the preview.");
    assert_eq!(doc["storage_readers"], Value::Null);
    assert_eq!(
        doc["terms"],
        json!({ "version": TERMS_VERSION, "url": h.apex("/legal/terms"), "accepted": false })
    );
    assert_eq!(
        doc["steps"][0]["action_url"],
        format!(
            "{}/apps/privatecrates-reader/installations/new?state=globex",
            h.fake.url
        )
    );
    // Our Apps cannot create repositories, so the step links to GitHub's create page, filled in.
    assert_eq!(
        doc["steps"][1]["action_url"],
        format!(
            "{}/new?owner=globex&name=crates-store&visibility=private&description=PrivateCrates+registry+storage%3A+the+index+and+crate+releases",
            h.fake.url
        )
    );
    assert!(
        doc["steps"][1]["detail"]
            .as_str()
            .unwrap()
            .contains("globex/crates-store")
    );
    // Neither App can read the setting, and no repository is known yet: no link.
    assert_eq!(doc["steps"][6].get("action_url"), None);
    assert!(
        doc["steps"][6]["detail"]
            .as_str()
            .unwrap()
            .contains("the storage repository's Settings")
    );
    assert_eq!(
        doc["steps"][2]["action_url"],
        format!(
            "{}/apps/privatecrates-storage/installations/new?state=globex",
            h.fake.url
        )
    );

    // Once the reader App is installed it can see the new repository: the step is done, the immutable releases step
    // links to its settings, and the storage App's install link pre-selects it.
    h.fake.install_app(&globex, READER_APP_ID);
    h.account_webhook(&globex, "installation", "d-1").await;
    let doc = onboarding().await;
    assert_eq!(
        statuses(&doc),
        [
            "done",
            "done",
            "todo",
            "unchecked",
            "blocked",
            "done",
            "unchecked"
        ]
    );
    assert_eq!(
        doc["steps"][6]["action_url"],
        format!("{}/globex/crates-store/settings", h.fake.url)
    );
    assert_eq!(
        doc["steps"][2]["action_url"],
        format!(
            "{}/apps/privatecrates-storage/installations/new/permissions?suggested_target_id={}&repository_ids[]={}&state=globex",
            h.fake.url, globex.id, globex.storage_repo
        )
    );
    h.fake.install_app(&globex, STORAGE_APP_ID);
    h.account_webhook(&globex, "installation", "d-2").await;
    let doc = onboarding().await;
    assert_eq!(
        statuses(&doc),
        ["done", "done", "done", "done", "todo", "done", "unchecked"]
    );
    assert_eq!(
        doc["steps"][3]["action_url"],
        format!("{}/globex/crates-store/settings/access", h.fake.url)
    );

    // Someone who is not an admin can read the storage repository: the admin is warned, and nothing is held back.
    h.fake
        .add_user("carol", "ghu_", &[(globex.storage_repo, false)]);
    h.account_webhook(&globex, "member", "d-3").await;
    let doc = onboarding().await;
    assert_eq!(
        statuses(&doc),
        [
            "done",
            "done",
            "done",
            "unchecked",
            "todo",
            "done",
            "unchecked"
        ]
    );
    assert_eq!(
        doc["steps"][3]["warning"],
        "1 account that is not an admin can read globex/crates-store, which holds every crate's files."
    );
    assert_eq!(
        doc["storage_readers"],
        json!({ "non_admins": 1, "truncated": false })
    );

    // A member sees the same checklist, with what is left blocked. A step PrivateCrates can't check asks nothing,
    // and only admins are told who can read the storage repository.
    let response = h.api_get("/api/orgs/globex/onboarding", &member).await;
    let doc: Value = response.json().await.unwrap();
    assert_eq!(
        statuses(&doc),
        [
            "done",
            "done",
            "done",
            "unchecked",
            "blocked",
            "done",
            "unchecked"
        ]
    );
    assert_eq!(doc["steps"][3].get("warning"), None);
    assert_eq!(doc["storage_readers"], Value::Null);
    assert!(doc["steps"][4]["detail"].as_str().unwrap().contains("ask"));
    assert!(!doc["steps"][6]["detail"].as_str().unwrap().contains("ask"));

    // Not a member.
    let response = h.api_get("/api/orgs/acme/onboarding", &admin).await;
    assert_eq!(response.status(), 404);
    assert_eq!(error_code(response).await, "account::org_not_found");
    let response = h.api_get("/api/orgs/..%2Fuser/onboarding", &admin).await;
    assert_eq!(response.status(), 404);
    let response = h.api_get("/api/orgs/globex/onboarding", "").await;
    assert_eq!(response.status(), 401);
}

#[tokio::test]
async fn onboarding_ticks_immutable_releases_after_the_first_publish() {
    let h = Harness::start().await;
    let (_, session) = admin(&h).await;
    let immutable = || async {
        let doc: Value = h
            .api_get("/api/orgs/acme/onboarding", &session)
            .await
            .json()
            .await
            .unwrap();
        assert_eq!(doc["steps"][6]["id"], "immutable_releases");
        doc["steps"][6].clone()
    };

    let step = immutable().await;
    assert_eq!(step["status"], "unchecked");
    assert_eq!(
        step["action_url"],
        format!("{}/acme/crates-store/settings", h.fake.url)
    );

    let repo = h.repo("story-engine");
    let krate = Crate::new("story_engine", "0.1.0", "acme/story-engine");
    h.publish_from_ci("acme/story-engine", repo, &krate).await;
    let step = immutable().await;
    assert_eq!(step["status"], "done");
    assert_eq!(step.get("detail"), None);
}

#[tokio::test]
async fn onboarding_offers_the_verifier_after_the_first_publish() {
    let h = Harness::start().await;
    let (_, session) = admin(&h).await;
    // Whether the registry holds a crate comes from the server's copy of the storage repository's tree: reading it
    // asks GitHub nothing about the storage repository's files or releases.
    let published = || async {
        h.fake.clear_calls();
        let doc: Value = h
            .api_get("/api/orgs/acme/onboarding", &session)
            .await
            .json()
            .await
            .unwrap();
        let calls = h.fake.calls();
        let storage = [
            "/repos/acme/crates-store/contents",
            "/repos/acme/crates-store/releases",
            "/repos/acme/crates-store/git/",
        ];
        assert!(
            !calls
                .iter()
                .any(|c| storage.iter().any(|path| c.contains(path))),
            "{calls:?}"
        );
        doc["verifier"]["published"].clone()
    };

    assert_eq!(published().await, false);

    let repo = h.repo("story-engine");
    let krate = Crate::new("story_engine", "0.1.0", "acme/story-engine");
    h.publish_from_ci("acme/story-engine", repo, &krate).await;
    assert_eq!(published().await, true);
}

#[tokio::test]
async fn onboarding_storage_app_sees_wrong_repositories() {
    let h = Harness::start().await;
    let globex = h.fake.add_org_without_apps("globex");
    h.fake.add_repo(&globex, "web");
    h.fake.add_repo(&globex, "api");
    h.fake.install_app(&globex, READER_APP_ID);
    h.fake.install_app(&globex, STORAGE_APP_ID);
    let admin_token = h.fake.add_user("alice", "ghu_", &[]);
    h.fake.add_member(&admin_token, &globex, "admin");
    let admin = h.sign_in(&admin_token).await;
    let storage_app = || async {
        let response = h.api_get("/api/orgs/globex/onboarding", &admin).await;
        assert_eq!(response.status(), 200);
        let doc = response.json::<Value>().await.unwrap();
        assert_eq!(doc["steps"][2]["id"], "storage_app");
        doc["steps"][2].clone()
    };
    let settings = format!(
        "{}/organizations/globex/settings/installations/{}",
        h.fake.url, globex.storage_installation
    );

    h.fake
        .set_storage_selection(&globex, StorageSelection::NoRepository);
    assert_eq!(
        storage_app().await,
        json!({
            "id": "storage_app",
            "status": "todo",
            "warning": "The storage App is installed but can see no repository. It needs the storage repository, and \
                        only that one.",
            "detail": "Open the installation's settings, choose Repository access → Only select repositories, and \
                       select the storage repository.",
            "action_url": settings,
        })
    );

    h.fake
        .set_storage_selection(&globex, StorageSelection::AllRepositories);
    h.account_webhook(&globex, "installation_repositories", "d-1")
        .await;
    assert_eq!(
        storage_app().await,
        json!({
            "id": "storage_app",
            "status": "todo",
            "warning": "The storage App is installed on all repositories. It has write access, so it must see the \
                        storage repository alone.",
            "detail": "Open the installation's settings, choose Repository access → Only select repositories, and \
                       select only globex/crates-store.",
            "action_url": settings,
        })
    );

    h.fake
        .set_storage_selection(&globex, StorageSelection::StorageRepo);
    h.account_webhook(&globex, "installation_repositories", "d-2")
        .await;
    let step = storage_app().await;
    assert_eq!(step["status"], "done");
    assert_eq!(step.get("warning"), None);
}

#[tokio::test]
async fn onboarding_shows_admins_each_apps_repositories() {
    let h = Harness::start().await;
    let (_, admin) = admin(&h).await;
    let member_token = h.fake.add_user("bob", "ghu_", &[]);
    h.fake.add_member(&member_token, &h.org, "member");
    let member = h.sign_in(&member_token).await;
    let installations = |session: String| {
        let h = &h;
        async move {
            let response = h.api_get("/api/orgs/acme/onboarding", &session).await;
            assert_eq!(response.status(), 200);
            let doc: Value = response.json().await.unwrap();
            doc["installations"].clone()
        }
    };
    let configure = |id: u64| {
        format!(
            "{}/organizations/acme/settings/installations/{id}",
            h.fake.url
        )
    };

    let seen = installations(admin.clone()).await;
    assert_eq!(seen["reader"]["selection"], "all");
    assert_eq!(seen["reader"]["repositories"], json!([]));
    assert_eq!(
        seen["reader"]["configure_url"],
        configure(h.org.reader_installation)
    );
    assert_eq!(seen["reader"]["flag"], Value::Null);
    assert_eq!(
        seen["storage"],
        json!({
            "selection": "selected",
            "repositories": ["acme/crates-store"],
            "total": 1,
            "configure_url": configure(h.org.storage_installation),
            "flag": null,
        })
    );
    assert_eq!(installations(member.clone()).await, Value::Null);

    h.fake
        .write_file(h.org.storage_repo, "Cargo.toml", "[package]\n");
    h.state.discover().await.unwrap();
    h.account_webhook(&h.org, "installation_repositories", "d-1")
        .await;
    let seen = installations(admin.clone()).await;
    assert_eq!(seen["storage"]["flag"], "code_repository");
    assert_eq!(installations(member.clone()).await, Value::Null);

    // A listing GitHub fails leaves the rest of the checklist to load; only an admin is told.
    h.fake
        .fail_every("/installation/repositories", 502, &[], "bad gateway");
    h.account_webhook(&h.org, "installation_repositories", "d-2")
        .await;
    assert_eq!(installations(member).await, Value::Null);
    let seen = installations(admin).await;
    for app in ["reader", "storage"] {
        assert!(seen[app]["error"].is_string(), "{app}: {seen}");
    }
    assert_eq!(
        seen["storage"]["configure_url"],
        configure(h.org.storage_installation)
    );
}

/// The calls that read an account's set-up from GitHub: its Apps' installations and its repositories.
fn setup_reads(h: &Harness) -> Vec<String> {
    h.fake
        .calls()
        .into_iter()
        .filter(|c| c.contains("/installation") || c.contains("/repos/"))
        .collect()
}

/// `globex`, with both Apps installed on all of its repositories and no settings, and a signed-in admin of it.
async fn globex_on_all_repositories(h: &Harness) -> (Org, String) {
    let globex = h.fake.add_org_without_apps("globex");
    h.fake.add_repo(&globex, "web");
    h.fake.add_repo(&globex, "api");
    h.fake.install_app(&globex, READER_APP_ID);
    h.fake.install_app(&globex, STORAGE_APP_ID);
    h.fake
        .set_storage_selection(&globex, StorageSelection::AllRepositories);
    let token = h.fake.add_user("alice", "ghu_", &[]);
    h.fake.add_member(&token, &globex, "admin");
    let session = h.sign_in(&token).await;
    (globex, session)
}

#[tokio::test]
async fn checklist_views_share_one_read_of_github() {
    let h = Harness::start().await;
    let (globex, admin) = globex_on_all_repositories(&h).await;
    let member_token = h.fake.add_user("bob", "ghu_", &[]);
    h.fake.add_member(&member_token, &globex, "member");
    let member = h.sign_in(&member_token).await;
    h.fake.clear_calls();

    let mut views = Vec::new();
    let mut reads = Vec::new();
    for session in [&admin, &admin, &member] {
        let response = h.api_get("/api/orgs/globex/onboarding", session).await;
        views.push(response.json::<Value>().await.unwrap());
        reads.push(setup_reads(&h));
    }
    // Every repository's root is read, looking for one that looks like the storage repository.
    assert!(
        reads[0].iter().any(|c| c.contains("/repos/globex/web/")),
        "{:?}",
        reads[0]
    );
    assert_eq!(reads[2], reads[0], "one read of GitHub for every view");
    assert_eq!(views[1], views[0]);
    assert_eq!(views[2]["storage_readers"], Value::Null);
    // A member is asked to fetch an admin for what is left to do.
    let for_member: Vec<_> = statuses(&views[0])
        .into_iter()
        .map(|status| {
            if status == "todo" {
                "blocked".into()
            } else {
                status
            }
        })
        .collect();
    assert_eq!(statuses(&views[2]), for_member);
}

#[tokio::test]
async fn a_webhook_about_the_account_reads_github_again() {
    let h = Harness::start().await;
    let (globex, session) = globex_on_all_repositories(&h).await;
    let storage_app = || async {
        let doc: Value = h
            .api_get("/api/orgs/globex/onboarding", &session)
            .await
            .json()
            .await
            .unwrap();
        assert_eq!(doc["steps"][2]["id"], "storage_app");
        doc["steps"][2]["status"].clone()
    };
    assert_eq!(storage_app().await, "todo");

    // Until GitHub says the selection changed, the checklist answers what it read.
    h.fake
        .set_storage_selection(&globex, StorageSelection::StorageRepo);
    assert_eq!(storage_app().await, "todo");
    h.account_webhook(&globex, "installation_repositories", "d-1")
        .await;
    assert_eq!(storage_app().await, "done");
}

#[tokio::test]
async fn a_webhook_during_a_read_of_github_reads_it_again() {
    let h = Harness::start().await;
    let (globex, session) = globex_on_all_repositories(&h).await;
    let storage_app = || async {
        let doc: Value = h
            .api_get("/api/orgs/globex/onboarding", &session)
            .await
            .json()
            .await
            .unwrap();
        doc["steps"][2]["status"].clone()
    };
    // The read that started before the change ends after its webhook.
    let hold = h.fake.hold("/repos/globex/web/");
    let change = async {
        hold.until_held(1).await;
        h.fake
            .set_storage_selection(&globex, StorageSelection::StorageRepo);
        h.account_webhook(&globex, "installation_repositories", "d-1")
            .await;
        hold.release();
    };
    let (before, ()) = tokio::join!(storage_app(), change);
    assert_eq!(before, "todo");
    assert_eq!(storage_app().await, "done");
}

#[tokio::test]
async fn an_organization_webhook_reads_github_again() {
    let h = Harness::start().await;
    let (globex, session) = globex_on_all_repositories(&h).await;
    let view = || h.api_get("/api/orgs/globex/onboarding", &session);
    assert_eq!(view().await.status(), 200);
    h.fake.clear_calls();
    assert_eq!(view().await.status(), 200);
    assert_eq!(setup_reads(&h), Vec::<String>::new());

    h.account_webhook(&globex, "organization", "d-1").await;
    assert_eq!(view().await.status(), 200);
    assert_ne!(setup_reads(&h), Vec::<String>::new());
}

#[tokio::test]
async fn all_repositories_is_not_a_storage_installation() {
    let h = Harness::start().await;
    // Its one repository is the storage repository, yet "All repositories" would cover every one created later.
    let globex = h.fake.add_org_without_apps("globex");
    h.fake.install_app(&globex, READER_APP_ID);
    h.fake.install_app(&globex, STORAGE_APP_ID);
    h.fake
        .set_storage_selection(&globex, StorageSelection::AllRepositories);
    let token = h.fake.add_user("alice", "ghu_", &[]);
    h.fake.add_member(&token, &globex, "admin");
    let session = h.sign_in(&token).await;
    let doc: Value = h
        .api_get("/api/orgs/globex/onboarding", &session)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(
        doc["steps"][2],
        json!({
            "id": "storage_app",
            "status": "todo",
            "warning": "The storage App is installed on all repositories. It has write access, so it must see the \
                        storage repository alone.",
            "detail": "Open the installation's settings, choose Repository access → Only select repositories, and \
                       select only globex/crates-store.",
            "action_url": format!(
                "{}/organizations/globex/settings/installations/{}",
                h.fake.url, globex.storage_installation
            ),
        })
    );
    let response = h
        .api_post("/api/orgs/globex/settings", &session)
        .body(json!({ "slug": "globex", "accept_terms": TERMS_VERSION }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 409);
    assert_eq!(error_code(response).await, "account::storage_not_ready");

    // A served organisation whose installation turns to all repositories is served again once it is narrowed.
    let initech = h.fake.add_org("initech", "initech");
    h.state.discover().await.unwrap();
    assert!(h.state.tenants.get("initech").unwrap().is_some());
    h.fake
        .set_storage_selection(&initech, StorageSelection::AllRepositories);
    h.state.discover().await.unwrap();
    assert!(h.state.tenants.get("initech").unwrap().is_none());
    // Its settings are there, but read from no repository while the installation covers all of them, so a view of
    // the checklist asks for no discovery.
    let token = h.fake.add_user("bob", "ghu_", &[]);
    h.fake.add_member(&token, &initech, "admin");
    let session = h.sign_in(&token).await;
    h.fake.clear_calls();
    let doc: Value = h
        .api_get("/api/orgs/initech/onboarding", &session)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(doc["steps"][2]["status"], "todo");
    assert_eq!(doc["steps"][4]["id"], "settings");
    assert_ne!(doc["steps"][4]["status"], "done");
    let calls = h.fake.calls();
    let listings = calls
        .iter()
        .filter(|c| c.contains("/installation/repositories"))
        .count();
    assert_eq!(
        listings, 2,
        "the checklist's own listings of its two Apps alone: {calls:?}"
    );
    h.fake
        .set_storage_selection(&initech, StorageSelection::StorageRepo);
    h.state.discover().await.unwrap();
    assert!(h.state.tenants.get("initech").unwrap().is_some());
}

/// The storage repository recorded as holding the organisation's crates.
async fn stored_repo(h: &Harness, org_id: u64) -> Option<StoredRepo> {
    h.state
        .terms
        .records()
        .storage_repository(org_id)
        .await
        .unwrap()
}

/// The organisation serving `slug`.
fn served_by(h: &Harness, slug: &str) -> Option<u64> {
    h.state.tenants.get(slug).unwrap().map(|t| t.org_id)
}

/// Publishes a crate to the harness's registry.
async fn publish_one(h: &Harness) {
    let repo = h.repo("story-engine");
    let krate = Crate::new("story_engine", "0.1.0", "acme/story-engine");
    h.publish_from_ci("acme/story-engine", repo, &krate).await;
}

#[tokio::test]
async fn a_registry_with_crates_stops_being_served_when_its_storage_app_moves() {
    let h = Harness::start().await;
    let (_, session) = admin(&h).await;
    let onboarding = || async {
        let response = h.api_get("/api/orgs/acme/onboarding", &session).await;
        assert_eq!(response.status(), 200);
        response.json::<Value>().await.unwrap()
    };
    let storage_repository = |holds_crates: bool| {
        json!({
            "full_name": "acme/crates-store",
            "holds_crates": holds_crates,
            "settings_url": format!("{}/acme/crates-store/settings", h.fake.url),
        })
    };
    // Until it holds crates, the storage repository can change.
    assert_eq!(stored_repo(&h, h.org.id).await, None);
    assert_eq!(
        onboarding().await["storage_repository"],
        storage_repository(false)
    );
    publish_one(&h).await;
    // Recorded by the publish itself, before any discovery.
    let recorded = StoredRepo {
        repo_id: h.org.storage_repo,
        full_name: "acme/crates-store".into(),
    };
    assert_eq!(stored_repo(&h, h.org.id).await, Some(recorded.clone()));
    h.account_webhook(&h.org, "installation_repositories", "d-1")
        .await;
    assert_eq!(
        onboarding().await["storage_repository"],
        storage_repository(true)
    );

    // The storage App moves to another repository whose settings ask for the same name, which another organisation
    // asks for too.
    let other = h.repo("new-store");
    h.fake
        .write_file(other, "privatecrates.toml", "slug = \"acme\"\n");
    let globex = h.fake.add_org("globex", "acme");
    h.fake
        .set_storage_selection(&h.org, StorageSelection::Repo(other));
    // GitHub tells the server the selection changed; the organisation is reloaded at once, not kept serving unloaded.
    h.account_webhook(&h.org, "installation_repositories", "d-2")
        .await;
    for _ in 0..2 {
        assert_eq!(served_by(&h, "acme"), None);
        assert!(h.state.tenants.taken_for("acme", globex.id).unwrap());
        assert!(h.state.tenants.by_org(globex.id).unwrap().is_none());
        assert_eq!(stored_repo(&h, h.org.id).await, Some(recorded.clone()));
        h.state.discover().await.unwrap();
    }
    // The checklist names the repository holding the crates, and the fix.
    h.account_webhook(&h.org, "installation_repositories", "d-3")
        .await;
    let doc = onboarding().await;
    assert_eq!(doc["storage_repository"], storage_repository(true));
    assert_eq!(doc["steps"][2]["id"], "storage_app");
    assert_eq!(
        doc["steps"][2]["warning"],
        "The storage App no longer sees the repository holding this registry's crates."
    );
    assert!(
        doc["steps"][2]["detail"]
            .as_str()
            .unwrap()
            .starts_with("Put the storage App back on acme/crates-store only")
    );
    // A member is told the App moved, and neither repository's name.
    let member_token = h.fake.add_user("bob", "ghu_", &[]);
    h.fake.add_member(&member_token, &h.org, "member");
    let member = h.sign_in(&member_token).await;
    let response = h.api_get("/api/orgs/acme/onboarding", &member).await;
    assert_eq!(response.status(), 200);
    let step = response.json::<Value>().await.unwrap()["steps"][2].to_string();
    assert!(
        !step.contains("new-store") && !step.contains("crates-store"),
        "{step}"
    );

    h.fake
        .set_storage_selection(&h.org, StorageSelection::StorageRepo);
    h.state.discover().await.unwrap();
    assert_eq!(served_by(&h, "acme"), Some(h.org.id));
}

#[tokio::test]
async fn renaming_the_storage_repository_keeps_serving() {
    let h = Harness::start().await;
    // Crates written before the repository was recorded: discovery records it.
    h.fake.write_file(
        h.org.storage_repo,
        &privatecrates_common::storage::index_path("story_engine"),
        "",
    );
    // (the repository's name, the one recorded)
    for (name, full_name) in [
        ("crates-store", "acme/crates-store"),
        ("crates-registry", "acme/crates-registry"),
    ] {
        h.fake.rename_repo(h.org.storage_repo, name);
        h.state.discover().await.unwrap();
        let tenant = h.state.tenants.get("acme").unwrap().unwrap();
        assert_eq!(tenant.storage_repo, full_name);
        assert_eq!(
            stored_repo(&h, h.org.id).await,
            Some(StoredRepo {
                repo_id: h.org.storage_repo,
                full_name: full_name.into(),
            })
        );
    }
}

#[tokio::test]
async fn the_settings_check_reads_the_root_of_a_tree_alone() {
    let h = Harness::start().await;
    h.fake.write_file(h.org.storage_repo, "src/deep/lib.rs", "");
    let token = h
        .state
        .gh
        .installation_token(AppKind::Storage, h.org.storage_installation)
        .await
        .unwrap();
    let root = h
        .state
        .gh
        .root_entries(&token, &format!("{}/crates-store", h.org.login), "main")
        .await
        .unwrap();
    let entries: Vec<(&str, &str)> = root
        .iter()
        .map(|e| (e.path.as_str(), e.kind.as_str()))
        .collect();
    assert!(
        entries.contains(&("privatecrates.toml", "blob")),
        "{entries:?}"
    );
    assert!(entries.contains(&("src", "tree")), "{entries:?}");
    assert!(
        !entries.iter().any(|(path, _)| path.contains('/')),
        "{entries:?}"
    );
}

#[tokio::test]
async fn settings_create_the_registry() {
    let h = Harness::start().await;
    let globex = h.fake.add_org_without_apps("globex");
    h.fake.install_app(&globex, READER_APP_ID);
    h.fake.install_app(&globex, STORAGE_APP_ID);
    let admin_token = h.fake.add_user("alice", "ghu_", &[]);
    h.fake.add_member(&admin_token, &globex, "admin");
    let member_token = h.fake.add_user("bob", "ghu_", &[]);
    h.fake.add_member(&member_token, &globex, "member");
    let admin = h.sign_in(&admin_token).await;
    let member = h.sign_in(&member_token).await;
    let settings = |session: &str, slug: &str| {
        h.api_post("/api/orgs/globex/settings", session)
            .body(json!({ "slug": slug, "accept_terms": TERMS_VERSION }).to_string())
            .send()
    };

    let response = settings(&member, "globex").await.unwrap();
    assert_eq!(response.status(), 403);
    assert_eq!(error_code(response).await, "account::admin_required");
    let doc: Value = h
        .api_get("/api/orgs/globex/onboarding", &admin)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(doc["new_registries_paused"], false);
    for (slug, status, code) in [
        ("Globex", 400, "account::slug_invalid"),
        ("-globex", 400, "account::slug_invalid"),
        ("glo.bex", 400, "account::slug_invalid"),
        ("", 400, "account::slug_invalid"),
        ("www", 400, "account::slug_reserved"),
        ("billing", 400, "account::slug_reserved"),
    ] {
        let response = settings(&admin, slug).await.unwrap();
        assert_eq!(response.status(), status, "{slug}");
        assert_eq!(error_code(response).await, code, "{slug}");
    }
    let response = h
        .api_post("/api/orgs/globex/settings", &admin)
        .body("not json")
        .send()
        .await
        .unwrap();
    assert_eq!(error_code(response).await, "account::slug_invalid");
    assert!(
        h.fake
            .file(globex.storage_repo, "privatecrates.toml")
            .is_none()
    );

    // The admin chooses to allow publishing from developers' machines.
    let response = h
        .api_post("/api/orgs/globex/settings", &admin)
        .body(
            json!({ "slug": "globex", "accept_terms": TERMS_VERSION, "allow_manual_publish": true })
                .to_string(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let doc: Value = response.json().await.unwrap();
    assert_eq!(
        statuses(&doc),
        ["done", "done", "done", "done", "done", "done", "unchecked"]
    );
    let file = h
        .fake
        .file(globex.storage_repo, "privatecrates.toml")
        .unwrap();
    assert!(file.contains("\nslug = \"globex\"\n"), "{file}");
    assert!(file.contains("\nallow_manual_publish = true\n"), "{file}");
    assert!(
        file.contains("\n# [repositories.my-repository]\n"),
        "{file}"
    );
    // The file parses, with the example left commented out.
    let parsed: toml::Table = toml::from_str(&file).unwrap();
    assert_eq!(parsed.len(), 2, "{file}");
    let commit = h.fake.commits(globex.storage_repo).pop().unwrap();
    assert_eq!(commit.path, "privatecrates.toml");
    assert_eq!(commit.by_installation, Some(globex.storage_installation));
    assert!(commit.message.contains("alice"), "{}", commit.message);

    // The registry is served at once.
    let registry = h
        .client
        .get(format!(
            "http://globex.localhost:{}/index/config.json",
            h.port
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(registry.status(), 401);
    let session: Value = h
        .api_get("/api/session", &admin)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(session["orgs"][0]["tenant"]["slug"], "globex");

    // The settings are created once; changes are the organisation's own pull requests.
    let response = settings(&admin, "globex2").await.unwrap();
    assert_eq!(response.status(), 409);
    assert_eq!(error_code(response).await, "account::settings_exist");
}

#[tokio::test]
async fn settings_are_never_overwritten() {
    let h = Harness::start().await;
    let initech = h.fake.add_org_without_apps("initech");
    h.fake.install_app(&initech, STORAGE_APP_ID);
    // Written by a person before the reader App was installed, so the organisation is not a tenant yet.
    h.fake.write_file(
        initech.storage_repo,
        "privatecrates.toml",
        "slug = \"initech\"\n",
    );
    let token = h.fake.add_user("alice", "ghu_", &[]);
    h.fake.add_member(&token, &initech, "admin");
    let session = h.sign_in(&token).await;
    let response = h
        .api_post("/api/orgs/initech/settings", &session)
        .body(json!({ "slug": "other", "accept_terms": TERMS_VERSION }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 409);
    assert_eq!(error_code(response).await, "account::settings_exist");
    assert_eq!(
        h.fake
            .file(initech.storage_repo, "privatecrates.toml")
            .unwrap(),
        "slug = \"initech\"\n"
    );

    // Once the reader App is installed, the checklist notices the existing settings.
    h.fake.install_app(&initech, READER_APP_ID);
    let doc: Value = h
        .api_get("/api/orgs/initech/onboarding", &session)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(statuses(&doc)[4], "done");
    assert_eq!(doc["suggested_slug"], "initech");
}

#[tokio::test]
async fn an_onboarding_read_loads_its_own_organisation_and_no_other() {
    let h = Harness::start().await;
    // Both Apps and its settings, but not served yet, as after a missed webhook: the read asks for a discovery.
    let initech = h.fake.add_org("initech", "initech");
    let token = h.fake.add_user("alice", "ghu_", &[]);
    h.fake.add_member(&token, &initech, "admin");
    let session = h.sign_in(&token).await;
    h.fake.clear_calls();

    let response = h.api_get("/api/orgs/initech/onboarding", &session).await;
    assert_eq!(response.status(), 200);
    assert!(h.state.tenants.by_org(initech.id).unwrap().is_some());
    let calls = h.fake.calls();
    let acme_repo = format!("/repos/{}/", h.org.login);
    let acme_mint = format!("/app/installations/{}/", h.org.storage_installation);
    assert!(
        !calls
            .iter()
            .any(|c| c.contains(&acme_repo) || c.contains(&acme_mint)),
        "acme, served and unchanged, costs no call: {calls:?}"
    );
}

/// The settings step's warning for settings in `repo` that parse but made no registry under `slug`, whatever the
/// reason; the unit test of `settings_problem` pins its words.
fn couldnt_be_set_up(slug: &str, repo: &str) -> String {
    format!(
        "The registry name {slug} in privatecrates.toml couldn't be set up for this organisation. Choose another \
         registry name with a pull request to {repo}, or write to contact@privatecrates.dev to keep this one."
    )
}

#[tokio::test]
async fn onboarding_says_why_existing_settings_make_no_registry() {
    for (content, warning) in [
        (
            "slug = \"globex\"\nunknown = 1\n",
            "privatecrates.toml is invalid at line 2. Fix it with a pull request to globex/crates-store.".to_owned(),
        ),
        (
            "slug = \"www\"\n",
            "privatecrates.toml is invalid: the slug is reserved. Fix it with a pull request to \
             globex/crates-store."
                .to_owned(),
        ),
        // The harness's own organisation serves `acme`.
        (
            "slug = \"acme\"\n",
            couldnt_be_set_up("acme", "globex/crates-store"),
        ),
    ] {
        let h = Harness::start().await;
        let globex = h.fake.add_org_without_apps("globex");
        h.fake
            .write_file(globex.storage_repo, "privatecrates.toml", content);
        h.fake.install_app(&globex, READER_APP_ID);
        h.fake.install_app(&globex, STORAGE_APP_ID);
        let token = h.fake.add_user("alice", "ghu_", &[]);
        h.fake.add_member(&token, &globex, "admin");
        let session = h.sign_in(&token).await;
        let response = h.api_get("/api/orgs/globex/onboarding", &session).await;
        assert_eq!(response.status(), 200, "{content}");
        let doc: Value = response.json().await.unwrap();
        let step = &doc["steps"][4];
        assert_eq!(step["id"], "settings", "{content}");
        assert_eq!(step["status"], "todo", "{content}");
        assert_eq!(step["warning"], warning.as_str(), "{content}");
        // It says so again on the next load, and the registry already serving the name keeps it.
        let doc: Value = h
            .api_get("/api/orgs/globex/onboarding", &session)
            .await
            .json()
            .await
            .unwrap();
        assert_eq!(doc["steps"][4]["warning"], warning.as_str(), "{content}");
        let acme = h.state.tenants.get("acme").unwrap().unwrap();
        assert_eq!(acme.org_id, h.org.id, "{content}");
    }
}

#[tokio::test]
async fn onboarding_names_settings_that_made_no_registry() {
    let h = Harness::start().await;
    // Two organisations claim one free name at once: the first installation, globex's, is served it.
    let globex = h.fake.add_org_without_apps("globex");
    let initech = h.fake.add_org_without_apps("initech");
    for org in [&globex, &initech] {
        h.fake.write_file(
            org.storage_repo,
            "privatecrates.toml",
            "slug = \"shared\"\n",
        );
        h.fake.install_app(org, READER_APP_ID);
        h.fake.install_app(org, STORAGE_APP_ID);
    }
    let token = h.fake.add_user("alice", "ghu_", &[]);
    h.fake.add_member(&token, &initech, "admin");
    let session = h.sign_in(&token).await;
    let taken = couldnt_be_set_up("shared", "initech/crates-store");
    // Once globex is gone the name stays recorded as its: served to nobody, and still taken.
    for served in [Some(globex.id), None] {
        if served.is_none() {
            h.fake.uninstall_app(&globex, STORAGE_APP_ID);
            h.account_webhook(&globex, "installation", "d-1").await;
        }
        // Reloading changes nothing: each load says what to do.
        for _ in 0..2 {
            let doc: Value = h
                .api_get("/api/orgs/initech/onboarding", &session)
                .await
                .json()
                .await
                .unwrap();
            let step = &doc["steps"][4];
            assert_eq!(step["id"], "settings");
            assert_eq!(step["status"], "todo");
            assert_eq!(step["warning"], taken.as_str());
        }
        let tenant = h.state.tenants.get("shared").unwrap();
        assert_eq!(tenant.map(|t| t.org_id), served);
    }
}

/// globex holds the name `initech`, then its settings turn invalid: the name is served to nobody and stays globex's.
/// Answers a new organisation `initech`, with no App installed, and a signed-in admin of it.
async fn initech_admin_while_globex_holds_its_login(h: &Harness) -> (Org, String) {
    let globex = h.fake.add_org("globex", "initech");
    h.state.discover().await.unwrap();
    h.fake
        .write_file(globex.storage_repo, "privatecrates.toml", "slug = \n");
    h.state.discover().await.unwrap();
    assert!(h.state.tenants.get("initech").unwrap().is_none());
    let initech = h.fake.add_org_without_apps("initech");
    let token = h.fake.add_user("alice", "ghu_", &[]);
    h.fake.add_member(&token, &initech, "admin");
    let session = h.sign_in(&token).await;
    (initech, session)
}

#[tokio::test]
async fn before_the_settings_are_written_a_held_name_and_a_free_one_are_answered_alike() {
    // The harness's acme serves `acme`; nobody holds `unheld`.
    for (case, storage_app, request) in [
        (
            "storage App not installed",
            false,
            json!({ "accept_terms": TERMS_VERSION }),
        ),
        (
            "terms not accepted",
            true,
            json!({ "accept_terms": "an older version" }),
        ),
        (
            "billing email invalid",
            true,
            json!({ "accept_terms": TERMS_VERSION, "billing_email": "not an email" }),
        ),
    ] {
        let h = Harness::start().await;
        let globex = h.fake.add_org_without_apps("globex");
        h.fake.install_app(&globex, READER_APP_ID);
        if storage_app {
            h.fake.install_app(&globex, STORAGE_APP_ID);
        }
        let token = h.fake.add_user("alice", "ghu_", &[]);
        h.fake.add_member(&token, &globex, "admin");
        let session = h.sign_in(&token).await;
        let mut answers = Vec::new();
        for slug in ["acme", "unheld"] {
            let mut body = request.clone();
            body["slug"] = slug.into();
            let response = h
                .api_post("/api/orgs/globex/settings", &session)
                .body(body.to_string())
                .send()
                .await
                .unwrap();
            assert!(response.status().is_client_error(), "{case}: {slug}");
            answers.push((response.status(), response.bytes().await.unwrap()));
        }
        assert_eq!(answers[0], answers[1], "{case}");
        assert!(
            h.fake
                .file(globex.storage_repo, "privatecrates.toml")
                .is_none(),
            "{case}"
        );
    }
}

#[tokio::test]
async fn settings_naming_a_held_name_are_written_and_serve_nothing() {
    // A name served to another organisation, then one held by another while nobody serves it.
    for served in [true, false] {
        let h = Harness::start().await;
        let (org, slug, session) = if served {
            let globex = h.fake.add_org_without_apps("globex");
            let token = h.fake.add_user("alice", "ghu_", &[]);
            h.fake.add_member(&token, &globex, "admin");
            let session = h.sign_in(&token).await;
            (globex, "acme", session)
        } else {
            let (initech, session) = initech_admin_while_globex_holds_its_login(&h).await;
            (initech, "initech", session)
        };
        h.fake.install_app(&org, READER_APP_ID);
        h.fake.install_app(&org, STORAGE_APP_ID);
        // A view before the write, without the settings: the write's answer is read from GitHub again.
        let before: Value = h
            .api_get(&format!("/api/orgs/{}/onboarding", org.login), &session)
            .await
            .json()
            .await
            .unwrap();
        assert_eq!(before["steps"][4].get("warning"), None, "{slug}");
        let response = h
            .api_post(&format!("/api/orgs/{}/settings", org.login), &session)
            .body(json!({ "slug": slug, "accept_terms": TERMS_VERSION }).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{slug}");
        let doc: Value = response.json().await.unwrap();
        let file = h.fake.file(org.storage_repo, "privatecrates.toml").unwrap();
        assert!(file.contains(&format!("\nslug = \"{slug}\"\n")), "{file}");
        assert_eq!(
            h.state.tenants.get(slug).unwrap().map(|t| t.org_id),
            served.then_some(h.org.id),
            "{slug}"
        );
        assert!(h.state.tenants.by_org(org.id).unwrap().is_none(), "{slug}");
        assert_eq!(
            doc["steps"][4]["warning"],
            couldnt_be_set_up(slug, &format!("{}/crates-store", org.login)).as_str()
        );
    }
}

#[tokio::test]
async fn onboarding_suggests_another_name_when_the_login_is_held_while_nobody_serves_it() {
    let h = Harness::start().await;
    let (_, session) = initech_admin_while_globex_holds_its_login(&h).await;
    let doc: Value = h
        .api_get("/api/orgs/initech/onboarding", &session)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(doc["suggested_slug"], "initech-crates");
}

#[tokio::test]
async fn an_organisation_is_not_told_its_own_unserved_name_is_taken() {
    let h = Harness::start().await;
    h.fake
        .write_file(h.org.storage_repo, "privatecrates.toml", "slug = \n");
    h.state.discover().await.unwrap();
    assert!(h.state.tenants.get("acme").unwrap().is_none());
    let (_, session) = admin(&h).await;
    let doc: Value = h
        .api_get("/api/orgs/acme/onboarding", &session)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(doc["suggested_slug"], "acme");
    // The name passes; the request stops only at the settings file that already exists.
    let response = h
        .api_post("/api/orgs/acme/settings", &session)
        .body(json!({ "slug": "acme", "accept_terms": TERMS_VERSION }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 409);
    assert_eq!(error_code(response).await, "account::settings_exist");
}

#[tokio::test]
async fn onboarding_serves_existing_settings_with_a_free_name() {
    let h = Harness::start().await;
    let globex = h.fake.add_org_without_apps("globex");
    h.fake.write_file(
        globex.storage_repo,
        "privatecrates.toml",
        "slug = \"globex\"\n",
    );
    h.fake.install_app(&globex, READER_APP_ID);
    h.fake.install_app(&globex, STORAGE_APP_ID);
    let token = h.fake.add_user("alice", "ghu_", &[]);
    h.fake.add_member(&token, &globex, "admin");
    let session = h.sign_in(&token).await;
    let doc: Value = h
        .api_get("/api/orgs/globex/onboarding", &session)
        .await
        .json()
        .await
        .unwrap();
    let step = &doc["steps"][4];
    assert_eq!(step["id"], "settings");
    assert_eq!(step["status"], "done");
    assert_eq!(step.get("warning"), None);
    let globex_tenant = h.state.tenants.get("globex").unwrap().unwrap();
    assert_eq!(globex_tenant.org_id, globex.id);
}

#[tokio::test]
async fn storage_must_be_ready_before_settings() {
    let h = Harness::start().await;
    let globex = h.fake.add_org_without_apps("globex");
    h.fake.install_app(&globex, READER_APP_ID);
    let token = h.fake.add_user("alice", "ghu_", &[]);
    h.fake.add_member(&token, &globex, "admin");
    let session = h.sign_in(&token).await;
    let response = h
        .api_post("/api/orgs/globex/settings", &session)
        .body(json!({ "slug": "globex", "accept_terms": TERMS_VERSION }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 409);
    assert_eq!(error_code(response).await, "account::storage_not_ready");
}

#[tokio::test]
async fn paused_registries_refuse_new_ones_and_keep_existing_ones() {
    let h = Harness::start_with(Options {
        new_registries_paused: true,
        ..Options::default()
    })
    .await;
    let globex = h.fake.add_org_without_apps("globex");
    h.fake.install_app(&globex, READER_APP_ID);
    h.fake.install_app(&globex, STORAGE_APP_ID);
    let globex_admin = h.fake.add_user("carol", "ghu_", &[]);
    h.fake.add_member(&globex_admin, &globex, "admin");
    let globex_member = h.fake.add_user("dave", "ghu_", &[]);
    h.fake.add_member(&globex_member, &globex, "member");
    let globex_admin = h.sign_in(&globex_admin).await;
    let globex_member = h.sign_in(&globex_member).await;
    let (_, acme_admin) = admin(&h).await;
    let settings = |org: &str, session: &str| {
        h.api_post(&format!("/api/orgs/{org}/settings"), session)
            .body(json!({ "slug": "globex", "accept_terms": TERMS_VERSION }).to_string())
            .send()
    };
    let onboarding = |org: &'static str, session: String| {
        let h = &h;
        async move {
            let response = h
                .api_get(&format!("/api/orgs/{org}/onboarding"), &session)
                .await;
            response.json::<Value>().await.unwrap()
        }
    };

    // A member is told only that an admin is needed.
    let response = settings("globex", &globex_member).await.unwrap();
    assert_eq!(response.status(), 403);
    assert_eq!(error_code(response).await, "account::admin_required");

    // An organisation without a registry is refused before anything is written, and told so on the setup page.
    let response = settings("globex", &globex_admin).await.unwrap();
    assert_eq!(response.status(), 403);
    assert_eq!(error_code(response).await, "account::new_registries_paused");
    assert!(
        h.fake
            .file(globex.storage_repo, "privatecrates.toml")
            .is_none()
    );
    assert!(!h.state.terms.accepted(globex.id).await);
    assert_eq!(
        onboarding("globex", globex_admin).await["new_registries_paused"],
        true
    );

    // An organisation with a registry sees no change: it reads and publishes, and its settings still exist.
    assert_eq!(
        onboarding("acme", acme_admin.clone()).await["new_registries_paused"],
        false
    );
    let response = settings("acme", &acme_admin).await.unwrap();
    assert_eq!(response.status(), 409);
    assert_eq!(error_code(response).await, "account::settings_exist");
    let repo = h.repo("story-engine");
    let krate = Crate::new("story_engine", "0.1.0", "acme/story-engine");
    h.publish_from_ci("acme/story-engine", repo, &krate).await;
    let reader = h.fake.add_user("erin", "ghu_", &[(repo, false)]);
    let response = h.get("/index/st/or/story_engine", Some(&reader)).await;
    assert_eq!(response.status(), 200);
    let line: Value = serde_json::from_str(response.text().await.unwrap().trim()).unwrap();
    assert_eq!(line["vers"], "0.1.0");
}

#[tokio::test]
async fn the_error_catalog_is_published() {
    let h = Harness::start().await;
    let catalog: Vec<Value> = h
        .client
        .get(h.apex("/api/errors"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let find = |code: &str| {
        catalog
            .iter()
            .find(|e| e["code"] == code)
            .unwrap_or_else(|| panic!("{code} missing"))
            .clone()
    };
    assert_eq!(find("billing::subscription_inactive")["http_status"], 402);
    assert_eq!(find("publish::ci_only")["http_status"], 403);
    assert!(
        find("publish::ci_only")["message"]
            .as_str()
            .unwrap()
            .contains("{name}")
    );
    // Internal error types are not part of the public catalog.
    assert!(!catalog.iter().any(|e| e["code"] == "github::unauthorized"));
}

#[tokio::test]
async fn tools_use_a_bearer_token_without_the_csrf_check() {
    let h = Harness::start().await;
    let globex = h.fake.add_org_without_apps("globex");
    h.fake.install_app(&globex, READER_APP_ID);
    h.fake.install_app(&globex, STORAGE_APP_ID);
    let token = h.fake.add_user("alice", "ghu_", &[]);
    h.fake.add_member(&token, &globex, "admin");
    let bearer = format!("Bearer {token}");

    let session: Value = h
        .client
        .get(h.apex("/api/session"))
        .header("Authorization", &bearer)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(session["user"]["login"], "alice");
    assert_eq!(session["orgs"][0]["login"], "globex");

    // No cookie, no Origin, no JSON content type: a bearer token is not an ambient credential.
    let response = h
        .client
        .post(h.apex("/api/orgs/globex/settings"))
        .header("Authorization", &bearer)
        .body(json!({ "slug": "globex", "accept_terms": TERMS_VERSION }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert!(response.headers().get("set-cookie").is_none());
    let doc: Value = response.json().await.unwrap();
    assert_eq!(
        statuses(&doc),
        ["done", "done", "done", "done", "done", "done", "unchecked"]
    );
    // Accepted through a tool.
    assert_eq!(acceptance(&h, globex.id).await.unwrap().via, "cli");

    // A cookie session is still checked.
    let (_, session) = admin(&h).await;
    let response = h
        .client
        .post(h.apex("/api/orgs/acme/trial"))
        .header("Cookie", &session)
        .header("Origin", "http://evil.example")
        .header("Content-Type", "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(error_code(response).await, "account::cross_site_request");
}

#[tokio::test]
async fn the_account_api_refuses_other_tokens() {
    let h = Harness::start().await;
    let (_, session) = admin(&h).await;
    let oauth = h.fake.add_user("bob", "gho_", &[]);
    h.fake.add_member(&oauth, &h.org, "admin");
    for authorization in [
        format!("Bearer {oauth}"),
        "Bearer ghp_classic".into(),
        "token github_pat_fine_grained".into(),
        "Bearer ghs_installation".into(),
        "Bearer pcr_eyJ.a.b".into(),
        "Bearer eyJhbGc.eyJzdWI.sig".into(),
        "Bearer ".into(),
    ] {
        for request in [
            h.client.get(h.apex("/api/session")),
            h.client.get(h.apex("/api/orgs/acme/onboarding")),
            h.client.post(h.apex("/api/orgs/acme/trial")).body("{}"),
        ] {
            // A valid session cookie alongside does not help: the header alone authenticates.
            let response = request
                .header("Authorization", &authorization)
                .header("Cookie", &session)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 401, "{authorization}");
            assert_eq!(
                error_code(response).await,
                "account::token_not_accepted",
                "{authorization}"
            );
        }
    }
}

#[tokio::test]
async fn the_account_api_refuses_a_user_token_of_another_app() {
    let h = Harness::start().await;
    let token = h.fake.add_user_for_client("dana", "Iv1.other", &[]);
    h.fake.add_member(&token, &h.org, "admin");
    let bearer = format!("Bearer {token}");
    let accept = json!({ "accept_terms": TERMS_VERSION }).to_string();
    for request in [
        h.client.get(h.apex("/api/session")),
        h.client.get(h.apex("/api/orgs/acme/onboarding")),
        h.client.post(h.apex("/api/orgs/acme/terms")).body(accept),
    ] {
        let response = request
            .header("Authorization", &bearer)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 401);
        assert_eq!(error_code(response).await, "account::token_not_accepted");
    }
    assert!(acceptance(&h, h.org.id).await.is_none());
}

#[tokio::test]
async fn a_reader_app_bearer_token_is_checked_once() {
    let h = Harness::start().await;
    let token = h.fake.add_user("dana", "ghu_", &[]);
    h.fake.add_member(&token, &h.org, "admin");
    for path in ["/api/session", "/api/orgs/acme/onboarding", "/api/session"] {
        let response = h
            .client
            .get(h.apex(path))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{path}");
    }
    assert_eq!(h.fake.check_token_calls(), 1);

    // A cookie session's token came from the server's own sign-in, and is not checked.
    let (_, session) = admin(&h).await;
    let response = h
        .client
        .get(h.apex("/api/session"))
        .header("Cookie", &session)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(h.fake.check_token_calls(), 1);
}

#[tokio::test]
async fn an_expired_bearer_token_is_not_accepted() {
    let h = Harness::start().await;
    for path in ["/api/session", "/api/orgs/acme/onboarding"] {
        let response = h
            .client
            .get(h.apex(path))
            .header("Authorization", "Bearer ghu_revoked")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 401, "{path}");
        assert_eq!(error_code(response).await, "account::token_not_accepted");
    }
    // GitHub refused the token on its own credentials, so the reader App's were never spent on it.
    assert_eq!(h.fake.check_token_calls(), 0);

    // A token that ends after it was checked: the tool is told to sign in again.
    let laptop = h.fake.add_user("erin", "ghu_", &[]);
    let browser = h.fake.another_token(&laptop);
    let session = h.sign_in(&browser).await;
    let get_session = || {
        h.client
            .get(h.apex("/api/session"))
            .header("Authorization", format!("Bearer {laptop}"))
            .send()
    };
    assert_eq!(get_session().await.unwrap().status(), 200);
    let response = h
        .api_post("/auth/logout-everywhere", &session)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 204);
    let response = get_session().await.unwrap();
    assert_eq!(response.status(), 401);
    assert_eq!(error_code(response).await, "account::sign_in_required");
}

#[tokio::test]
async fn the_apex_serves_the_device_flow_client() {
    let h = Harness::start().await;
    let body: Value = h
        .client
        .get(h.apex("/api/v1/auth"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        body,
        json!({ "github_client_id": privatecrates_testkit::READER_CLIENT_ID, "github_url": h.fake.url })
    );
}

#[tokio::test]
async fn settings_need_the_terms_accepted() {
    let h = Harness::start().await;
    let globex = h.fake.add_org_without_apps("globex");
    h.fake.install_app(&globex, READER_APP_ID);
    h.fake.install_app(&globex, STORAGE_APP_ID);
    let token = h.fake.add_user("alice", "ghu_", &[]);
    h.fake.add_member(&token, &globex, "admin");
    let admin = h.sign_in(&token).await;
    let settings = |body: Value| {
        h.api_post("/api/orgs/globex/settings", &admin)
            .body(body.to_string())
            .send()
    };

    // Not accepted, or not the current version: refused, with where to read them.
    for body in [
        json!({ "slug": "globex" }),
        json!({ "slug": "globex", "accept_terms": null }),
        json!({ "slug": "globex", "accept_terms": true }),
        json!({ "slug": "globex", "accept_terms": "2026-01-01" }),
        json!({ "slug": "globex", "accept_terms": "" }),
    ] {
        let response = settings(body.clone()).await.unwrap();
        assert_eq!(response.status(), 400, "{body}");
        let error: Value = response.json().await.unwrap();
        assert_eq!(
            error["errors"][0]["code"], "account::terms_not_accepted",
            "{body}"
        );
        let detail = error["errors"][0]["detail"].as_str().unwrap();
        assert!(detail.contains(&h.apex("/legal/terms")), "{detail}");
        assert!(detail.contains(TERMS_VERSION), "{detail}");
    }
    assert!(acceptance(&h, globex.id).await.is_none());
    assert!(
        h.fake
            .file(globex.storage_repo, "privatecrates.toml")
            .is_none()
    );

    let before = time::OffsetDateTime::now_utc();
    let response = settings(json!({ "slug": "globex", "accept_terms": TERMS_VERSION }))
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let doc: Value = response.json().await.unwrap();
    assert_eq!(doc["terms"]["accepted"], true);
    let accepted = acceptance(&h, globex.id).await.unwrap();
    assert_eq!(accepted.org_id, globex.id);
    assert_eq!(accepted.org_login, "globex");
    assert_eq!(accepted.user_id, h.fake.user_id(&token));
    assert_eq!(accepted.user_login, "alice");
    assert_eq!(accepted.version, TERMS_VERSION);
    assert_eq!(accepted.via, "website");
    assert_eq!(
        accepted.statement,
        format!(
            "I have read and accept the PrivateCrates terms ({TERMS_VERSION}) on behalf of globex"
        )
    );
    assert!(accepted.accepted_at >= before);
    // Nothing about the terms is written to the organisation's repository: only the settings.
    let commits = h.fake.commits(globex.storage_repo);
    assert_eq!(
        commits.iter().map(|c| c.path.as_str()).collect::<Vec<_>>(),
        ["privatecrates.toml"]
    );

    let session: Value = h
        .api_get("/api/session", &admin)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(session["orgs"][0]["login"], "globex");
    assert_eq!(session["orgs"][0]["terms_accepted"], true);
}

#[tokio::test]
async fn an_existing_registry_accepts_the_terms() {
    let h = Harness::start().await;
    let (alice, admin) = admin(&h).await;
    let member_token = h.fake.add_user("bob", "ghu_", &[]);
    h.fake.add_member(&member_token, &h.org, "member");
    let member = h.sign_in(&member_token).await;
    let accept = |session: &str, body: Value| {
        h.api_post("/api/orgs/acme/terms", session)
            .body(body.to_string())
            .send()
    };
    let current = json!({ "accept_terms": TERMS_VERSION });

    // The registry works meanwhile; the session asks an admin to accept.
    assert_eq!(terms_accepted(&h, &admin).await, false);

    let response = accept(&member, current.clone()).await.unwrap();
    assert_eq!(response.status(), 403);
    assert_eq!(error_code(response).await, "account::admin_required");
    for body in [json!({}), json!({ "accept_terms": "2026-01-01" })] {
        let response = accept(&admin, body).await.unwrap();
        assert_eq!(response.status(), 400);
        assert_eq!(error_code(response).await, "account::terms_not_accepted");
    }
    let response = h
        .api_post("/api/orgs/acme/terms", &admin)
        .body("not json")
        .send()
        .await
        .unwrap();
    assert_eq!(error_code(response).await, "account::terms_not_accepted");
    assert!(acceptance(&h, h.org.id).await.is_none());

    let response = accept(&admin, current.clone()).await.unwrap();
    assert_eq!(response.status(), 200);
    let doc: Value = response.json().await.unwrap();
    assert_eq!(doc["org"]["login"], "acme");
    assert_eq!(doc["terms"]["accepted"], true);
    assert_eq!(terms_accepted(&h, &admin).await, true);
    assert_eq!(terms_accepted(&h, &member).await, true);
    let first = acceptance(&h, h.org.id).await.unwrap();
    assert_eq!(first.user_id, h.fake.user_id(&alice));
    assert_eq!(first.via, "website");

    // Again, by another admin: the first acceptance is kept.
    let carol = h.fake.add_user("carol", "ghu_", &[]);
    h.fake.add_member(&carol, &h.org, "admin");
    let response = h
        .client
        .post(h.apex("/api/orgs/acme/terms"))
        .header("Authorization", format!("Bearer {carol}"))
        .body(current.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(acceptance(&h, h.org.id).await.unwrap(), first);

    // No registry yet: the terms are accepted when it is set up.
    let globex = h.fake.add_org_without_apps("globex");
    h.fake.add_member(&alice, &globex, "admin");
    let response = h
        .api_post("/api/orgs/globex/terms", &admin)
        .body(current.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 409);
    assert_eq!(error_code(response).await, "account::not_set_up");
    assert!(acceptance(&h, globex.id).await.is_none());
}

#[tokio::test]
async fn the_verifier_is_recommended_until_it_is_added() {
    let h = Harness::start().await;
    let token = h.fake.add_user("alice", "ghu_", &[]);
    h.fake.add_member(&token, &h.org, "admin");
    let admin = h.sign_in(&token).await;
    let verifier = || async {
        let response = h.api_get("/api/orgs/acme/onboarding", &admin).await;
        assert_eq!(response.status(), 200);
        response.json::<Value>().await.unwrap()["verifier"].clone()
    };

    let v = verifier().await;
    assert_eq!(v["installed"], false);
    assert_eq!(v["path"], ".github/workflows/privatecrates-verify.yml");
    // GitHub's new-file page in the storage repository, filled in for the admin to commit.
    let add = reqwest::Url::parse(v["add_url"].as_str().unwrap()).unwrap();
    assert!(add.path().ends_with("/new/main"), "{add}");
    let query: std::collections::HashMap<_, _> = add.query_pairs().into_owned().collect();
    assert_eq!(
        query["filename"],
        ".github/workflows/privatecrates-verify.yml"
    );
    assert_eq!(query["value"], v["workflow"].as_str().unwrap());
    assert!(query["value"].contains(&format!("--registry {}", h.base())));

    // Once it is committed, it is no longer recommended.
    h.fake.write_file(
        h.org.storage_repo,
        ".github/workflows/privatecrates-verify.yml",
        v["workflow"].as_str().unwrap(),
    );
    h.refresh().await;
    let v = verifier().await;
    assert_eq!(v["installed"], true);
    assert_eq!(v["outdated"], Value::Null);
}

#[tokio::test]
async fn an_older_verifier_workflow_is_offered_the_current_one() {
    let h = Harness::start().await;
    let token = h.fake.add_user("alice", "ghu_", &[]);
    h.fake.add_member(&token, &h.org, "admin");
    let admin = h.sign_in(&token).await;
    let verifier = || async {
        let response = h.api_get("/api/orgs/acme/onboarding", &admin).await;
        assert_eq!(response.status(), 200);
        response.json::<Value>().await.unwrap()["verifier"].clone()
    };
    let current = verifier().await["workflow"].as_str().unwrap().to_owned();

    // Not at the usual path, and with a character a URL would read as the start of a fragment.
    let older = current.replace(privatecrates_common::install::RELEASE_VERSION, "0.3.0");
    h.fake.write_file(
        h.org.storage_repo,
        ".github/workflows/verify#old.yml",
        &older,
    );
    h.refresh().await;
    let v = verifier().await;
    assert_eq!(v["installed"], true);
    assert_eq!(v["outdated"]["path"], ".github/workflows/verify#old.yml");
    let edit = reqwest::Url::parse(v["outdated"]["edit_url"].as_str().unwrap()).unwrap();
    assert_eq!(edit.fragment(), None, "{edit}");
    assert!(
        edit.path()
            .ends_with("/edit/main/.github/workflows/verify%23old.yml"),
        "{edit}"
    );

    h.fake.write_file(
        h.org.storage_repo,
        ".github/workflows/privatecrates-verify.yml",
        &current,
    );
    h.refresh().await;
    assert_eq!(verifier().await["outdated"], Value::Null);
}
