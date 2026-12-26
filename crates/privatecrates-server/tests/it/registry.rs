//! The registry's behaviour over HTTP, against a fake GitHub.

use crate::common::{
    COMMIT, Crate, DiscoverAll, Harness, REGISTRY_TOKEN_SECRET, error_code, error_detail,
};
use privatecrates_common::audience;
use privatecrates_server::records::{IndexBlob, IndexBlobSource, IndexHead};
use privatecrates_testkit::FakeGitHub;
use serde_json::{Value, json};

#[tokio::test]
async fn config_json_needs_a_token_and_access() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");

    let response = h.get("/index/config.json", None).await;
    assert_eq!(response.status(), 401);
    assert_eq!(
        response.headers()["www-authenticate"],
        format!("Cargo login_url=\"{}/login\"", h.base()).as_str()
    );

    let member = h.fake.add_user("alice", "ghu_", &[(repo, false)]);
    let response = h.get("/index/config.json", Some(&member)).await;
    assert_eq!(response.status(), 200);
    let config: Value = response.json().await.unwrap();
    assert_eq!(config["auth-required"], true);
    assert_eq!(config["api"], h.base());

    let outsider = h.fake.add_user("mallory", "ghu_", &[]);
    assert_eq!(
        h.get("/index/config.json", Some(&outsider)).await.status(),
        403
    );

    let unknown_tenant = h
        .client
        .get(format!(
            "http://other.localhost:{}/index/config.json",
            h.port
        ))
        .header("Authorization", &member)
        .send()
        .await
        .unwrap();
    assert_eq!(unknown_tenant.status(), 403);
}

/// Anyone outside an organisation gets the same answers from its registry as from a name with no registry, so
/// probing names cannot reveal which organisations use PrivateCrates, nor which organisation a registry belongs to.
#[tokio::test]
async fn unknown_names_look_like_registries_without_access() {
    let h = Harness::start().await;
    let beta = h.fake.add_org("beta-corp", "beta");
    h.state.discover().await.unwrap();
    let engine = h.fake.add_repo(&beta, "engine");
    let base = |slug: &str| format!("http://{slug}.localhost:{}", h.port);
    let krate = Crate::new("engine", "0.1.0", "beta-corp/engine");
    let claims = h
        .fake
        .actions_claims(&beta, "beta-corp/engine", engine, "release.yml");
    let token = h.fake.oidc_token(
        &audience::publish(&base("beta"), &krate.name, &krate.version, &krate.cksum()),
        &claims,
    );
    let published = h
        .client
        .put(format!("{}/api/v1/crates/new", base("beta")))
        .header("Authorization", token)
        .body(krate.body())
        .send()
        .await
        .unwrap();
    assert_eq!(
        published.status(),
        200,
        "{}",
        published.text().await.unwrap()
    );

    // People and workflows of another organisation, acme, which has its own registry.
    let acme_repo = h.repo("story-engine");
    let app_user = h.fake.add_user("mallory", "ghu_", &[(acme_repo, true)]);
    let oauth = h.fake.add_user("trudy", "gho_", &[(acme_repo, true)]);
    let acme_claims = h
        .fake
        .actions_claims(&h.org, "acme/story-engine", acme_repo, "release.yml");
    let next = Crate::new("engine", "0.2.0", "beta-corp/engine");

    let answer =
        |slug: &'static str, method: &'static str, path: &'static str, auth: Option<String>| {
            let url = format!("{}{path}", base(slug));
            let request = match method {
                "GET" => h.client.get(url),
                "POST" => h.client.post(url),
                "PUT" => h.client.put(url).body(next.body()),
                "DELETE" => h.client.delete(url),
                _ => unreachable!(),
            };
            let request = match auth {
                Some(auth) => request.header("Authorization", auth),
                None => request,
            };
            async move {
                let response = request.send().await.unwrap();
                let status = response.status().as_u16();
                let challenge = response
                    .headers()
                    .get("www-authenticate")
                    .map(|v| v.to_str().unwrap().replace(slug, "NAME"));
                let body = response.text().await.unwrap();
                assert!(
                    !body.contains("beta-corp"),
                    "{slug} {method} {path}: {body}"
                );
                (status, challenge, body.replace(slug, "NAME"))
            }
        };
    let publish_token = |slug: &str| {
        h.fake.oidc_token(
            &audience::publish(&base(slug), &next.name, &next.version, &next.cksum()),
            &acme_claims,
        )
    };
    let read_token = |slug: &str| {
        h.fake
            .oidc_token(&audience::read(&base(slug)), &acme_claims)
    };

    let mut cases = Vec::new();
    for (method, path) in [
        ("GET", "/"),
        ("GET", "/login"),
        ("GET", "/api/v1/auth"),
        ("GET", "/index/config.json"),
        ("GET", "/index/en/gi/engine"),
        ("GET", "/api/v1/crates?q=engine"),
        ("GET", "/api/v1/crates/engine/0.1.0/download"),
        ("PUT", "/api/v1/crates/new"),
        ("DELETE", "/api/v1/crates/engine/0.1.0/yank"),
        ("POST", "/api/v1/oidc/exchange"),
    ] {
        for auth in [None, Some(app_user.clone()), Some(oauth.clone())] {
            cases.push((method, path, auth.clone(), auth));
        }
    }
    cases.push((
        "PUT",
        "/api/v1/crates/new",
        Some(publish_token("beta")),
        Some(publish_token("nosuch")),
    ));
    cases.push((
        "POST",
        "/api/v1/oidc/exchange",
        Some(read_token("beta")),
        Some(read_token("nosuch")),
    ));
    for (method, path, real_auth, unknown_auth) in cases {
        let real = answer("beta", method, path, real_auth).await;
        let unknown = answer("nosuch", method, path, unknown_auth).await;
        assert_eq!(real, unknown, "{method} {path}");
    }
}

#[tokio::test]
async fn trusted_publish_then_read_and_download() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    let krate = Crate::new("story_engine", "0.2.0", "acme/story-engine");
    h.publish_from_ci("acme/story-engine", repo, &krate).await;

    // The owners file records the repository and the workflow that first published.
    let owner = h
        .fake
        .file(h.org.storage_repo, "owners/story_engine.toml")
        .unwrap();
    assert!(owner.contains(&format!("repository_id = {repo}")));
    assert!(owner.contains("publish_workflows = [\"release.yml\"]"));

    // An immutable release holds the crate and its provenance.
    let releases = h.fake.releases(h.org.storage_repo);
    assert_eq!(
        releases,
        vec![(
            "story_engine-0.2.0".to_owned(),
            true,
            vec![
                "story_engine-0.2.0.crate".to_owned(),
                "story_engine-0.2.0.provenance.jwt".to_owned()
            ]
        )]
    );
    // Every write is a commit by the storage App, naming the publisher.
    let commits = h.fake.commits(h.org.storage_repo);
    let ours: Vec<_> = commits
        .iter()
        .filter(|c| c.by_installation.is_some())
        .collect();
    assert_eq!(ours.len(), 2);
    assert!(
        ours.iter()
            .all(|c| c.by_installation == Some(h.org.storage_installation))
    );
    assert!(
        ours[1]
            .message
            .contains("workflow acme/story-engine/.github/workflows/release.yml")
    );

    // A reader of the repository sees the index line and can download.
    let reader = h.fake.add_user("alice", "ghu_", &[(repo, false)]);
    let response = h.get("/index/st/or/story_engine", Some(&reader)).await;
    assert_eq!(response.status(), 200);
    let etag = response.headers()["etag"].to_str().unwrap().to_owned();
    let line: Value = serde_json::from_str(response.text().await.unwrap().trim()).unwrap();
    assert_eq!(line["vers"], "0.2.0");
    assert_eq!(line["cksum"], krate.cksum());
    assert_eq!(line["yanked"], false);

    let not_modified = h
        .client
        .get(h.url("/index/st/or/story_engine"))
        .header("Authorization", &reader)
        .header("If-None-Match", &etag)
        .send()
        .await
        .unwrap();
    assert_eq!(not_modified.status(), 304);

    let download = h
        .get("/api/v1/crates/story_engine/0.2.0/download", Some(&reader))
        .await;
    assert_eq!(download.status(), 302);
    let location = download.headers()["location"].to_str().unwrap().to_owned();
    let bytes = reqwest::get(location).await.unwrap().bytes().await.unwrap();
    assert_eq!(bytes.to_vec(), krate.bytes());

    // Someone who cannot read the repository cannot tell the crate exists.
    let outsider = h
        .fake
        .add_user("mallory", "ghu_", &[(h.repo("other"), true)]);
    assert_eq!(
        h.get("/index/st/or/story_engine", Some(&outsider))
            .await
            .status(),
        404
    );
    assert_eq!(
        h.get(
            "/api/v1/crates/story_engine/0.2.0/download",
            Some(&outsider)
        )
        .await
        .status(),
        404
    );
    assert_eq!(
        h.get("/index/no/ne/nonexistent", Some(&reader))
            .await
            .status(),
        404
    );
}

