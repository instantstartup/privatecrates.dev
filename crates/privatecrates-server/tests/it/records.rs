//! The Postgres records (terms acceptances, provenance verdicts, slug holders, index blobs) against a real database.
//! Ignored by default: they run with `DATABASE_URL` set, as CI's `postgres` job does
//! (`cargo test -p privatecrates-server --test records -- --ignored`).

use std::time::{SystemTime, UNIX_EPOCH};

use privatecrates_server::records::{
    Acceptance, HolderChange, IndexBlobSource, Lapse, Postgres, Records, RecordsError, Via,
};
use time::macros::datetime;

fn database() -> Postgres {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL is set for these tests");
    Postgres::connect_lazy(&url).unwrap()
}

/// An organisation ID no earlier run used, so that the tests need no clean database.
fn fresh_org_id() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    u64::try_from(nanos % (1 << 52)).unwrap()
}

fn acceptance<'a>(org_id: u64, user_login: &'a str, via: Via) -> Acceptance<'a> {
    Acceptance {
        org_id,
        org_login: "acme",
        user_id: 12345,
        user_login,
        version: "2026-11-01",
        via,
        statement: "I have read and accept the PrivateCrates terms (2026-11-01) on behalf of acme",
    }
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn migrations_run_again_harmlessly() {
    let db = database();
    db.migrate().await.unwrap();
    db.migrate().await.unwrap();
    assert_eq!(
        db.acceptance(fresh_org_id(), "2026-11-01").await.unwrap(),
        None
    );
}

