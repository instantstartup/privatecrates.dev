//! Who may publish (SPEC §6.4): only people who can create releases in a crate's owning repository, from CI as
//! well as from their machines, and only from workflows triggered by events that need that access.

use crate::common::{Crate, DiscoverAll, Harness, error_code, error_detail};
use privatecrates_common::audience;
use privatecrates_testkit::FakeGitHub;
use serde_json::Value;

const REPO: &str = "acme/story-engine";
const OWNERS: &str = "owners/story_engine.toml";

fn krate(version: &str) -> Crate {
    Crate::new("story_engine", version, REPO)
}

/// A user with `role` on the repository, and their login and ID as a workflow run's actor.
fn person(h: &Harness, repo: u64, login: &str, role: &str) -> (String, u64) {
    let token = h.fake.add_user(login, "ghu_", &[]);
    h.fake.set_repo_role(&token, repo, role);
    (login.to_owned(), h.fake.user_id(&token))
}

fn claims(h: &Harness, repo: u64, actor: (&str, u64), event: &str) -> Value {
    FakeGitHub::actions_claims_for(&h.org, REPO, repo, "release.yml", actor, event)
}

/// Publishes `krate` from a workflow run with these claims.
async fn publish(h: &Harness, krate: &Crate, claims: &Value) -> reqwest::Response {
    let token = h.fake.oidc_token(
        &audience::publish(&h.base(), &krate.name, &krate.version, &krate.cksum()),
        claims,
    );
    h.publish(krate, &token).await
}

async fn refused(response: reqwest::Response, code: &str) -> String {
    assert_eq!(response.status(), 403);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["errors"][0]["code"], code, "{body}");
    body["errors"][0]["detail"].as_str().unwrap().to_owned()
}

/// A user who can push to `other` and, when `reads`, read `existing`: their token.
fn outsider(h: &Harness, other: u64, existing: u64, login: &str, reads: bool) -> String {
    let roles: &[(u64, bool)] = if reads {
        &[(other, true), (existing, false)]
    } else {
        &[(other, true)]
    };
    h.fake.add_user(login, "ghu_", roles)
}

/// Publishes `krate` from `release.yml` in `acme/other`, run by the user `login` whose token is `token`.
async fn publish_from_other(
    h: &Harness,
    other: u64,
    krate: &Crate,
    login: &str,
    token: &str,
) -> reqwest::Response {
    let claims = FakeGitHub::actions_claims_for(
        &h.org,
        "acme/other",
        other,
        "release.yml",
        (login, h.fake.user_id(token)),
        "push",
    );
    publish(h, krate, &claims).await
}

/// Answered as for a crate the caller cannot read, without naming `hidden`.
async fn not_found(response: reqwest::Response, hidden: &str) {
    assert_eq!(response.status(), 404);
    let body = response.text().await.unwrap();
    assert!(body.contains("registry::not_found"), "{body}");
    assert!(!body.contains(hidden), "{body}");
}

fn permission_lookups(h: &Harness, login: &str) -> usize {
    let path = format!("GET /repos/{REPO}/collaborators/{login}/permission");
    h.fake.calls().iter().filter(|c| **c == path).count()
}

/// Cargo takes `-` and `_` in a crate's name for one another, so a new crate may not differ from an existing one by
/// those alone; the existing crate is named only to a run whose actor can read it, and still publishes from its
/// owning repository.
#[tokio::test]
async fn a_new_crate_named_like_an_existing_one_but_for_dashes_is_refused() {
    let h = Harness::start().await;
    let owning = h.repo("foo-bar");
    let existing = |version| Crate::new("foo-bar", version, "acme/foo-bar");
    h.publish_from_ci("acme/foo-bar", owning, &existing("0.1.0"))
        .await;

    let other = h.repo("other");
    let krate = Crate::new("foo_bar", "0.1.0", "acme/other");
    let reader = outsider(&h, other, owning, "rita", true);
    let response = publish_from_other(&h, other, &krate, "rita", &reader).await;
    let detail = refused(response, "publish::name_taken").await;
    assert!(detail.contains("`foo-bar`"), "{detail}");
    let stranger = outsider(&h, other, owning, "sam", false);
    not_found(
        publish_from_other(&h, other, &krate, "sam", &stranger).await,
        "foo-bar",
    )
    .await;
    assert!(
        h.fake
            .file(h.org.storage_repo, "owners/foo_bar.toml")
            .is_none()
    );

    h.publish_from_ci("acme/foo-bar", owning, &existing("0.2.0"))
        .await;
}