#[tokio::test]
async fn the_provenance_asset_is_the_publish_token() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    let krate = Crate::new("story_engine", "0.2.0", "acme/story-engine");
    let token = h.publish_token("acme/story-engine", repo, "release.yml", &krate);
    assert_eq!(h.publish(&krate, &token).await.status(), 200);
    let provenance = h
        .fake
        .asset(
            h.org.storage_repo,
            "story_engine-0.2.0",
            "story_engine-0.2.0.provenance.jwt",
        )
        .unwrap();
    assert_eq!(provenance, token.as_bytes());
}

#[tokio::test]
async fn permission_lookups_are_cached() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    h.publish_from_ci(
        "acme/story-engine",
        repo,
        &Crate::new("story_engine", "0.2.0", "acme/story-engine"),
    )
    .await;
    let reader = h.fake.add_user("alice", "ghu_", &[(repo, false)]);
    h.fake.clear_calls();
    for _ in 0..5 {
        assert_eq!(
            h.get("/index/st/or/story_engine", Some(&reader))
                .await
                .status(),
            200
        );
        assert_eq!(
            h.get("/index/config.json", Some(&reader)).await.status(),
            200
        );
    }
    let calls = h.fake.calls();
    let user_calls = calls.iter().filter(|c| c.contains("/user")).count();
    assert_eq!(
        user_calls, 2,
        "one /user and one repository-set call: {calls:?}"
    );
    assert!(
        !calls.iter().any(|c| c.contains("/git/")),
        "index served from cache: {calls:?}"
    );
}

#[tokio::test]
async fn publish_token_is_bound_to_the_bytes() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    let krate = Crate::new("story_engine", "0.2.0", "acme/story-engine");
    let token = h.publish_token("acme/story-engine", repo, "release.yml", &krate);

    let mut tampered = krate.clone();
    tampered.extra = "pub fn evil() {}".into();
    let response = h.publish(&tampered, &token).await;
    assert_eq!(response.status(), 403);
    assert!(error_detail(response).await.contains("audience"));

    let mut other_version = krate.clone();
    other_version.version = "0.3.0".into();
    assert_eq!(h.publish(&other_version, &token).await.status(), 403);

    // A token for reading is not a publish token.
    let claims = h
        .fake
        .actions_claims(&h.org, "acme/story-engine", repo, "release.yml");
    let read_token = h.fake.oidc_token(&audience::read(&h.base()), &claims);
    assert_eq!(h.publish(&krate, &read_token).await.status(), 403);

    assert!(h.fake.releases(h.org.storage_repo).is_empty());
}

#[tokio::test]
async fn first_publish_must_come_from_the_declared_repository() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    let other = h.repo("other");
    let krate = Crate::new("story_engine", "0.1.0", "acme/story-engine");
    let token = h.publish_token("acme/other", other, "release.yml", &krate);
    let response = h.publish(&krate, &token).await;
    assert_eq!(response.status(), 403);
    assert!(error_detail(response).await.contains("package.repository"));

    let mut undeclared = krate.clone();
    undeclared.repository = None;
    let token = h.publish_token("acme/story-engine", repo, "release.yml", &undeclared);
    assert_eq!(h.publish(&undeclared, &token).await.status(), 403);

    // A workflow in another organisation.
    let mut foreign = h
        .fake
        .actions_claims(&h.org, "acme/story-engine", repo, "release.yml");
    foreign["repository_owner_id"] = "999999".into();
    let token = h.fake.oidc_token(
        &audience::publish(&h.base(), &krate.name, &krate.version, &krate.cksum()),
        &foreign,
    );
    assert_eq!(h.publish(&krate, &token).await.status(), 403);
}

#[tokio::test]
async fn later_publishes_must_use_an_allowed_workflow_environment_and_ref() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    h.publish_from_ci(
        "acme/story-engine",
        repo,
        &Crate::new("story_engine", "0.1.0", "acme/story-engine"),
    )
    .await;

    let next = Crate::new("story_engine", "0.2.0", "acme/story-engine");
    let token = h.publish_token("acme/story-engine", repo, "sneaky.yml", &next);
    let response = h.publish(&next, &token).await;
    assert_eq!(response.status(), 403);
    assert!(error_detail(response).await.contains("sneaky.yml"));

    // Another repository cannot publish a crate it does not own, even with the same workflow name.
    let other = h.repo("other");
    let token = h.publish_token("acme/other", other, "release.yml", &next);
    assert_eq!(h.publish(&next, &token).await.status(), 403);

    // An administrator requires an environment.
    h.fake.write_file(
        h.org.storage_repo,
        "owners/story_engine.toml",
        &format!(
            "repository_id = {repo}\nrepository = \"acme/story-engine\"\npublish_workflows = [\"release.yml\"]\npublish_environment = \"crates\"\n"
        ),
    );
    h.refresh().await;
    let token = h.publish_token("acme/story-engine", repo, "release.yml", &next);
    assert_eq!(h.publish(&next, &token).await.status(), 403);
    let mut claims = h
        .fake
        .actions_claims(&h.org, "acme/story-engine", repo, "release.yml");
    claims["environment"] = "crates".into();
    let token = h.fake.oidc_token(
        &audience::publish(&h.base(), &next.name, &next.version, &next.cksum()),
        &claims,
    );
    assert_eq!(h.publish(&next, &token).await.status(), 200);

    // An administrator limits publishing to tags.
    h.fake.write_file(
        h.org.storage_repo,
        "owners/story_engine.toml",
        &format!(
            "repository_id = {repo}\nrepository = \"acme/story-engine\"\npublish_workflows = [\"release.yml\"]\npublish_environment = \"crates\"\npublish_refs = [\"refs/tags/*\"]\n"
        ),
    );
    h.refresh().await;
    let next = Crate::new("story_engine", "0.3.0", "acme/story-engine");
    let audience = audience::publish(&h.base(), &next.name, &next.version, &next.cksum());
    claims["ref"] = "refs/heads/feature".into();
    let response = h
        .publish(&next, &h.fake.oidc_token(&audience, &claims))
        .await;
    assert_eq!(response.status(), 403);
    let detail = error_detail(response).await;
    assert!(
        detail.contains("refs/heads/feature") && detail.contains("publish_refs"),
        "{detail}"
    );
    claims["ref"] = "refs/tags/v0.3.0".into();
    let token = h.fake.oidc_token(&audience, &claims);
    assert_eq!(h.publish(&next, &token).await.status(), 200);
}