/// A migration no build has, as a newer build would leave it applied.
const NEWER_BUILDS_VERSION: i64 = 9_000_000_000_000;

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_database_migrated_by_a_newer_build_still_starts() {
    let db = database();
    db.migrate().await.unwrap();
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL is set for these tests");
    let pool = sqlx::PgPool::connect(&url).await.unwrap();
    sqlx::query(
        "insert into _sqlx_migrations (version, description, success, checksum, execution_time) \
         values ($1, 'a newer build', true, $2, 0) \
         on conflict (version) do nothing",
    )
    .bind(NEWER_BUILDS_VERSION)
    .bind(vec![0u8])
    .execute(&pool)
    .await
    .unwrap();

    let result = db.migrate().await;

    sqlx::query("delete from _sqlx_migrations where version = $1")
        .bind(NEWER_BUILDS_VERSION)
        .execute(&pool)
        .await
        .unwrap();
    result.unwrap();
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn the_first_acceptance_is_kept() {
    let db = database();
    db.migrate().await.unwrap();
    let org_id = fresh_org_id();
    assert_eq!(db.acceptance(org_id, "2026-11-01").await.unwrap(), None);

    assert!(
        db.accept(&acceptance(org_id, "BrynCooke", Via::Website))
            .await
            .unwrap()
    );
    let first = db.acceptance(org_id, "2026-11-01").await.unwrap().unwrap();
    assert_eq!(first.org_id, org_id);
    assert_eq!(first.org_login, "acme");
    assert_eq!(first.user_id, 12345);
    assert_eq!(first.user_login, "BrynCooke");
    assert_eq!(first.version, "2026-11-01");
    assert_eq!(first.via, "website");
    assert!(first.statement.ends_with("on behalf of acme"));

    // A repeat, by anyone, records nothing.
    assert!(
        !db.accept(&acceptance(org_id, "someone-else", Via::Cli))
            .await
            .unwrap()
    );
    assert_eq!(
        db.acceptance(org_id, "2026-11-01").await.unwrap().unwrap(),
        first
    );

    // Another version is another record.
    let mut next = acceptance(org_id, "BrynCooke", Via::Cli);
    next.version = "2027-01-01";
    assert!(db.accept(&next).await.unwrap());
    assert_eq!(
        db.acceptance(org_id, "2027-01-01")
            .await
            .unwrap()
            .unwrap()
            .via,
        "cli"
    );
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn verified_provenance_is_remembered_by_fingerprint() {
    let db = database();
    db.migrate().await.unwrap();
    let mut fingerprint = [0u8; 32];
    fingerprint[..8].copy_from_slice(&fresh_org_id().to_be_bytes());
    assert!(!db.provenance_verified(&fingerprint).await.unwrap());
    db.record_provenance_verified(&fingerprint).await.unwrap();
    // Recording again is a no-op.
    db.record_provenance_verified(&fingerprint).await.unwrap();
    assert!(db.provenance_verified(&fingerprint).await.unwrap());
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn slug_holders_are_set_moved_and_never_shared() {
    let db = database();
    db.migrate().await.unwrap();
    // Organisations and slugs no earlier run used: the database is shared and never cleaned.
    let org = fresh_org_id();
    let (a, b, c) = (org, org + 1, org + 2);
    let slug = |name: &str| format!("{name}-{org}");
    let hold = |name: &str, org_id| HolderChange {
        slug: slug(name),
        org_id,
    };
    let held = |pairs: &[(&str, u64)]| {
        let db = &db;
        let pairs: Vec<(String, u64)> = pairs.iter().map(|&(n, o)| (slug(n), o)).collect();
        async move {
            let holders = db.slug_holders().await.unwrap();
            for (slug, org_id) in pairs {
                assert_eq!(holders.get(&slug).map(|h| h.org_id), Some(org_id), "{slug}");
            }
        }
    };

    db.set_slug_holders(&[hold("acme", a), hold("globex", b)])
        .await
        .unwrap();
    held(&[("acme", a), ("globex", b)]).await;

    // An organisation's row moves: its old slug is free for another in the same change.
    db.set_slug_holders(&[hold("acme-2", a), hold("acme", c)])
        .await
        .unwrap();
    held(&[("acme-2", a), ("globex", b), ("acme", c)]).await;

    // A slug another organisation holds is refused, and the changes before it in the batch are not kept.
    let refused = db
        .set_slug_holders(&[hold("initech", org + 3), hold("globex", a)])
        .await;
    assert!(
        matches!(refused, Err(RecordsError::SlugHeld)),
        "{refused:?}"
    );
    held(&[("acme-2", a), ("globex", b), ("acme", c)]).await;
    assert!(
        !db.slug_holders()
            .await
            .unwrap()
            .contains_key(&slug("initech"))
    );
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn lapse_marks_clears_and_frees() {
    let db = database();
    db.migrate().await.unwrap();
    let org = fresh_org_id();
    let (a, b, c) = (org, org + 1, org + 2);
    let slug = |name: &str| format!("{name}-{org}");
    let hold = |name: &str, org_id| HolderChange {
        slug: slug(name),
        org_id,
    };
    db.set_slug_holders(&[hold("acme", a), hold("globex", b)])
        .await
        .unwrap();
    let left = datetime!(2026-01-01 0:00 UTC);
    let later = datetime!(2026-01-02 0:00 UTC);
    let leaving = |orgs: &[u64]| Lapse {
        left: orgs.to_vec(),
        ..Lapse::default()
    };

    // Leaving again keeps the time it first left.
    db.record_lapse(&leaving(&[a, b]), left).await.unwrap();
    db.record_lapse(&leaving(&[a]), later).await.unwrap();
    let found = db.slug_holders().await.unwrap();
    assert_eq!(found[&slug("acme")].left_at, Some(left));
    assert_eq!(found[&slug("globex")].left_at, Some(left));

    let lapse = Lapse {
        left: Vec::new(),
        back: vec![b],
        freed: vec![a],
    };
    db.record_lapse(&lapse, later).await.unwrap();
    db.record_lapse(&lapse, later).await.unwrap();
    let found = db.slug_holders().await.unwrap();
    assert!(!found.contains_key(&slug("acme")));
    assert_eq!(found[&slug("globex")].org_id, b);
    assert_eq!(found[&slug("globex")].left_at, None);

    // A freed name is another organisation's to take.
    db.set_slug_holders(&[hold("acme", c)]).await.unwrap();
    assert_eq!(db.slug_holders().await.unwrap()[&slug("acme")].org_id, c);
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn an_index_blobs_verdict_is_kept_unless_the_server_writes_it() {
    use IndexBlobSource::{History, Refused, Written};
    let db = database();
    db.migrate().await.unwrap();
    let org = fresh_org_id();
    // (earlier verdict, new verdict, verdict kept), each case on a storage repository of its own.
    let cases = [
        (None, Refused, Refused),
        (None, History, History),
        (None, Written, Written),
        (Some(Refused), Written, Written),
        (Some(History), Written, Written),
        (Some(Refused), History, Refused),
        (Some(History), Refused, History),
        (Some(Written), Refused, Written),
        (Some(Written), History, Written),
    ];
    for (repo, (earlier, new, kept)) in (org..).zip(cases) {
        if let Some(earlier) = earlier {
            db.record_index_blob(org, repo, "index/a", "s1", earlier)
                .await
                .unwrap();
        }
        db.record_index_blob(org, repo, "index/a", "s1", new)
            .await
            .unwrap();
        assert_eq!(
            db.index_blob(repo, "index/a", "s1").await.unwrap(),
            Some(kept),
            "{earlier:?} then {new:?}"
        );
    }
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn an_index_blobs_verdict_is_keyed_by_repository_path_and_blob() {
    let db = database();
    db.migrate().await.unwrap();
    let org = fresh_org_id();
    let repo = org;
    db.record_index_blob(org, repo, "index/a", "s1", IndexBlobSource::Written)
        .await
        .unwrap();
    for (repo, path, sha, found) in [
        (repo, "index/a", "s1", Some(IndexBlobSource::Written)),
        (repo + 1, "index/a", "s1", None),
        (repo, "index/b", "s1", None),
        (repo, "index/a", "s2", None),
    ] {
        assert_eq!(
            db.index_blob(repo, path, sha).await.unwrap(),
            found,
            "{repo} {path} {sha}"
        );
    }
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_freed_organisations_index_blobs_go_with_it() {
    let db = database();
    db.migrate().await.unwrap();
    let org = fresh_org_id();
    let (a, b) = (org, org + 1);
    // Storage repository IDs unlike the organisations', so that a row stored under the wrong one is caught.
    let (repo_a, repo_b, repo_moved) = (org + 100, org + 101, org + 102);
    // (organisation, storage repository)
    for (org_id, repo_id) in [(a, repo_a), (b, repo_b)] {
        db.record_index_blob(org_id, repo_id, "index/a", "s1", IndexBlobSource::Written)
            .await
            .unwrap();
    }
    // The server writing a blob a's records judged makes the row b's.
    db.record_index_blob(a, repo_moved, "index/a", "s1", IndexBlobSource::Refused)
        .await
        .unwrap();
    db.record_index_blob(b, repo_moved, "index/a", "s1", IndexBlobSource::Written)
        .await
        .unwrap();
    let lapse = Lapse {
        freed: vec![a],
        ..Lapse::default()
    };
    let now = datetime!(2026-01-01 0:00 UTC);
    for _ in 0..2 {
        db.record_lapse(&lapse, now).await.unwrap();
        // (storage repository, verdict found)
        for (repo_id, found) in [
            (repo_a, None),
            (repo_b, Some(IndexBlobSource::Written)),
            (repo_moved, Some(IndexBlobSource::Written)),
        ] {
            assert_eq!(
                db.index_blob(repo_id, "index/a", "s1").await.unwrap(),
                found,
                "{repo_id}"
            );
        }
    }
}