#[tokio::test]
async fn a_workflow_of_another_repository_is_told_the_owner_only_if_its_actor_can_read_it() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    h.publish_from_ci(REPO, repo, &krate("0.1.0")).await;

    let other = h.repo("other");
    let reader = outsider(&h, other, repo, "rita", true);
    let response = publish_from_other(&h, other, &krate("0.2.0"), "rita", &reader).await;
    let detail = refused(response, "publish::not_owning_repository").await;
    assert!(detail.contains(REPO), "{detail}");
    let stranger = outsider(&h, other, repo, "sam", false);
    not_found(
        publish_from_other(&h, other, &krate("0.2.0"), "sam", &stranger).await,
        "story-engine",
    )
    .await;
}

#[tokio::test]
async fn a_person_is_told_of_a_like_named_crate_only_if_they_can_read_it() {
    let h = Harness::start().await;
    let owning = h.repo("foo-bar");
    h.publish_from_ci(
        "acme/foo-bar",
        owning,
        &Crate::new("foo-bar", "0.1.0", "acme/foo-bar"),
    )
    .await;
    h.fake.write_file(
        h.org.storage_repo,
        "privatecrates.toml",
        "slug = \"acme\"\nallow_manual_publish = true\n",
    );
    h.refresh().await;
    h.state.discover().await.unwrap();

    let other = h.repo("other");
    let krate = Crate::new("foo_bar", "0.1.0", "acme/other");
    let reader = outsider(&h, other, owning, "rita", true);
    let detail = refused(h.publish(&krate, &reader).await, "publish::name_taken").await;
    assert!(detail.contains("`foo-bar`"), "{detail}");
    let stranger = outsider(&h, other, owning, "sam", false);
    not_found(h.publish(&krate, &stranger).await, "foo-bar").await;
}

#[tokio::test]
async fn writers_maintainers_and_admins_publish() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    for (version, login, role) in [
        ("0.1.0", "alice", "write"),
        ("0.2.0", "bob", "maintain"),
        ("0.3.0", "carol", "admin"),
    ] {
        let (login, id) = person(&h, repo, login, role);
        let response = publish(&h, &krate(version), &claims(&h, repo, (&login, id), "push")).await;
        assert_eq!(
            response.status(),
            200,
            "{role}: {}",
            response.text().await.unwrap()
        );
    }
    // The commit, and the release notes made from it, name the actor and the trigger.
    let message = h
        .fake
        .commits(h.org.storage_repo)
        .last()
        .unwrap()
        .message
        .clone();
    assert!(
        message.contains(
            "Published by carol via workflow acme/story-engine/.github/workflows/release.yml@refs/tags/v1 \
             (run 42, attempt 1), triggered by push on refs/tags/v1"
        ),
        "{message}"
    );
}