#[tokio::test]
async fn manual_publishing_is_opt_in_and_needs_push() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    let pusher = h.fake.add_user("alice", "ghu_", &[(repo, true)]);
    let reader = h.fake.add_user("bob", "ghu_", &[(repo, false)]);

    // A brand-new crate cannot be published from a machine.
    let first = Crate::new("story_engine", "0.1.0", "acme/story-engine");
    let response = h.publish(&first, &pusher).await;
    assert_eq!(response.status(), 403);
    assert!(error_detail(response).await.contains("GitHub Actions only"));

    h.publish_from_ci("acme/story-engine", repo, &first).await;
    let next = Crate::new("story_engine", "0.2.0", "acme/story-engine");
    assert_eq!(h.publish(&next, &pusher).await.status(), 403);

    h.fake.write_file(
        h.org.storage_repo,
        "owners/story_engine.toml",
        &format!(
            "repository_id = {repo}\nrepository = \"acme/story-engine\"\npublish_workflows = [\"release.yml\"]\nallow_manual_publish = true\n"
        ),
    );
    h.refresh().await;
    let response = h.publish(&next, &reader).await;
    assert_eq!(response.status(), 403);
    assert!(error_detail(response).await.contains("push access"));
    assert_eq!(h.publish(&next, &pusher).await.status(), 200);

    // Manual publishes have no provenance asset, and the commit says so.
    let releases = h.fake.releases(h.org.storage_repo);
    assert_eq!(releases[1].2, vec!["story_engine-0.2.0.crate".to_owned()]);
    let commits = h.fake.commits(h.org.storage_repo);
    assert!(
        commits
            .last()
            .unwrap()
            .message
            .contains("Published by alice (manual publish from commit 0123456789abcdef0123456789abcdef01234567, no provenance)")
    );
}

#[tokio::test]
async fn an_organisation_can_allow_publishing_from_machines() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    let writer = h.fake.add_user("alice", "ghu_", &[(repo, true)]);
    let reader = h.fake.add_user("bob", "ghu_", &[(repo, false)]);
    let first = Crate::new("story_engine", "0.1.0", "acme/story-engine");

    // Not allowed: the refusal says how to publish from CI, and that an admin can allow this.
    let response = h.publish(&first, &writer).await;
    assert_eq!(response.status(), 403);
    let detail = error_detail(response).await;
    assert!(
        detail.contains("cargo privatecrates init --registry acme"),
        "{detail}"
    );
    assert!(detail.contains("story_engine-v0.1.0"), "{detail}");
    assert!(detail.contains("allow_manual_publish = true"), "{detail}");

    h.fake.write_file(
        h.org.storage_repo,
        "privatecrates.toml",
        "slug = \"acme\"\nallow_manual_publish = true\n",
    );
    h.refresh().await;
    h.state.discover().await.unwrap();

    // Not from a clean git checkout.
    for krate in [first.clone().dirty(), first.clone().without_vcs()] {
        let response = h.publish(&krate, &writer).await;
        assert_eq!(response.status(), 403);
        assert!(error_detail(response).await.contains("clean git checkout"));
    }
    // The repository must be named, and in the organisation.
    for repository in [
        None,
        Some("https://github.com/elsewhere/story-engine".to_owned()),
    ] {
        let krate = Crate {
            repository,
            ..first.clone()
        };
        let response = h.publish(&krate, &writer).await;
        assert_eq!(response.status(), 403);
        assert!(
            error_detail(response)
                .await
                .contains("needs `package.repository`")
        );
    }
    // A repository that does not exist, and one the publisher cannot read, look the same.
    let missing = Crate::new("story_engine", "0.1.0", "acme/missing");
    assert_eq!(h.publish(&missing, &writer).await.status(), 404);
    let other = h.repo("other");
    let other_crate = Crate::new("story_engine", "0.1.0", "acme/other");
    let response = h.publish(&other_crate, &writer).await;
    assert_eq!(response.status(), 404, "{other}");
    // Read access is not enough.
    let response = h.publish(&first, &reader).await;
    assert_eq!(response.status(), 403);
    assert!(error_detail(response).await.contains("push access"));

    // A writer publishes the first version from their machine; the crate belongs to the repository it names.
    assert_eq!(h.publish(&first, &writer).await.status(), 200);
    let owners = h
        .fake
        .file(h.org.storage_repo, "owners/story_engine.toml")
        .unwrap();
    assert!(
        owners.contains(&format!("repository_id = {repo}")),
        "{owners}"
    );
    assert!(owners.contains("publish_workflows = []"), "{owners}");
    let commit = h.fake.commits(h.org.storage_repo).pop().unwrap();
    assert!(
        commit
            .message
            .contains(&format!("alice (manual publish from commit {COMMIT}")),
        "{}",
        commit.message
    );

    // Later versions can come from any workflow in the owning repository, or from the machine again.
    let next = Crate::new("story_engine", "0.2.0", "acme/story-engine");
    let token = h.publish_token("acme/story-engine", repo, "publish.yml", &next);
    assert_eq!(h.publish(&next, &token).await.status(), 200);
    let third = Crate::new("story_engine", "0.3.0", "acme/story-engine");
    assert_eq!(h.publish(&third, &writer).await.status(), 200);
}

#[tokio::test]
async fn repositories_can_override_the_default() {
    let h = Harness::start().await;
    let tools = h.repo("tools");
    let core = h.repo("core");
    let alice = h
        .fake
        .add_user("alice", "ghu_", &[(tools, true), (core, true)]);
    let settings = |text: &str| {
        h.fake.write_file(
            h.org.storage_repo,
            "privatecrates.toml",
            &format!("slug = \"acme\"\n{text}"),
        );
    };
    let reload = || async {
        h.refresh().await;
        h.state.discover().await.unwrap();
    };

    // Off by default, on for tools.
    settings("\n[repositories.tools]\nallow_manual_publish = true\n");
    reload().await;
    let tool = Crate::new("tool", "0.1.0", "acme/tools");
    assert_eq!(h.publish(&tool, &alice).await.status(), 200);
    let kernel = Crate::new("kernel", "0.1.0", "acme/core");
    let response = h.publish(&kernel, &alice).await;
    assert_eq!(response.status(), 403);
    assert!(error_detail(response).await.contains("GitHub Actions only"));

    // On by default, off for core; tools still allowed, including under a new name that the settings use.
    settings("allow_manual_publish = true\n\n[repositories.core]\nallow_manual_publish = false\n");
    reload().await;
    assert_eq!(h.publish(&kernel, &alice).await.status(), 403);
    h.fake.rename_repo(tools, "toolbox");
    settings("\n[repositories.toolbox]\nallow_manual_publish = true\n");
    reload().await;
    let next = Crate::new("tool", "0.2.0", "acme/toolbox");
    assert_eq!(h.publish(&next, &alice).await.status(), 200);
    // A setting under the old name still applies, while the new name has none of its own.
    settings("\n[repositories.tools]\nallow_manual_publish = true\n");
    reload().await;
    let third = Crate::new("tool", "0.3.0", "acme/toolbox");
    assert_eq!(h.publish(&third, &alice).await.status(), 200);
    // The current name's own setting wins.
    settings(
        "\n[repositories.tools]\nallow_manual_publish = true\n[repositories.toolbox]\nallow_manual_publish = false\n",
    );
    reload().await;
    let fourth = Crate::new("tool", "0.4.0", "acme/toolbox");
    assert_eq!(h.publish(&fourth, &alice).await.status(), 403);
}

