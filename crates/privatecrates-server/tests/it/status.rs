//! `GET /api/status` (docs/trust-and-status.md §2): the server's own view, with nothing about any customer.

use crate::common::{Crate, Harness, Options};
use privatecrates_server::sign_in_check;
use privatecrates_testkit::READER_CLIENT_SECRET;
use serde_json::{Value, json};

#[tokio::test]
async fn the_status_shows_counts_and_nothing_about_customers() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    h.publish_from_ci(
        "acme/story-engine",
        repo,
        &Crate::new("story_engine", "0.1.0", "acme/story-engine"),
    )
    .await;

    // Unauthenticated, on the apex host.
    let response = h.client.get(h.apex("/api/status")).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let text = response.text().await.unwrap();
    for private in [
        "acme",
        "story",
        "crates-store",
        "ghs_",
        "ghu_",
        "localhost",
        "http",
    ] {
        assert!(!text.contains(private), "{private} in {text}");
    }
    let status: Value = serde_json::from_str(&text).unwrap();
    let keys = |v: &Value| {
        let mut keys: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        keys
    };
    assert_eq!(
        keys(&status),
        [
            "commit",
            "github",
            "sign_in",
            "started_at",
            "stripe",
            "version",
            "webhooks"
        ]
    );
    assert_eq!(
        status["webhooks"],
        json!({ "refused_since_start": 0, "last_refused_at": null })
    );
    assert_eq!(status["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(status["commit"], Value::Null);
    assert!(status["started_at"].as_str().unwrap().ends_with('Z'));

    let github = &status["github"];
    assert_eq!(
        keys(github),
        [
            "errors",
            "last_error_at",
            "latency_ms_p50",
            "latency_ms_p95",
            "rate_limited",
            "requests",
            "window_seconds"
        ]
    );
    assert_eq!(github["window_seconds"], 300);
    // Discovery and the publish called GitHub; its 404s (no release yet, no draft) are answers, not errors.
    assert!(github["requests"].as_u64().unwrap() > 10, "{github}");
    assert_eq!(github["errors"], 0);
    assert_eq!(github["rate_limited"], 0);
    assert_eq!(github["last_error_at"], Value::Null);
    let p50 = github["latency_ms_p50"].as_u64().unwrap();
    assert!(p50 <= github["latency_ms_p95"].as_u64().unwrap());

    assert_eq!(
        status["stripe"],
        serde_json::json!({ "configured": false, "requests": 0, "errors": 0 })
    );

    // Registry hosts do not serve it.
    assert_eq!(h.get("/api/status", None).await.status(), 404);
}

/// An image CI built reports the commit it was built from.
#[tokio::test]
async fn the_status_reports_the_commit() {
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let (h, discovered) = Harness::start_prepared(|_, config| {
        config.commit = Some(commit.into());
    })
    .await;
    discovered.unwrap();
    let status: Value = h
        .client
        .get(h.apex("/api/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["commit"], commit);
}

async fn sign_in_status(h: &Harness) -> Value {
    let status: Value = h
        .client
        .get(h.apex("/api/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    status["sign_in"].clone()
}

/// Whether GitHub accepts the Reader App's client secret is reported, and a refused one takes down neither
/// `/healthz` nor the registries.
#[tokio::test]
async fn the_status_reports_the_sign_in_secret() {
    for (secret, state) in [(READER_CLIENT_SECRET, "ok"), ("wrong", "refused")] {
        let (h, discovered) = Harness::start_prepared(|_, config| {
            config.reader_client_secret = secret.into();
        })
        .await;
        discovered.unwrap();
        assert_eq!(
            sign_in_status(&h).await,
            json!({ "state": "unknown", "checked_at": null })
        );

        sign_in_check::check_once(&h.state).await;
        let sign_in = sign_in_status(&h).await;
        assert_eq!(sign_in["state"], state, "{secret}");
        assert!(sign_in["checked_at"].as_str().unwrap().ends_with('Z'));
        assert!(!sign_in.to_string().contains(secret));

        let health = h.client.get(h.apex("/healthz")).send().await.unwrap();
        assert_eq!(health.status(), 200);
        assert_eq!(health.text().await.unwrap(), "ok");
        assert_eq!(h.get("/index/config.json", None).await.status(), 401);
    }
}

/// A sign-in's own code exchange answers the same question: a successful one says the secret is accepted.
#[tokio::test]
async fn a_sign_in_records_that_the_secret_is_accepted() {
    let h = Harness::start().await;
    let token = h.fake.add_user("alice", "ghu_", &[]);
    h.sign_in(&token).await;
    assert_eq!(sign_in_status(&h).await["state"], "ok");
}

#[tokio::test]
async fn stripe_calls_are_counted() {
    let h = Harness::start_with(Options {
        preview: false,
        stripe: true,
        ..Options::default()
    })
    .await;
    let status: Value = h
        .client
        .get(h.apex("/api/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    // Subscriptions were listed at start-up.
    assert_eq!(status["stripe"]["configured"], true);
    assert_eq!(status["stripe"]["requests"], 1);
    assert_eq!(status["stripe"]["errors"], 0);
}
