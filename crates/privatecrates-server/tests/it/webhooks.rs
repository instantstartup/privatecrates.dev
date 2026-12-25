//! GitHub webhooks (SPEC §7): verification, and their effect on tenants, permission caches and storage snapshots.

use crate::common::{
    Crate, DiscoverAll, Harness, READER_WEBHOOK_SECRET, STORAGE_WEBHOOK_SECRET, error_code,
};
use serde_json::{Value, json};

/// Delivers a webhook from the reader App, which sends most events.
async fn webhook(h: &Harness, event: &str, delivery: &str, payload: &Value) -> reqwest::Response {
    h.github_webhook(READER_WEBHOOK_SECRET, event, delivery, payload)
        .await
}

#[tokio::test]
async fn refused_deliveries_are_counted_in_the_status() {
    let h = Harness::start().await;
    let webhooks = || async {
        let status: Value = h
            .client
            .get(h.apex("/api/status"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        status["webhooks"].clone()
    };
    let zen = json!({ "zen": "Approachable is better than simple." });

    let accepted = webhook(&h, "ping", "d-1", &zen).await;
    assert_eq!(accepted.status(), 204);
    assert_eq!(
        webhooks().await,
        json!({ "refused_since_start": 0, "last_refused_at": null })
    );

    let wrong_secret = h
        .github_webhook(b"another App's secret", "ping", "d-2", &zen)
        .await;
    assert_eq!(error_code(wrong_secret).await, "webhook::signature_invalid");
    let unsigned = h
        .client
        .post(h.apex("/webhooks/github"))
        .header("X-GitHub-Event", "ping")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(error_code(unsigned).await, "webhook::signature_invalid");
    // Signed, but not a payload: refused once `handle` reads it.
    let unreadable = webhook(&h, "installation", "d-4", &json!("not a payload")).await;
    assert_eq!(error_code(unreadable).await, "webhook::payload_invalid");
    let refused = webhooks().await;
    assert_eq!(refused["refused_since_start"], 3, "{refused}");
    assert!(
        refused["last_refused_at"].as_str().unwrap().ends_with('Z'),
        "{refused}"
    );

    // Any of WEBHOOK_SECRET's values verifies a delivery.
    let storage = h
        .github_webhook(STORAGE_WEBHOOK_SECRET, "ping", "d-3", &zen)
        .await;
    assert_eq!(storage.status(), 204);
    assert_eq!(webhooks().await["refused_since_start"], 3);
}

/// A crate published from `acme/story-engine`, and the index path to read it at.
async fn published(h: &Harness) -> (u64, &'static str) {
    let repo = h.repo("story-engine");
    h.publish_from_ci(
        "acme/story-engine",
        repo,
        &Crate::new("story_engine", "0.1.0", "acme/story-engine"),
    )
    .await;
    (repo, "/index/st/or/story_engine")
}

#[tokio::test]
async fn deliveries_must_be_signed() {
    let h = Harness::start().await;
    let url = format!("http://localhost:{}/webhooks/github", h.port);
    let unsigned = h
        .client
        .post(&url)
        .header("X-GitHub-Event", "ping")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(unsigned.status(), 401);
    let forged = h
        .client
        .post(&url)
        .header("X-GitHub-Event", "ping")
        .header("X-Hub-Signature-256", format!("sha256={}", "00".repeat(32)))
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(forged.status(), 401);
    let zen = json!({ "zen": "Design for failure." });
    let other_secret = h
        .github_webhook(b"another App's secret", "ping", "d-1", &zen)
        .await;
    assert_eq!(other_secret.status(), 401);

    // Each App signs with its own secret. Events we do not use are accepted and ignored.
    let reader = h
        .github_webhook(READER_WEBHOOK_SECRET, "ping", "d-2", &zen)
        .await;
    assert_eq!(reader.status(), 204);
    let storage = h
        .github_webhook(STORAGE_WEBHOOK_SECRET, "ping", "d-3", &zen)
        .await;
    assert_eq!(storage.status(), 204);
}

#[tokio::test]
async fn removing_a_member_cuts_off_access_at_once() {
    let h = Harness::start().await;
    let (repo, path) = published(&h).await;
    let alice = h.fake.add_user("alice", "ghu_", &[(repo, false)]);
    assert_eq!(h.get(path, Some(&alice)).await.status(), 200);

    // GitHub removes her; the cached repository set still lets her read until a webhook says so.
    h.fake.set_user_repos(&alice, &[]);
    assert_eq!(h.get(path, Some(&alice)).await.status(), 200);
    let removed = json!({
        "action": "member_removed",
        "membership": { "user": { "id": h.fake.user_id(&alice), "login": "alice" }, "role": "member" },
        "installation": { "id": h.org.reader_installation },
    });
    assert_eq!(
        webhook(&h, "organization", "d-1", &removed).await.status(),
        204
    );
    assert_eq!(h.get(path, Some(&alice)).await.status(), 404);

    // A redelivery is ignored: the set cached since is not dropped again.
    h.fake.set_user_repos(&alice, &[(repo, false)]);
    assert_eq!(
        webhook(&h, "organization", "d-1", &removed).await.status(),
        204
    );
    assert_eq!(h.get(path, Some(&alice)).await.status(), 404);

    // Adding her to a team with access is a new delivery.
    let added = json!({
        "action": "added",
        "member": { "id": h.fake.user_id(&alice), "login": "alice" },
        "installation": { "id": h.org.reader_installation },
    });
    assert_eq!(webhook(&h, "membership", "d-2", &added).await.status(), 204);
    assert_eq!(h.get(path, Some(&alice)).await.status(), 200);
}

#[tokio::test]
async fn revoking_the_app_drops_the_users_sets_everywhere() {
    let h = Harness::start().await;
    let (repo, path) = published(&h).await;
    let alice = h.fake.add_user("alice", "ghu_", &[(repo, false)]);
    let bob = h.fake.add_user("bob", "ghu_", &[(repo, false)]);
    assert_eq!(h.get(path, Some(&alice)).await.status(), 200);
    assert_eq!(h.get(path, Some(&bob)).await.status(), 200);
    h.fake.set_user_repos(&alice, &[]);
    h.fake.set_user_repos(&bob, &[]);

    // The event has no installation: it is about the App as a whole.
    let revoked = json!({ "action": "revoked", "sender": { "id": h.fake.user_id(&alice) } });
    assert_eq!(
        webhook(&h, "github_app_authorization", "d-1", &revoked)
            .await
            .status(),
        204
    );
    assert_eq!(h.get(path, Some(&alice)).await.status(), 404);
    // Only that user's sets were dropped.
    assert_eq!(h.get(path, Some(&bob)).await.status(), 200);
}

#[tokio::test]
async fn team_and_repository_changes_drop_the_tenants_sets() {
    let h = Harness::start().await;
    let (repo, path) = published(&h).await;
    let alice = h.fake.add_user("alice", "ghu_", &[(repo, false)]);
    let pat = h.fake.add_user("bob", "gho_", &[(repo, false)]);
    assert_eq!(h.get(path, Some(&alice)).await.status(), 200);
    assert_eq!(h.get(path, Some(&pat)).await.status(), 200);
    h.fake.set_user_repos(&alice, &[]);
    h.fake.set_user_repos(&pat, &[]);

    let team = json!({
        "action": "removed_from_repository",
        "team": { "id": 5, "slug": "writers" },
        "repository": { "id": repo },
        "installation": { "id": h.org.reader_installation },
    });
    assert_eq!(webhook(&h, "team", "d-1", &team).await.status(), 204);
    assert_eq!(h.get(path, Some(&alice)).await.status(), 404);
    assert_eq!(h.get(path, Some(&pat)).await.status(), 404);

    h.fake.set_user_repos(&alice, &[(repo, false)]);
    let renamed = json!({
        "action": "renamed",
        "repository": { "id": repo, "full_name": "acme/tale-engine" },
        "installation": { "id": h.org.reader_installation },
    });
    assert_eq!(
        webhook(&h, "repository", "d-2", &renamed).await.status(),
        204
    );
    assert_eq!(h.get(path, Some(&alice)).await.status(), 200);
    // Owners files are not rewritten on a rename: the repository ID is what counts.
    let owner = h
        .fake
        .file(h.org.storage_repo, "owners/story_engine.toml")
        .unwrap();
    assert!(
        owner.contains("repository = \"acme/story-engine\""),
        "{owner}"
    );
}

#[tokio::test]
async fn a_deleted_owning_repository_leaves_the_crate_to_organisation_owners() {
    let h = Harness::start().await;
    let (repo, path) = published(&h).await;
    let reader = h.fake.add_user("alice", "ghu_", &[(repo, false)]);
    let owner = h
        .fake
        .add_user("olivia", "ghu_", &[(h.repo("other"), true)]);
    h.fake.add_member(&owner, &h.org, "admin");
    let member = h
        .fake
        .add_user("mallory", "ghu_", &[(h.repo("another"), true)]);
    assert_eq!(h.get(path, Some(&reader)).await.status(), 200);
    // While the repository exists, owning the organisation is not enough without access to it.
    assert_eq!(h.get(path, Some(&owner)).await.status(), 404);

    h.fake.delete_repo(repo);
    let deleted = json!({
        "action": "deleted",
        "repository": { "id": repo, "full_name": "acme/story-engine" },
        "installation": { "id": h.org.reader_installation },
    });
    assert_eq!(
        webhook(&h, "repository", "d-1", &deleted).await.status(),
        204
    );
    assert_eq!(h.get(path, Some(&reader)).await.status(), 404);
    assert_eq!(h.get(path, Some(&member)).await.status(), 404);
    assert_eq!(h.get(path, Some(&owner)).await.status(), 200);
    assert_eq!(
        h.get("/api/v1/crates/story_engine/0.1.0/download", Some(&owner))
            .await
            .status(),
        302
    );
}

#[tokio::test]
async fn a_repository_moved_out_of_the_organisation_counts_as_deleted() {
    let h = Harness::start().await;
    let (repo, path) = published(&h).await;
    h.fake.write_file(
        h.org.storage_repo,
        "owners/story_engine.toml",
        &format!(
            "repository_id = {repo}\nrepository = \"acme/story-engine\"\npublish_workflows = [\"release.yml\"]\nallow_manual_publish = true\n"
        ),
    );
    // A second crate, owned by a repository that stays, keeps its people's registry access: what refuses
    // them below is the moved repository's own rule.
    let other = h.repo("other");
    h.fake.write_file(
        h.org.storage_repo,
        "owners/other_crate.toml",
        &format!("repository_id = {other}\nrepository = \"acme/other\"\n"),
    );
    h.refresh().await;
    // The same person with each kind of token: both can push to the repository wherever it is.
    let pat = h
        .fake
        .add_user("dana", "ghp_", &[(repo, true), (other, true)]);
    let app_user = h
        .fake
        .add_user("dana", "ghu_", &[(repo, true), (other, true)]);
    // An organisation owner who can push to the repository too, wherever it is.
    let owner = h.fake.add_user("olivia", "ghp_", &[(repo, true)]);
    h.fake.add_member(&owner, &h.org, "admin");
    let callers = [
        ("another GitHub token", &pat),
        ("an App user token", &app_user),
    ];
    for (kind, token) in callers {
        assert_eq!(h.get(path, Some(token)).await.status(), 200, "{kind}");
    }

    let elsewhere = h.fake.add_org("elsewhere", "elsewhere");
    h.fake.transfer_repo(repo, &elsewhere);
    let transferred = json!({
        "action": "transferred",
        "repository": { "id": repo, "full_name": "elsewhere/story-engine" },
        "installation": { "id": h.org.reader_installation },
    });
    assert_eq!(
        webhook(&h, "repository", "d-1", &transferred)
            .await
            .status(),
        204
    );

    let next = Crate::new("story_engine", "0.2.0", "acme/story-engine");
    let yank = |token: &str| {
        h.client
            .delete(h.url("/api/v1/crates/story_engine/0.1.0/yank"))
            .header("Authorization", token)
            .send()
    };
    for (kind, token) in callers {
        assert_eq!(h.get(path, Some(token)).await.status(), 404, "{kind}");
        assert_eq!(
            h.get("/api/v1/crates/story_engine/0.1.0/download", Some(token))
                .await
                .status(),
            404,
            "{kind}"
        );
        assert_eq!(yank(token).await.unwrap().status(), 404, "{kind}");
        assert_eq!(h.publish(&next, token).await.status(), 404, "{kind}");
    }
    // The owner still reads the crate, but nobody pushes to a repository that does not count.
    assert_eq!(yank(&owner).await.unwrap().status(), 403);
    assert_eq!(h.publish(&next, &owner).await.status(), 403);
    let index = h
        .fake
        .file(h.org.storage_repo, "index/st/or/story_engine")
        .unwrap();
    assert!(!index.contains("\"yanked\":true"), "{index}");
    assert!(!index.contains("0.2.0"), "{index}");

    assert_eq!(h.get(path, Some(&owner)).await.status(), 200);
    // The reader installation's repositories are listed once per cache period, not once per request.
    h.fake.clear_calls();
    assert_eq!(h.get(path, Some(&owner)).await.status(), 200);
    let calls = h.fake.calls();
    assert!(
        !calls
            .iter()
            .any(|c| c.contains("/installation/repositories")),
        "{calls:?}"
    );
}

/// Delivers a push to a branch of the storage repository.
async fn push(h: &Harness, delivery: &str, branch: &str) -> reqwest::StatusCode {
    push_changing(h, delivery, branch, &[]).await
}

/// Delivers a push to a branch of the storage repository, of one commit modifying `paths`.
async fn push_changing(
    h: &Harness,
    delivery: &str,
    branch: &str,
    paths: &[&str],
) -> reqwest::StatusCode {
    let payload = json!({
        "ref": format!("refs/heads/{branch}"),
        "repository": {
            "id": h.org.storage_repo,
            "full_name": "acme/crates-store",
            "default_branch": "main",
        },
        "installation": { "id": h.org.storage_installation },
        "commits": [{ "added": [], "modified": paths, "removed": [] }],
    });
    h.github_webhook(STORAGE_WEBHOOK_SECRET, "push", delivery, &payload)
        .await
        .status()
}

#[tokio::test]
async fn a_push_to_the_storage_repository_reloads_it() {
    let h = Harness::start().await;
    let (repo, path) = published(&h).await;
    let alice = h.fake.add_user("alice", "ghu_", &[(repo, false)]);
    let index = h.get(path, Some(&alice)).await.text().await.unwrap();
    assert!(index.contains("\"yanked\":false"));

    // A commit changes the index file, which the registry then refuses to serve as it is not the registry's write.
    let edited = index.replace("\"yanked\":false", "\"yanked\":true");
    h.fake.commit_as_storage_app(
        h.org.storage_repo,
        "index/st/or/story_engine",
        &edited,
        "Yank story_engine 0.1.0",
    );
    assert_eq!(h.get(path, Some(&alice)).await.text().await.unwrap(), index);
    // Other branches do not matter.
    assert_eq!(push(&h, "d-1", "draft").await, 204);
    assert_eq!(h.get(path, Some(&alice)).await.text().await.unwrap(), index);
    assert_eq!(push(&h, "d-2", "main").await, 204);
    assert_eq!(h.get(path, Some(&alice)).await.status(), 409);

    // A changed slug takes effect at once, with the index file restored.
    h.fake
        .write_file(h.org.storage_repo, "index/st/or/story_engine", &index);
    h.fake.write_file(
        h.org.storage_repo,
        "privatecrates.toml",
        "slug = \"other\"\n",
    );
    assert_eq!(push(&h, "d-3", "main").await, 204);
    assert_eq!(h.get(path, Some(&alice)).await.status(), 404);
    let moved = h
        .client
        .get(format!("http://other.localhost:{}{path}", h.port))
        .header("Authorization", &alice)
        .send()
        .await
        .unwrap();
    assert_eq!(moved.status(), 200);
}

#[tokio::test]
async fn a_push_that_fixes_an_unserved_organisations_settings_serves_it_again() {
    let h = Harness::start().await;
    let serving = |slug: &str| h.state.tenants.get(slug).unwrap().map(|t| t.org_id);
    h.fake
        .write_file(h.org.storage_repo, "privatecrates.toml", "slug = \n");
    h.state.discover().await.unwrap();
    assert_eq!(serving("acme"), None);

    h.fake.write_file(
        h.org.storage_repo,
        "privatecrates.toml",
        "slug = \"acme\"\n",
    );
    // A push that leaves the settings alone does not look again.
    assert_eq!(
        push_changing(&h, "d-1", "main", &["index/st/or/story_engine"]).await,
        204
    );
    assert_eq!(serving("acme"), None);
    assert_eq!(
        push_changing(&h, "d-2", "main", &["privatecrates.toml"]).await,
        204
    );
    assert_eq!(serving("acme"), Some(h.org.id));
}

#[tokio::test]
async fn a_new_installation_adds_a_tenant() {
    let h = Harness::start().await;
    let config = format!("http://other.localhost:{}/index/config.json", h.port);
    let globex = h.fake.add_org("globex", "other");
    let repo = h.fake.add_repo(&globex, "tools");
    let member = h.fake.add_user("gina", "ghu_", &[(repo, false)]);
    let get = || {
        h.client
            .get(&config)
            .header("Authorization", &member)
            .send()
    };
    // Not a registry yet: the same answer as a registry the caller cannot use.
    assert_eq!(get().await.unwrap().status(), 403);

    let installed = json!({
        "action": "created",
        "installation": { "id": globex.storage_installation, "account": { "login": "globex", "id": globex.id } },
    });
    assert_eq!(
        h.github_webhook(STORAGE_WEBHOOK_SECRET, "installation", "d-1", &installed)
            .await
            .status(),
        204
    );
    assert_eq!(get().await.unwrap().status(), 200);
}