#[tokio::test]
async fn versions_are_immutable() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    let krate = Crate::new("story_engine", "0.1.0", "acme/story-engine");
    h.publish_from_ci("acme/story-engine", repo, &krate).await;

    let mut again = krate.clone();
    again.extra = "// different".into();
    let token = h.publish_token("acme/story-engine", repo, "release.yml", &again);
    let response = h.publish(&again, &token).await;
    assert_eq!(response.status(), 409);
    assert!(error_detail(response).await.contains("already published"));
}

#[tokio::test]
async fn publishing_needs_immutable_releases() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    h.fake.set_immutable_releases(h.org.storage_repo, false);
    let krate = Crate::new("story_engine", "0.1.0", "acme/story-engine");
    let token = h.publish_token("acme/story-engine", repo, "release.yml", &krate);
    let response = h.publish(&krate, &token).await;
    assert_eq!(response.status(), 424);
    assert!(error_detail(response).await.contains("immutable releases"));
    assert!(
        h.fake
            .file(h.org.storage_repo, "index/st/or/story_engine")
            .is_none()
    );
    assert!(h.fake.releases(h.org.storage_repo).is_empty());
    // The refused first publish keeps the name for its repository.
    assert!(
        h.fake
            .file(h.org.storage_repo, "owners/story_engine.toml")
            .is_some()
    );

    // Once enabled, the same publish succeeds.
    h.fake.set_immutable_releases(h.org.storage_repo, true);
    assert_eq!(h.publish(&krate, &token).await.status(), 200);
}

#[tokio::test]
async fn a_crash_before_the_index_append_is_recovered() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    h.publish_from_ci(
        "acme/story-engine",
        repo,
        &Crate::new("story_engine", "0.1.0", "acme/story-engine"),
    )
    .await;

    // Same bytes: the leftover release is reused.
    let krate = Crate::new("story_engine", "0.2.0", "acme/story-engine");
    h.fake.add_release(
        h.org.storage_repo,
        "story_engine-0.2.0",
        "story_engine-0.2.0.crate",
        &krate.bytes(),
    );
    h.fake.add_release_asset(
        h.org.storage_repo,
        "story_engine-0.2.0",
        "story_engine-0.2.0.provenance.jwt",
        b"a token",
    );
    h.publish_from_ci("acme/story-engine", repo, &krate).await;
    let index = h
        .fake
        .file(h.org.storage_repo, "index/st/or/story_engine")
        .unwrap();
    assert!(index.contains("\"vers\":\"0.2.0\""));

    // Same bytes without provenance: a workflow publish can never add it, so the version is lost for good.
    let bare = Crate::new("story_engine", "0.4.0", "acme/story-engine");
    h.fake.add_release(
        h.org.storage_repo,
        "story_engine-0.4.0",
        "story_engine-0.4.0.crate",
        &bare.bytes(),
    );
    let token = h.publish_token("acme/story-engine", repo, "release.yml", &bare);
    let response = h.publish(&bare, &token).await;
    assert_eq!(response.status(), 409);
    assert_eq!(
        error_code(response).await,
        "publish::release_without_provenance"
    );
    let index = h
        .fake
        .file(h.org.storage_repo, "index/st/or/story_engine")
        .unwrap();
    assert!(!index.contains("\"vers\":\"0.4.0\""));

    // Different bytes: the version is lost for good.
    let other = Crate::new("story_engine", "0.3.0", "acme/story-engine");
    h.fake.add_release(
        h.org.storage_repo,
        "story_engine-0.3.0",
        "story_engine-0.3.0.crate",
        b"something else",
    );
    let token = h.publish_token("acme/story-engine", repo, "release.yml", &other);
    let response = h.publish(&other, &token).await;
    assert_eq!(response.status(), 409);
    assert!(
        error_detail(response)
            .await
            .contains("publish a new version")
    );

    // A manual publish stores no provenance, so a leftover holding its bytes alone is reused.
    h.fake.write_file(
        h.org.storage_repo,
        "owners/story_engine.toml",
        &format!(
            "repository_id = {repo}\nrepository = \"acme/story-engine\"\npublish_workflows = [\"release.yml\"]\nallow_manual_publish = true\n"
        ),
    );
    h.refresh().await;
    let alice = h.fake.add_user("alice", "ghu_", &[(repo, true)]);
    let manual = Crate::new("story_engine", "0.5.0", "acme/story-engine");
    h.fake.add_release(
        h.org.storage_repo,
        "story_engine-0.5.0",
        "story_engine-0.5.0.crate",
        &manual.bytes(),
    );
    assert_eq!(h.publish(&manual, &alice).await.status(), 200);
    let index = h
        .fake
        .file(h.org.storage_repo, "index/st/or/story_engine")
        .unwrap();
    assert!(index.contains("\"vers\":\"0.5.0\""));
}

#[tokio::test]
async fn publish_lists_one_page_of_releases_and_leaves_an_older_draft() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    // Seeded first, so it is older than the 150 releases after it and off the newest page.
    h.fake
        .add_draft_release(h.org.storage_repo, "story_engine-0.1.0");
    for i in 0..150 {
        h.fake.add_release(
            h.org.storage_repo,
            &format!("seed-{i}"),
            &format!("seed-{i}.crate"),
            b"seed",
        );
    }
    h.fake.clear_calls();
    h.publish_from_ci(
        "acme/story-engine",
        repo,
        &Crate::new("story_engine", "0.1.0", "acme/story-engine"),
    )
    .await;
    let lists = h
        .fake
        .calls()
        .into_iter()
        .filter(|c| c.starts_with("GET /repos/") && c.ends_with("/releases"))
        .count();
    assert_eq!(lists, 1);
    assert_eq!(
        h.fake.drafts(h.org.storage_repo),
        vec!["story_engine-0.1.0".to_string()]
    );
    assert!(
        h.fake
            .releases(h.org.storage_repo)
            .iter()
            .any(|(tag, immutable, _)| tag == "story_engine-0.1.0" && *immutable)
    );
}

#[tokio::test]
async fn publish_deletes_a_recent_stale_draft() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    h.fake
        .add_draft_release(h.org.storage_repo, "story_engine-0.1.0");
    h.publish_from_ci(
        "acme/story-engine",
        repo,
        &Crate::new("story_engine", "0.1.0", "acme/story-engine"),
    )
    .await;
    assert!(h.fake.drafts(h.org.storage_repo).is_empty());
    let releases = h.fake.releases(h.org.storage_repo);
    assert_eq!(releases.len(), 1);
    assert_eq!(releases[0].0, "story_engine-0.1.0");
}

#[tokio::test]
async fn name_clashes_with_crates_io() {
    let h = Harness::start().await;
    let repo = h.repo("serde");
    h.fake.add_crates_io_crate("serde");
    let krate = Crate::new("serde", "1.0.0", "acme/serde");
    let token = h.publish_token("acme/serde", repo, "release.yml", &krate);
    let response = h.publish(&krate, &token).await;
    assert_eq!(response.status(), 403);
    assert!(error_detail(response).await.contains("exists on crates.io"));

    h.fake.write_file(
        h.org.storage_repo,
        "privatecrates.toml",
        "slug = \"acme\"\nname_clash = \"warn\"\n",
    );
    h.state.discover().await.unwrap();
    let response = h.publish(&krate, &token).await;
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert!(
        body["warnings"]["other"][0]
            .as_str()
            .unwrap()
            .contains("crates.io")
    );
}

