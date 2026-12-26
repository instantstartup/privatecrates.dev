//! A publish is checked against who sends it, from its headers alone, before any of its body is read.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::Poll,
};

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use bytes::Bytes;
use privatecrates_common::audience;
use serde_json::Value;
use tower::ServiceExt;

use crate::common::{Crate, Harness};

/// A body of `size` bytes that records whether anything ever asked for any of it.
fn watched(size: usize) -> (Body, Arc<AtomicBool>) {
    let polled = Arc::new(AtomicBool::new(false));
    let seen = polled.clone();
    let mut left = size;
    let stream = futures_util::stream::poll_fn(move |_| {
        seen.store(true, Ordering::SeqCst);
        if left == 0 {
            return Poll::Ready(None);
        }
        let chunk = left.min(64 * 1024);
        left -= chunk;
        Poll::Ready(Some(Ok::<_, std::io::Error>(Bytes::from(vec![0; chunk]))))
    });
    (Body::from_stream(stream), polled)
}

/// What a publish was answered, and whether its body was polled.
struct Answer {
    status: StatusCode,
    code: String,
    polled: bool,
}

/// Sends a publish of a `size`-byte body straight to the server's router, so that only the server could read it: an
/// HTTP client would send the body whether or not the server reads it.
async fn publish_watched(
    h: &Harness,
    authorization: Option<&str>,
    size: usize,
    content_length: Option<u64>,
) -> Answer {
    let (body, polled) = watched(size);
    let mut request = Request::put("/api/v1/crates/new")
        .header(header::HOST, format!("acme.localhost:{}", h.port));
    if let Some(authorization) = authorization {
        request = request.header(header::AUTHORIZATION, authorization);
    }
    if let Some(length) = content_length {
        request = request.header(header::CONTENT_LENGTH, length);
    }
    let response = privatecrates_server::router(h.state.clone())
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let error: Value = serde_json::from_slice(&bytes).unwrap_or_default();
    Answer {
        status,
        code: error["errors"][0]["code"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        polled: polled.load(Ordering::SeqCst),
    }
}

const MIB: usize = 1024 * 1024;

#[tokio::test]
async fn publish_with_an_unknown_token_is_refused_before_its_body_is_read() {
    let h = Harness::start().await;
    h.repo("story-engine");
    let answer = publish_watched(&h, Some("ghp_unknown0001"), 20 * MIB, None).await;
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{}", answer.code);
    assert!(!answer.polled, "the body was read");
}

/// Looking up who a new GitHub token belongs to is a check of a new token like any other: past the limit it is
/// refused without asking GitHub.
#[tokio::test]
async fn identifying_a_publisher_counts_against_the_new_token_limit() {
    let (h, discovered) = Harness::start_prepared(|_, config| {
        config.new_tokens.burst = 1;
    })
    .await;
    discovered.unwrap();
    let first = publish_watched(&h, Some("ghp_unknown0001"), 16, None).await;
    assert_eq!(first.status, StatusCode::UNAUTHORIZED, "{}", first.code);

    h.fake.clear_calls();
    let second = publish_watched(&h, Some("ghp_unknown0002"), 16, None).await;
    assert_eq!(
        second.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        second.code
    );
    assert_eq!(second.code, "auth::too_many_new_tokens");
    let calls = h.fake.calls();
    assert!(
        !calls.iter().any(|c| c.starts_with("GET /user")),
        "{calls:?}"
    );
    assert!(!second.polled, "the body was read");
}

#[tokio::test]
async fn publish_past_the_cap_by_content_length_is_refused_unread() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    let writer = h.fake.add_user("alice", "ghu_", &[(repo, true)]);
    // The harness's cap: a 1 MiB `.crate` and 1 MiB of metadata and framing.
    let cap = 2 * MIB as u64;
    let answer = publish_watched(&h, Some(&writer), MIB, Some(cap + 1)).await;
    assert_eq!(answer.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(answer.code, "request::body_too_large");
    assert!(!answer.polled, "the body was read");
}

#[tokio::test]
async fn publish_whose_stream_passes_the_cap_is_refused() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    let writer = h.fake.add_user("alice", "ghu_", &[(repo, true)]);
    // The harness's cap is 2 MiB; this body declares no length and runs past it.
    let answer = publish_watched(&h, Some(&writer), 3 * MIB, None).await;
    assert_eq!(answer.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(answer.code, "request::body_too_large");
}

/// A workflow's token is checked for who sent it before the body, and for what it was issued for after: a token
/// issued for other bytes, another version or another crate publishes nothing.
#[tokio::test]
async fn a_workflow_token_for_anything_but_these_bytes_is_refused() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    let krate = Crate::new("story_engine", "0.1.0", "acme/story-engine");
    let other = Crate::new("story_engine", "0.1.1", "acme/story-engine");
    assert_ne!(krate.cksum(), other.cksum());
    let claims = h
        .fake
        .actions_claims(&h.org, "acme/story-engine", repo, "release.yml");
    let base = h.base();
    for (case, audience) in [
        (
            "other bytes",
            audience::publish(&base, &krate.name, &krate.version, &other.cksum()),
        ),
        (
            "another version",
            audience::publish(&base, &krate.name, &other.version, &krate.cksum()),
        ),
        (
            "another crate",
            audience::publish(&base, "other_crate", &krate.version, &krate.cksum()),
        ),
    ] {
        let token = h.fake.oidc_token(&audience, &claims);
        let response = h.publish(&krate, &token).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{case}");
        let error: Value = response.json().await.unwrap();
        assert_eq!(
            error["errors"][0]["code"], "publish::token_not_bound",
            "{case}: {error}"
        );
    }
    // The same workflow, with a token for these bytes, publishes them.
    h.publish_from_ci("acme/story-engine", repo, &krate).await;
}