#[tokio::test]
async fn readers_triagers_and_outsiders_cannot_publish() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    let reader = person(&h, repo, "rita", "read");
    let triager = person(&h, repo, "trish", "triage");
    let outsider_token = h.fake.add_user("otto", "ghu_", &[]);
    let outsider = ("otto".to_owned(), h.fake.user_id(&outsider_token));
    for (login, id) in [reader, triager, outsider] {
        // Neither a first publish nor a later one.
        let response = publish(&h, &krate("0.1.0"), &claims(&h, repo, (&login, id), "push")).await;
        let detail = refused(response, "publish::actor_cannot_release").await;
        assert!(detail.contains(&login), "{detail}");
        assert!(detail.contains(REPO), "{detail}");
        assert!(detail.contains("Write access"), "{detail}");
        assert!(detail.contains("create releases"), "{detail}");
    }
    assert!(h.fake.file(h.org.storage_repo, OWNERS).is_none());
    assert!(h.fake.releases(h.org.storage_repo).is_empty());

    h.publish_from_ci(REPO, repo, &krate("0.1.0")).await;
    let (login, id) = person(&h, repo, "rhea", "read");
    let response = publish(&h, &krate("0.2.0"), &claims(&h, repo, (&login, id), "push")).await;
    refused(response, "publish::actor_cannot_release").await;
    assert_eq!(h.fake.releases(h.org.storage_repo).len(), 1);
}

#[tokio::test]
async fn an_actor_id_must_match_the_login() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    let (writer, writer_id) = person(&h, repo, "alice", "write");
    let (_, other_id) = person(&h, repo, "bob", "read");
    // The run was started by account `other_id`, whose login was `alice`; `alice` now names another account.
    let response = publish(
        &h,
        &krate("0.1.0"),
        &claims(&h, repo, (&writer, other_id), "push"),
    )
    .await;
    let detail = refused(response, "publish::actor_cannot_release").await;
    assert!(detail.contains("alice"), "{detail}");
    assert!(h.fake.releases(h.org.storage_repo).is_empty());
    // That answer was about neither account, so it is not cached for either.
    let response = publish(
        &h,
        &krate("0.1.0"),
        &claims(&h, repo, (&writer, writer_id), "push"),
    )
    .await;
    assert_eq!(response.status(), 200);
    assert_eq!(permission_lookups(&h, "alice"), 2);
}

#[tokio::test]
async fn only_push_release_and_workflow_dispatch_may_publish() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    let (login, id) = person(&h, repo, "alice", "write");
    for event in [
        "pull_request_target",
        "issue_comment",
        "pull_request",
        "workflow_run",
        "schedule",
        "merge_group",
        "repository_dispatch",
    ] {
        let response = publish(&h, &krate("0.1.0"), &claims(&h, repo, (&login, id), event)).await;
        let detail = refused(response, "publish::trigger_not_allowed").await;
        assert!(detail.contains(&format!("`{event}`")), "{detail}");
        assert!(detail.contains("without it"), "{detail}");
    }
    assert!(h.fake.releases(h.org.storage_repo).is_empty());
    for (version, event) in [
        ("0.1.0", "push"),
        ("0.2.0", "release"),
        ("0.3.0", "workflow_dispatch"),
    ] {
        let response = publish(&h, &krate(version), &claims(&h, repo, (&login, id), event)).await;
        assert_eq!(response.status(), 200, "{event}");
    }
}

#[tokio::test]
async fn listed_bots_publish_without_write_access() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    // A crate's first version is published by a person.
    let bot = ("release-please[bot]", 7);
    let response = publish(&h, &krate("0.1.0"), &claims(&h, repo, bot, "push")).await;
    let detail = refused(response, "publish::actor_cannot_release").await;
    assert!(detail.contains("publish_bots"), "{detail}");
    h.publish_from_ci(REPO, repo, &krate("0.1.0")).await;

    h.fake.write_file(
        h.org.storage_repo,
        OWNERS,
        &format!(
            "repository_id = {repo}\nrepository = \"{REPO}\"\npublish_workflows = [\"release.yml\"]\n\
             publish_bots = [{{ login = \"release-please[bot]\", id = 7 }}]\n"
        ),
    );
    h.refresh().await;
    h.fake.clear_calls();
    let response = publish(&h, &krate("0.2.0"), &claims(&h, repo, bot, "push")).await;
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    assert_eq!(permission_lookups(&h, "release-please[bot]"), 0);

    // The trigger rule still applies to a listed bot.
    let response = publish(
        &h,
        &krate("0.3.0"),
        &claims(&h, repo, bot, "pull_request_target"),
    )
    .await;
    refused(response, "publish::trigger_not_allowed").await;

    // A bot that is not listed is refused.
    let unlisted = ("renovate[bot]", 29139614);
    let response = publish(&h, &krate("0.3.0"), &claims(&h, repo, unlisted, "push")).await;
    let detail = refused(response, "publish::actor_cannot_release").await;
    assert!(
        detail.contains("renovate[bot]")
            && detail.contains("publish_bots")
            && detail.contains("id = 29139614"),
        "{detail}"
    );

    // A bot with the listed login but another account's id is refused.
    let response = publish(
        &h,
        &krate("0.3.0"),
        &claims(&h, repo, ("release-please[bot]", 8), "push"),
    )
    .await;
    refused(response, "publish::actor_cannot_release").await;
}