#[tokio::test]
async fn dependencies_must_be_here_or_on_crates_io() {
    let h = Harness::start().await;
    let core_repo = h.repo("story-core");
    let repo = h.repo("story-engine");
    h.publish_from_ci(
        "acme/story-core",
        core_repo,
        &Crate::new("story_core", "0.1.0", "acme/story-core"),
    )
    .await;

    let bad =
        Crate::new("story_engine", "0.1.0", "acme/story-engine").dep(&h, "missing", "^1", None);
    let token = h.publish_token("acme/story-engine", repo, "release.yml", &bad);
    let response = h.publish(&bad, &token).await;
    assert_eq!(response.status(), 400);
    assert!(error_detail(response).await.contains("missing"));

    let foreign = Crate::new("story_engine", "0.1.0", "acme/story-engine").dep(
        &h,
        "x",
        "^1",
        Some("sparse+https://other.example/index/"),
    );
    let token = h.publish_token("acme/story-engine", repo, "release.yml", &foreign);
    assert_eq!(h.publish(&foreign, &token).await.status(), 400);

    let good = Crate::new("story_engine", "0.1.0", "acme/story-engine")
        .dep(&h, "story_core", "^0.1", None)
        .dep(
            &h,
            "serde",
            "^1",
            Some("https://github.com/rust-lang/crates.io-index"),
        );
    h.publish_from_ci("acme/story-engine", repo, &good).await;
    let index = h
        .fake
        .file(h.org.storage_repo, "index/st/or/story_engine")
        .unwrap();
    let line: Value = serde_json::from_str(index.trim()).unwrap();
    assert_eq!(line["deps"][0]["name"], "story_core");
    assert!(line["deps"][0].get("registry").is_none());
    assert_eq!(
        line["deps"][1]["registry"],
        "https://github.com/rust-lang/crates.io-index"
    );
}

#[tokio::test]
async fn a_dependency_the_crate_file_lacks_is_refused() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    h.publish_from_ci(
        "acme/story-engine",
        repo,
        &Crate::new("story_core", "0.1.0", "acme/story-engine"),
    )
    .await;
    let mut krate = Crate::new("story_engine", "0.1.0", "acme/story-engine").dep(
        &h,
        "story_core",
        "^0.1",
        None,
    );
    krate.manifest_deps.clear();
    let commits = h.fake.commits(h.org.storage_repo).len();
    let token = h.publish_token("acme/story-engine", repo, "release.yml", &krate);
    let response = h.publish(&krate, &token).await;
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["errors"][0]["code"], "publish::crate_file_invalid");
    let detail = body["errors"][0]["detail"].as_str().unwrap();
    assert!(
        detail.contains("differ on dependency `story_core`"),
        "{detail}"
    );
    assert_eq!(h.fake.commits(h.org.storage_repo).len(), commits);
    assert!(
        h.fake
            .file(h.org.storage_repo, "index/st/or/story_engine")
            .is_none()
    );
}

#[tokio::test]
async fn a_crate_file_that_unpacks_past_its_bound_is_refused() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    let mut krate = Crate::new("story_engine", "0.1.0", "acme/story-engine");
    // Compresses to tens of KiB, so its bound is the 16 MiB floor.
    krate.extra = "\0".repeat(17 << 20);
    let commits = h.fake.commits(h.org.storage_repo).len();
    let token = h.publish_token("acme/story-engine", repo, "release.yml", &krate);
    let response = h.publish(&krate, &token).await;
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["errors"][0]["code"], "publish::crate_file_invalid");
    let detail = body["errors"][0]["detail"].as_str().unwrap();
    assert!(detail.contains("unpacks to more than"), "{detail}");
    assert_eq!(h.fake.commits(h.org.storage_repo).len(), commits);
    assert!(
        h.fake
            .file(h.org.storage_repo, "index/st/or/story_engine")
            .is_none()
    );
}

#[tokio::test]
async fn yank_and_unyank_need_push() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    h.publish_from_ci(
        "acme/story-engine",
        repo,
        &Crate::new("story_engine", "0.1.0", "acme/story-engine"),
    )
    .await;
    let pusher = h.fake.add_user("alice", "ghu_", &[(repo, true)]);
    let reader = h.fake.add_user("bob", "ghu_", &[(repo, false)]);
    let outsider = h.fake.add_user("mallory", "ghu_", &[]);
    let yank = |token: String| {
        h.client
            .delete(h.url("/api/v1/crates/story_engine/0.1.0/yank"))
            .header("Authorization", token)
            .send()
    };
    assert_eq!(yank(outsider).await.unwrap().status(), 404);
    assert_eq!(yank(reader).await.unwrap().status(), 403);
    let response = yank(pusher.clone()).await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.json::<Value>().await.unwrap()["ok"], true);
    let index = h
        .fake
        .file(h.org.storage_repo, "index/st/or/story_engine")
        .unwrap();
    assert!(index.contains("\"yanked\":true"));
    assert!(
        h.fake
            .commits(h.org.storage_repo)
            .last()
            .unwrap()
            .message
            .contains("Yank story_engine 0.1.0")
    );

    let unyank = h
        .client
        .put(h.url("/api/v1/crates/story_engine/0.1.0/unyank"))
        .header("Authorization", &pusher)
        .send()
        .await
        .unwrap();
    assert_eq!(unyank.status(), 200);
    let index = h
        .fake
        .file(h.org.storage_repo, "index/st/or/story_engine")
        .unwrap();
    assert!(index.contains("\"yanked\":false"));

    let missing = h
        .client
        .delete(h.url("/api/v1/crates/story_engine/9.9.9/yank"))
        .header("Authorization", &pusher)
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);
}

#[tokio::test]
async fn sso_errors_are_explained() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    let token = h.fake.add_user("alice", "ghu_", &[(repo, false)]);
    h.fake.block_sso(&token);
    let response = h.get("/index/config.json", Some(&token)).await;
    assert_eq!(response.status(), 403);
    let detail = error_detail(response).await;
    assert!(detail.contains("single sign-on"), "{detail}");
    assert!(
        detail.contains("https://github.com/orgs/acme/sso"),
        "{detail}"
    );
}

#[tokio::test]
async fn a_repository_list_without_permissions_is_refused() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    let first = Crate::new("story_engine", "0.1.0", "acme/story-engine");
    h.publish_from_ci("acme/story-engine", repo, &first).await;
    h.fake.write_file(
        h.org.storage_repo,
        "owners/story_engine.toml",
        &format!(
            "repository_id = {repo}\nrepository = \"acme/story-engine\"\npublish_workflows = [\"release.yml\"]\nallow_manual_publish = true\n"
        ),
    );
    h.refresh().await;
    let pusher = h.fake.add_user("alice", "ghu_", &[(repo, true)]);
    let next = Crate::new("story_engine", "0.2.0", "acme/story-engine");

    h.fake.omit_repository_permissions(true);
    let read = h.get("/index/st/or/story_engine", Some(&pusher)).await;
    assert_eq!(read.status(), 502);
    assert_eq!(error_code(read).await, "github::request_failed");
    let publish = h.publish(&next, &pusher).await;
    assert_eq!(publish.status(), 502);
    assert_eq!(error_code(publish).await, "github::request_failed");

    // The refusal is not kept as the token's answer: once GitHub names permissions again, the same token works.
    h.fake.omit_repository_permissions(false);
    assert_eq!(
        h.get("/index/st/or/story_engine", Some(&pusher))
            .await
            .status(),
        200
    );
    assert_eq!(h.publish(&next, &pusher).await.status(), 200);
}