#[tokio::test]
async fn publish_with_a_registry_token_is_refused_before_its_body() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    let (token, _) = h
        .state
        .registry_tokens
        .issue("acme", h.org.id, repo, ("alice", 7))
        .await
        .unwrap();
    let answer = publish_watched(&h, Some(&token), MIB, None).await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN);
    assert_eq!(answer.code, "publish::registry_token_read_only");
    assert!(!answer.polled, "the body was read");
}

#[tokio::test]
async fn publish_by_anyone_outside_the_registry_is_refused_before_its_body() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    let outsider = h.fake.add_user("mallory", "ghu_", &[]);
    let mut foreign = h
        .fake
        .actions_claims(&h.org, "acme/story-engine", repo, "release.yml");
    foreign["repository_owner_id"] = "999999".into();
    let foreign_workflow = h.fake.oidc_token("any audience", &foreign);
    for (case, authorization, status) in [
        ("no credential", None, StatusCode::UNAUTHORIZED),
        (
            "no repository here",
            Some(outsider.as_str()),
            StatusCode::FORBIDDEN,
        ),
        (
            "a workflow elsewhere",
            Some(foreign_workflow.as_str()),
            StatusCode::FORBIDDEN,
        ),
    ] {
        let answer = publish_watched(&h, authorization, MIB, None).await;
        assert_eq!(answer.status, status, "{case}: {}", answer.code);
        assert!(!answer.polled, "{case}: the body was read");
    }
}

#[tokio::test]
async fn a_known_publishers_body_is_read() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    let writer = h.fake.add_user("alice", "ghu_", &[(repo, true)]);
    // Zeros are no publish body, but they are read to find that out.
    let answer = publish_watched(&h, Some(&writer), 16, None).await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{}", answer.code);
    assert!(answer.polled);
}

/// The publish limit counts each publisher once, however their token is spelled, and every token a workflow's
/// repository is issued together.
#[tokio::test]
async fn the_publish_limit_counts_per_publisher() {
    let (h, discovered) = Harness::start_prepared(|_, config| {
        config.publish_rate_per_minute = 2;
    })
    .await;
    discovered.unwrap();
    let repo = h.repo("story-engine");
    let writer = h.fake.add_user("alice", "ghu_", &[(repo, true)]);
    let other = h.fake.add_user("bob", "ghu_", &[(repo, true)]);
    let workflow = |audience: &str| {
        let claims = h
            .fake
            .actions_claims(&h.org, "acme/story-engine", repo, "release.yml");
        h.fake.oidc_token(audience, &claims)
    };
    let limited = "publish::rate_limited";
    // Each publish below is let through and refused only for its body: zeros are no publish.
    for (case, authorization, code) in [
        (
            "a user's token",
            writer.clone(),
            "publish::metadata_invalid",
        ),
        (
            "the same with a Bearer scheme",
            format!("Bearer {writer}"),
            "publish::metadata_invalid",
        ),
        (
            "the same with a token scheme",
            format!("token {writer}"),
            limited,
        ),
        ("another user", other, "publish::metadata_invalid"),
        ("a workflow", workflow("one"), "publish::metadata_invalid"),
        (
            "another token from its repository",
            workflow("two"),
            "publish::metadata_invalid",
        ),
        ("a third", workflow("three"), limited),
    ] {
        let answer = publish_watched(&h, Some(&authorization), 16, None).await;
        assert_eq!(answer.code, code, "{case}");
    }
}

/// Who publishes is looked up once, before the body: what the publish checks after it comes from the caches.
#[tokio::test]
async fn a_publish_asks_github_about_its_publisher_once() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    h.publish_from_ci(
        "acme/story-engine",
        repo,
        &Crate::new("story_engine", "0.1.0", "acme/story-engine"),
    )
    .await;
    h.fake.write_file(
        h.org.storage_repo,
        "owners/story_engine.toml",
        &format!(
            "repository_id = {repo}\nrepository = \"acme/story-engine\"\npublish_workflows = [\"release.yml\"]\nallow_manual_publish = true\n"
        ),
    );
    h.refresh().await;

    // An App user token: the user and their repositories, once each.
    let app_user = h.fake.add_user("alice", "ghu_", &[(repo, true)]);
    h.fake.clear_calls();
    let next = Crate::new("story_engine", "0.2.0", "acme/story-engine");
    assert_eq!(h.publish(&next, &app_user).await.status(), 200);
    let calls = h.fake.calls();
    let user_calls: Vec<_> = calls
        .iter()
        .filter(|c| c.starts_with("GET /user"))
        .collect();
    assert_eq!(user_calls.len(), 2, "{calls:?}");

    // Another GitHub token: the user once, and each repository it is asked about once.
    let oauth = h.fake.add_user("bob", "gho_", &[(repo, true)]);
    h.fake.clear_calls();
    let next = Crate::new("story_engine", "0.3.0", "acme/story-engine");
    assert_eq!(h.publish(&next, &oauth).await.status(), 200);
    let calls = h.fake.calls();
    assert_eq!(
        calls.iter().filter(|c| *c == "GET /user").count(),
        1,
        "{calls:?}"
    );
    let mut lookups: Vec<_> = calls
        .iter()
        .filter(|c| c.starts_with("GET /repositories/"))
        .collect();
    let asked = lookups.len();
    lookups.sort();
    lookups.dedup();
    assert_eq!(lookups.len(), asked, "{calls:?}");
}