#[tokio::test]
async fn the_shared_actions_bot_is_never_listed() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    h.publish_from_ci(REPO, repo, &krate("0.1.0")).await;
    h.fake.write_file(
        h.org.storage_repo,
        OWNERS,
        &format!(
            "repository_id = {repo}\nrepository = \"{REPO}\"\npublish_workflows = [\"release.yml\"]\n\
             publish_bots = [{{ login = \"github-actions[bot]\", id = 41898282 }}]\n"
        ),
    );
    h.refresh().await;
    let actions = ("github-actions[bot]", 41898282);
    let response = publish(&h, &krate("0.2.0"), &claims(&h, repo, actions, "push")).await;
    let detail = refused(response, "publish::actor_cannot_release").await;
    assert!(
        detail.contains("owners/story_engine.toml") && detail.contains("github-actions[bot]"),
        "{detail}"
    );
}

#[tokio::test]
async fn an_actors_permission_is_cached_briefly() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    let (login, id) = person(&h, repo, "alice", "write");
    h.fake.clear_calls();
    for version in ["0.1.0", "0.2.0", "0.3.0"] {
        let response = publish(&h, &krate(version), &claims(&h, repo, (&login, id), "push")).await;
        assert_eq!(response.status(), 200);
    }
    assert_eq!(permission_lookups(&h, "alice"), 1, "{:?}", h.fake.calls());

    // Each actor is looked up once, and so is a refusal.
    let (reader, reader_id) = person(&h, repo, "rita", "read");
    for _ in 0..2 {
        let response = publish(
            &h,
            &krate("0.4.0"),
            &claims(&h, repo, (&reader, reader_id), "push"),
        )
        .await;
        refused(response, "publish::actor_cannot_release").await;
    }
    assert_eq!(permission_lookups(&h, "rita"), 1);
}

#[tokio::test]
async fn manual_publishing_needs_write_access() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    h.publish_from_ci(REPO, repo, &krate("0.1.0")).await;
    h.fake.write_file(
        h.org.storage_repo,
        OWNERS,
        &format!(
            "repository_id = {repo}\nrepository = \"{REPO}\"\npublish_workflows = [\"release.yml\"]\n\
             allow_manual_publish = true\n"
        ),
    );
    h.refresh().await;
    for role in ["read", "triage"] {
        let token = h.fake.add_user(role, "ghu_", &[]);
        h.fake.set_repo_role(&token, repo, role);
        let response = h.publish(&krate("0.2.0"), &token).await;
        assert_eq!(response.status(), 403, "{role}");
        assert_eq!(error_code(response).await, "auth::push_required", "{role}");
    }
    for (version, role) in [
        ("0.2.0", "write"),
        ("0.3.0", "maintain"),
        ("0.4.0", "admin"),
    ] {
        let token = h.fake.add_user(role, "ghu_", &[]);
        h.fake.set_repo_role(&token, repo, role);
        let response = h.publish(&krate(version), &token).await;
        assert_eq!(
            response.status(),
            200,
            "{role}: {}",
            error_detail(response).await
        );
    }
}