#[tokio::test]
async fn ci_reads_with_an_exchanged_token() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    let consumer = h.repo("website");
    h.publish_from_ci(
        "acme/story-engine",
        repo,
        &Crate::new("story_engine", "0.1.0", "acme/story-engine"),
    )
    .await;

    let claims = h
        .fake
        .actions_claims(&h.org, "acme/website", consumer, "ci.yml");
    let oidc = h.fake.oidc_token(&audience::read(&h.base()), &claims);

    // OIDC tokens are for publishing and exchange only.
    assert_eq!(
        h.get("/index/st/or/story_engine", Some(&oidc))
            .await
            .status(),
        401
    );

    let response = h
        .client
        .post(h.url("/api/v1/oidc/exchange"))
        .header("Authorization", format!("Bearer {oidc}"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    let token = body["token"].as_str().unwrap().to_owned();
    assert!(token.starts_with("pcr_"));

    assert_eq!(
        h.get("/index/config.json", Some(&token)).await.status(),
        200
    );
    assert_eq!(
        h.get("/index/st/or/story_engine", Some(&token))
            .await
            .status(),
        200
    );
    let download = h
        .get("/api/v1/crates/story_engine/0.1.0/download", Some(&token))
        .await;
    assert_eq!(download.status(), 302);

    // Read-only: it cannot publish or yank.
    let next = Crate::new("story_engine", "0.2.0", "acme/story-engine");
    assert_eq!(h.publish(&next, &token).await.status(), 403);

    // A token with the wrong audience is refused.
    let wrong = h.fake.oidc_token("https://elsewhere.example", &claims);
    let response = h
        .client
        .post(h.url("/api/v1/oidc/exchange"))
        .header("Authorization", wrong)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
}

/// Exchanges an Actions OIDC token with these claims for a registry token.
async fn exchange(h: &Harness, claims: &Value) -> reqwest::Response {
    let oidc = h.fake.oidc_token(&audience::read(&h.base()), claims);
    h.client
        .post(h.url("/api/v1/oidc/exchange"))
        .header("Authorization", format!("Bearer {oidc}"))
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn oidc_exchange_refuses_pull_request_target() {
    let h = Harness::start().await;
    let consumer = h.repo("website");
    let mut claims = h
        .fake
        .actions_claims(&h.org, "acme/website", consumer, "ci.yml");
    claims["event_name"] = "pull_request_target".into();
    let response = exchange(&h, &claims).await;
    assert_eq!(response.status(), 403);
    let detail = error_detail(response).await;
    assert!(detail.contains("pull_request_target"), "{detail}");

    claims["event_name"] = "pull_request".into();
    assert_eq!(exchange(&h, &claims).await.status(), 200);
}

/// story_engine 0.1.0, published from the repository that owns it, and another repository: (owning, other).
async fn owning_and_other(h: &Harness) -> (u64, u64) {
    let owning = h.repo("story-engine");
    let other = h.repo("website");
    h.publish_from_ci(
        "acme/story-engine",
        owning,
        &Crate::new("story_engine", "0.1.0", "acme/story-engine"),
    )
    .await;
    (owning, other)
}

/// A person with `role` on a repository, or none, as a workflow run's actor: login and user ID.
fn actor(h: &Harness, login: &str, role: Option<(u64, &str)>) -> (String, u64) {
    let token = h.fake.add_user(login, "ghu_", &[]);
    if let Some((repo, role)) = role {
        h.fake.set_repo_role(&token, repo, role);
    }
    (login.to_owned(), h.fake.user_id(&token))
}

/// The registry token a workflow in `repository`, run by `actor`, exchanges its OIDC token for.
async fn ci_token(
    h: &Harness,
    repository: &str,
    repository_id: u64,
    (login, id): &(String, u64),
) -> String {
    let claims = FakeGitHub::actions_claims_for(
        &h.org,
        repository,
        repository_id,
        "ci.yml",
        (login, *id),
        "push",
    );
    let response = exchange(h, &claims).await;
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    body["token"].as_str().unwrap().to_owned()
}

/// The statuses of reading story_engine's index file and downloading 0.1.0.
async fn reads(h: &Harness, token: &str) -> (u16, u16) {
    let index = h.get("/index/st/or/story_engine", Some(token)).await;
    let download = h
        .get("/api/v1/crates/story_engine/0.1.0/download", Some(token))
        .await;
    (index.status().as_u16(), download.status().as_u16())
}

fn permission_lookups(h: &Harness) -> usize {
    h.fake
        .calls()
        .iter()
        .filter(|c| c.contains("/collaborators/"))
        .count()
}

#[tokio::test]
async fn ci_same_access_reads_crates_its_actor_can_read() {
    let h = Harness::start().await;
    let (owning, other) = owning_and_other(&h).await;
    for (login, role) in [
        ("reader", "read"),
        ("triager", "triage"),
        ("admin", "admin"),
    ] {
        let actor = actor(&h, login, Some((owning, role)));
        let token = ci_token(&h, "acme/website", other, &actor).await;
        assert_eq!(reads(&h, &token).await, (200, 302), "{role}");
    }
}

#[tokio::test]
async fn ci_same_access_refuses_crates_its_actor_cannot_read() {
    let h = Harness::start().await;
    let (_, other) = owning_and_other(&h).await;
    let actor = actor(&h, "outsider", Some((other, "write")));
    let token = ci_token(&h, "acme/website", other, &actor).await;
    assert_eq!(reads(&h, &token).await, (404, 404));
}

#[tokio::test]
async fn ci_reads_its_own_repositorys_crates() {
    let h = Harness::start().await;
    let (owning, _) = owning_and_other(&h).await;
    let actor = actor(&h, "bot-like", None);
    let token = ci_token(&h, "acme/story-engine", owning, &actor).await;
    h.fake.clear_calls();
    assert_eq!(reads(&h, &token).await, (200, 302));
    assert_eq!(permission_lookups(&h), 0);
}

#[tokio::test]
async fn ci_organisation_reads_every_crate() {
    let h = Harness::start().await;
    let (_, other) = owning_and_other(&h).await;
    h.fake.write_file(
        h.org.storage_repo,
        "privatecrates.toml",
        "slug = \"acme\"\nci_read = \"organisation\"\n",
    );
    h.state.discover().await.unwrap();
    let actor = actor(&h, "outsider", None);
    let token = ci_token(&h, "acme/website", other, &actor).await;
    assert_eq!(reads(&h, &token).await, (200, 302));
}

#[tokio::test]
async fn registry_token_without_actor_reads_nothing_under_same_access() {
    let h = Harness::start().await;
    let (owning, other) = owning_and_other(&h).await;
    // Its actor could read the crate, but a token issued before tokens carried the actor does not say who that is.
    let reader = actor(&h, "reader", Some((owning, "read")));
    assert_eq!(
        reads(&h, &ci_token(&h, "acme/website", other, &reader).await).await,
        (200, 302)
    );
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let claims = json!({
        "iss": h.state.config.apex_url(),
        "aud": "acme",
        "sub": other.to_string(),
        "org_id": h.org.id,
        "scope": "read",
        "iat": now,
        "exp": now + 600,
    });
    let jwt = jsonwebtoken::encode(
        &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256),
        &claims,
        &jsonwebtoken::EncodingKey::from_secret(REGISTRY_TOKEN_SECRET).unwrap(),
    )
    .unwrap();
    assert_eq!(reads(&h, &format!("pcr_{jwt}")).await, (404, 404));
}

#[tokio::test]
async fn workflow_publish_refuses_a_dependency_its_actor_cannot_read() {
    let h = Harness::start().await;
    let (owning, other) = owning_and_other(&h).await;
    let krate =
        Crate::new("website", "0.1.0", "acme/website").dep(&h, "story_engine", "^0.1", None);
    let publish = async |krate: &Crate, (login, id): (&str, u64)| {
        let claims = FakeGitHub::actions_claims_for(
            &h.org,
            "acme/website",
            other,
            "release.yml",
            (login, id),
            "push",
        );
        let token = h.fake.oidc_token(
            &audience::publish(&h.base(), &krate.name, &krate.version, &krate.cksum()),
            &claims,
        );
        h.publish(krate, &token).await
    };

    let outsider = h.fake.add_user("outsider", "ghu_", &[(other, true)]);
    let unreadable = publish(&krate, ("outsider", h.fake.user_id(&outsider))).await;
    assert_eq!(unreadable.status(), 400);
    let unreadable: Value = unreadable.json().await.unwrap();
    assert_eq!(
        unreadable["errors"][0]["code"],
        "publish::workflow_dependency_not_found"
    );
    // A crate that does not exist gets the same answer, so the refusal never says which it is.
    let absent =
        Crate::new("website", "0.1.0", "acme/website").dep(&h, "no_such_crate", "^0.1", None);
    let absent = publish(&absent, ("outsider", h.fake.user_id(&outsider))).await;
    assert_eq!(absent.status(), 400);
    let absent: Value = absent.json().await.unwrap();
    assert_eq!(
        absent,
        serde_json::from_str::<Value>(
            &unreadable
                .to_string()
                .replace("story_engine", "no_such_crate")
        )
        .unwrap()
    );

    let reader = h.fake.add_user("reader", "ghu_", &[(other, true)]);
    h.fake.set_repo_role(&reader, owning, "read");
    assert_eq!(
        publish(&krate, ("reader", h.fake.user_id(&reader)))
            .await
            .status(),
        200
    );
}

/// Under `ci_read = "organisation"` a workflow reads every crate, so a missing dependency is only missing.
#[tokio::test]
async fn organisation_workflow_publish_of_a_missing_dependency_is_dependency_not_found() {
    let h = Harness::start().await;
    let (_, other) = owning_and_other(&h).await;
    h.fake.write_file(
        h.org.storage_repo,
        "privatecrates.toml",
        "slug = \"acme\"\nci_read = \"organisation\"\n",
    );
    h.state.discover().await.unwrap();
    let outsider = h.fake.add_user("outsider", "ghu_", &[(other, true)]);
    let krate =
        Crate::new("website", "0.1.0", "acme/website").dep(&h, "no_such_crate", "^0.1", None);
    let claims = FakeGitHub::actions_claims_for(
        &h.org,
        "acme/website",
        other,
        "release.yml",
        ("outsider", h.fake.user_id(&outsider)),
        "push",
    );
    let token = h.fake.oidc_token(
        &audience::publish(&h.base(), &krate.name, &krate.version, &krate.cksum()),
        &claims,
    );
    let response = h.publish(&krate, &token).await;
    assert_eq!(response.status(), 400);
    assert_eq!(error_code(response).await, "publish::dependency_not_found");
}

/// A bot holds no repository role, so under same-access a run it starts reads only its own repository's crates.
#[tokio::test]
async fn a_bot_started_run_reads_only_its_own_repositorys_crates() {
    let h = Harness::start().await;
    let (owning, other) = owning_and_other(&h).await;
    let bot = ("renovate[bot]".to_owned(), 29139614);
    let elsewhere = ci_token(&h, "acme/website", other, &bot).await;
    assert_eq!(reads(&h, &elsewhere).await, (404, 404));
    let own = ci_token(&h, "acme/story-engine", owning, &bot).await;
    assert_eq!(reads(&h, &own).await, (200, 302));
}

/// A bot listed in `publish_bots` publishes, but not with a dependency from a repository it cannot read.
#[tokio::test]
async fn a_listed_bots_publish_refuses_a_dependency_from_another_repository() {
    let h = Harness::start().await;
    let (_, other) = owning_and_other(&h).await;
    h.publish_from_ci(
        "acme/website",
        other,
        &Crate::new("website", "0.1.0", "acme/website"),
    )
    .await;
    h.fake.write_file(
        h.org.storage_repo,
        "owners/website.toml",
        &format!(
            "repository_id = {other}\nrepository = \"acme/website\"\npublish_workflows = [\"release.yml\"]\n\
             publish_bots = [{{ login = \"release-please[bot]\", id = 7 }}]\n"
        ),
    );
    h.refresh().await;
    let bot = ("release-please[bot]", 7);
    let publish = async |krate: &Crate| {
        let claims = FakeGitHub::actions_claims_for(
            &h.org,
            "acme/website",
            other,
            "release.yml",
            bot,
            "push",
        );
        let token = h.fake.oidc_token(
            &audience::publish(&h.base(), &krate.name, &krate.version, &krate.cksum()),
            &claims,
        );
        h.publish(krate, &token).await
    };

    let dependent =
        Crate::new("website", "0.2.0", "acme/website").dep(&h, "story_engine", "^0.1", None);
    let response = publish(&dependent).await;
    assert_eq!(response.status(), 400);
    assert_eq!(
        error_code(response).await,
        "publish::workflow_dependency_not_found"
    );
    let alone = Crate::new("website", "0.2.0", "acme/website");
    assert_eq!(publish(&alone).await.status(), 200);
}

/// A workflow's reads ask GitHub about its actor once per repository and cache period, not once per request.
#[tokio::test]
async fn ci_same_access_asks_about_an_actor_once() {
    let h = Harness::start().await;
    let (owning, other) = owning_and_other(&h).await;
    let actor = actor(&h, "reader", Some((owning, "read")));
    let token = ci_token(&h, "acme/website", other, &actor).await;
    h.fake.clear_calls();
    assert_eq!(reads(&h, &token).await, (200, 302));
    assert_eq!(permission_lookups(&h), 1);
    let again = ci_token(&h, "acme/website", other, &actor).await;
    assert_eq!(reads(&h, &again).await, (200, 302));
    assert_eq!(reads(&h, &token).await, (200, 302));
    assert_eq!(permission_lookups(&h), 1);
}

/// A workflow's search asks GitHub about its actor once per owning repository and cache period, not per crate or
/// per search.
#[tokio::test]
async fn ci_search_asks_about_an_actor_once_per_repository() {
    let h = Harness::start().await;
    let calling = h.repo("website");
    let reader = h.fake.add_user("reader", "ghu_", &[]);
    let owned = [
        ("story-engine", "story_engine"),
        ("story-maps", "story_maps"),
        ("story-tools", "story_tools"),
    ];
    for (repository, name) in owned {
        let full = format!("acme/{repository}");
        let id = h.repo(repository);
        h.publish_from_ci(&full, id, &Crate::new(name, "0.1.0", &full))
            .await;
        h.fake.set_repo_role(&reader, id, "read");
    }
    let actor = ("reader".to_owned(), h.fake.user_id(&reader));
    let token = ci_token(&h, "acme/website", calling, &actor).await;
    let search = async || {
        let response = h
            .get("/api/v1/crates?q=story&per_page=10", Some(&token))
            .await;
        assert_eq!(response.status(), 200);
        let body: Value = response.json().await.unwrap();
        let names: Vec<String> = body["crates"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap().to_owned())
            .collect();
        for (_, name) in owned {
            assert!(names.iter().any(|n| n == name), "{name} in {names:?}");
        }
    };
    h.fake.clear_calls();
    search().await;
    assert_eq!(permission_lookups(&h), 3);
    search().await;
    assert_eq!(permission_lookups(&h), 3);
}

#[tokio::test]
async fn other_github_tokens_are_checked_per_repository() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    h.publish_from_ci(
        "acme/story-engine",
        repo,
        &Crate::new("story_engine", "0.1.0", "acme/story-engine"),
    )
    .await;
    let oauth = h.fake.add_user("alice", "gho_", &[(repo, false)]);
    assert_eq!(
        h.get("/index/config.json", Some(&oauth)).await.status(),
        200
    );
    assert_eq!(
        h.get("/index/st/or/story_engine", Some(&oauth))
            .await
            .status(),
        200
    );
    let other = h.fake.add_user("bob", "gho_", &[]);
    assert_eq!(
        h.get("/index/st/or/story_engine", Some(&other))
            .await
            .status(),
        404
    );
    assert_eq!(
        h.get("/index/st/or/story_engine", Some("ghp_bogus"))
            .await
            .status(),
        401
    );
}

#[tokio::test]
async fn who_counts_as_a_registry_user() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    h.publish_from_ci(
        "acme/story-engine",
        repo,
        &Crate::new("story_engine", "0.1.0", "acme/story-engine"),
    )
    .await;
    let no_crate = h.repo("new-service");
    let storage = h.org.storage_repo;
    // (prefix, repositories it reads, config.json's status). An App user lists what the reader App sees, so any
    // repository there but the storage repository counts; another GitHub token counts only by a crate's owning
    // repository, so it cannot make the first publish from a repository that owns none.
    let cases = [
        ("ghp_", vec![], 403),
        ("ghp_", vec![(storage, false)], 403),
        ("ghp_", vec![(no_crate, true)], 403),
        ("ghp_", vec![(repo, false)], 200),
        ("ghu_", vec![(storage, false)], 403),
        ("ghu_", vec![(no_crate, false)], 200),
        ("ghu_", vec![(storage, true), (repo, false)], 200),
    ];
    for (i, (prefix, reads, want)) in cases.into_iter().enumerate() {
        let token = h.fake.add_user(&format!("user{i}"), prefix, &reads);
        let status = h.get("/index/config.json", Some(&token)).await.status();
        assert_eq!(status, want, "case {i}: {prefix} reading {reads:?}");
    }
}

#[tokio::test]
async fn concurrent_publishes_of_different_crates() {
    let h = Harness::start().await;
    let a = h.repo("a-crate");
    let b = h.repo("b-crate");
    let ka = Crate::new("a_crate", "1.0.0", "acme/a-crate");
    let kb = Crate::new("b_crate", "1.0.0", "acme/b-crate");
    let ta = h.publish_token("acme/a-crate", a, "release.yml", &ka);
    let tb = h.publish_token("acme/b-crate", b, "release.yml", &kb);
    let (ra, rb) = tokio::join!(h.publish(&ka, &ta), h.publish(&kb, &tb));
    assert_eq!(ra.status(), 200);
    assert_eq!(rb.status(), 200);
    assert!(
        h.fake
            .file(h.org.storage_repo, "index/a_/cr/a_crate")
            .is_some()
    );
    assert!(
        h.fake
            .file(h.org.storage_repo, "index/b_/cr/b_crate")
            .is_some()
    );
}

#[tokio::test]
async fn a_publish_records_the_index_blob_it_commits() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    h.publish_from_ci(
        "acme/story-engine",
        repo,
        &Crate::new("story_engine", "0.1.0", "acme/story-engine"),
    )
    .await;
    let commit = h.fake.commits(h.org.storage_repo).pop().unwrap();
    assert_eq!(commit.path, "index/st/or/story_engine");
    let recorded = h
        .state
        .terms
        .records()
        .index_head(h.org.storage_repo, &commit.path)
        .await
        .unwrap();
    let committed = IndexHead {
        blob: Some(IndexBlob {
            sha: commit.blob,
            source: IndexBlobSource::Written,
        }),
        pending_sha: None,
    };
    assert_eq!(recorded, Some(committed));
}

#[tokio::test]
async fn an_index_edited_outside_the_registry_is_neither_published_to_nor_yanked() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    h.publish_from_ci(
        "acme/story-engine",
        repo,
        &Crate::new("story_engine", "0.1.0", "acme/story-engine"),
    )
    .await;
    // Someone else's commit changes the file behind the server's back.
    let current = h
        .fake
        .file(h.org.storage_repo, "index/st/or/story_engine")
        .unwrap();
    h.fake.write_file(
        h.org.storage_repo,
        "index/st/or/story_engine",
        &current.replace("\"yanked\":false", "\"yanked\":true"),
    );
    let commits = h.fake.commits(h.org.storage_repo).len();

    // The publish finds the change when its commit conflicts.
    let krate = Crate::new("story_engine", "0.2.0", "acme/story-engine");
    let token = h.publish_token("acme/story-engine", repo, "release.yml", &krate);
    let refused = h.publish(&krate, &token).await;
    assert_eq!(refused.status(), 409);
    assert_eq!(error_code(refused).await, "registry::index_not_trusted");
    let pusher = h.fake.add_user("alice", "ghu_", &[(repo, true)]);
    let yank = h
        .client
        .delete(h.url("/api/v1/crates/story_engine/0.1.0/yank"))
        .header("Authorization", &pusher)
        .send()
        .await
        .unwrap();
    assert_eq!(yank.status(), 409);
    assert_eq!(error_code(yank).await, "registry::index_not_trusted");
    assert_eq!(h.fake.commits(h.org.storage_repo).len(), commits);
}

#[tokio::test]
async fn the_login_page_guides_a_developer_joining_the_team() {
    let h = Harness::start().await;
    let root = h.client.get(h.url("/")).send().await.unwrap();
    // The registry's address opens its page for developers.
    assert_eq!(root.status(), 307);
    assert_eq!(root.headers()["location"], "/login");
    let response = h.get("/login", None).await;
    assert_eq!(response.status(), 200);
    let csp = response.headers()["content-security-policy"]
        .to_str()
        .unwrap()
        .to_owned();
    assert!(
        csp.contains("default-src 'none'") && csp.contains("frame-ancestors 'none'"),
        "{csp}"
    );
    assert_eq!(response.headers()["x-frame-options"], "DENY");
    let page = response.text().await.unwrap();
    for expected in [
        "cargo binstall cargo-credential-privatecrates",
        "cargo install cargo-credential-privatecrates --locked",
        &format!(
            "uses: instantstartup/privatecrates.dev/actions/install@{}",
            privatecrates_common::install::INSTALL_ACTION_SHA
        ),
        &format!("uses: {}\n", privatecrates_common::install::CHECKOUT_ACTION),
        "id=\"ci\"",
        "cargo login --registry acme",
        "id=\"editors\"",
        "id=\"troubleshooting\"",
        "id=\"publish\"",
        &format!("sparse+{}/index/", h.base()),
    ] {
        assert!(page.contains(expected), "missing {expected}");
    }
    assert!(!page.contains("actions/checkout@v"));
}

/// An upload is unpacked only for a caller allowed to publish it, so an anonymous one cannot make the server
/// decompress anything (a gzip bomb would otherwise tie it up).
#[tokio::test]
async fn uploads_are_unpacked_only_once_the_publisher_is_authorised() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    let garbage = Crate::new("story_engine", "0.1.0", "acme/story-engine").corrupt();

    for token in ["ghu_made_up", "github_pat_made_up", "pcr_made_up"] {
        let response = h.publish(&garbage, token).await;
        let status = response.status();
        let body = response.text().await.unwrap();
        assert!(!body.contains("crate_file"), "{token}: {status} {body}");
        assert!(status.is_client_error(), "{token}: {status}");
    }

    // Allowed to publish: now it is unpacked, and refused.
    let token = h.publish_token("acme/story-engine", repo, "release.yml", &garbage);
    let response = h.publish(&garbage, &token).await;
    assert_eq!(response.status(), 400);
    assert!(
        response
            .text()
            .await
            .unwrap()
            .contains("publish::crate_file_invalid"),
    );
}
