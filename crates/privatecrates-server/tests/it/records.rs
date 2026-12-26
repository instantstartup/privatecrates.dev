//! The durable records (SPEC §10.1) against a real database.
//! Ignored by default: they run with `DATABASE_URL` set, as CI's `postgres` job does, from
//! `crates/privatecrates-server`: `cargo test --test it --locked -- --ignored records::`.

use std::time::{SystemTime, UNIX_EPOCH};

use privatecrates_server::records::{
    Acceptance, HolderChange, IndexBlob, IndexBlobSource, IndexHead, Lapse, Postgres, Records,
    RecordsError, StoredRepo, Via,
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
async fn slug_holders_are_added_kept_and_never_shared() {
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

    // An organisation's new slug is added beside the one it holds.
    db.set_slug_holders(&[hold("acme-2", a)]).await.unwrap();
    let kept = [("acme", a), ("acme-2", a), ("globex", b)];
    held(&kept).await;

    // A slug already held is refused, also one its holder no longer names, and the changes before it in the batch are
    // not kept.
    for batch in [
        vec![hold("acme", c)],
        vec![hold("initech", org + 3), hold("globex", a)],
    ] {
        let refused = db.set_slug_holders(&batch).await;
        assert!(
            matches!(refused, Err(RecordsError::SlugHeld)),
            "{batch:?}: {refused:?}"
        );
        held(&kept).await;
    }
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
    db.set_slug_holders(&[hold("acme", a), hold("acme-2", a), hold("globex", b)])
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
    assert_eq!(found[&slug("acme-2")].left_at, Some(left));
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
    assert!(!found.contains_key(&slug("acme-2")));
    assert_eq!(found[&slug("globex")].org_id, b);
    assert_eq!(found[&slug("globex")].left_at, None);

    // Every name of a freed holder is another organisation's to take.
    db.set_slug_holders(&[hold("acme", c), hold("acme-2", c)])
        .await
        .unwrap();
    let found = db.slug_holders().await.unwrap();
    assert_eq!(found[&slug("acme")].org_id, c);
    assert_eq!(found[&slug("acme-2")].org_id, c);
}

fn head(blob: Option<(&str, IndexBlobSource)>, pending: Option<&str>) -> IndexHead {
    IndexHead {
        blob: blob.map(|(sha, source)| IndexBlob {
            sha: sha.to_owned(),
            source,
        }),
        pending_sha: pending.map(str::to_owned),
    }
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn an_index_files_last_commit_is_kept_with_the_one_started_since() {
    use IndexBlobSource::Written;
    let db = database();
    db.migrate().await.unwrap();
    let org = fresh_org_id();
    let repo = org;
    assert_eq!(
        db.record_pending(org, repo, "index/a", "s1").await.unwrap(),
        head(None, Some("s1"))
    );
    db.record_pending(org, repo, "index/a", "s2").await.unwrap();
    // Replaced by the second commit started: settling the first changes nothing.
    let started = Some(head(None, Some("s2")));
    assert_eq!(
        db.promote_pending(repo, "index/a", "s1").await.unwrap(),
        started
    );
    assert_eq!(
        db.clear_pending(repo, "index/a", "s1").await.unwrap(),
        started
    );
    for _ in 0..2 {
        assert_eq!(
            db.promote_pending(repo, "index/a", "s2").await.unwrap(),
            Some(head(Some(("s2", Written)), None))
        );
    }
    // A commit GitHub refused is dropped, and the last commit stays.
    db.record_pending(org, repo, "index/a", "s9").await.unwrap();
    assert_eq!(
        db.clear_pending(repo, "index/a", "s9").await.unwrap(),
        Some(head(Some(("s2", Written)), None))
    );
    db.record_pending(org, repo, "index/a", "s3").await.unwrap();
    assert_eq!(
        db.record_committed(org, repo, "index/a", "s3")
            .await
            .unwrap(),
        head(Some(("s3", Written)), None)
    );
    assert_eq!(
        db.index_head(repo, "index/a").await.unwrap(),
        Some(head(Some(("s3", Written)), None))
    );
    assert_eq!(
        db.promote_pending(repo + 1, "index/a", "s3").await.unwrap(),
        None
    );
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn history_judges_only_where_nothing_was_committed_or_vouched_for() {
    use IndexBlobSource::{History, Refused, Written};
    let db = database();
    db.migrate().await.unwrap();
    let org = fresh_org_id();
    // (the write before, the verdict recorded, the row after), each case on a storage repository of its own.
    let cases = [
        (None, Refused, head(Some(("s2", Refused)), None)),
        (Some(Refused), History, head(Some(("s2", History)), None)),
        (Some(History), Refused, head(Some(("s1", History)), None)),
        (Some(Written), History, head(Some(("s1", Written)), None)),
    ];
    for (repo, (before, judged, after)) in (org..).zip(cases) {
        match before {
            None => {}
            Some(Written) => {
                db.record_committed(org, repo, "index/a", "s1")
                    .await
                    .unwrap();
            }
            Some(source) => {
                db.record_judged(org, repo, "index/a", "s1", source)
                    .await
                    .unwrap();
            }
        }
        assert_eq!(
            db.record_judged(org, repo, "index/a", "s2", judged)
                .await
                .unwrap(),
            Some(after.clone()),
            "{before:?} then {judged:?}"
        );
        assert_eq!(db.index_head(repo, "index/a").await.unwrap(), Some(after));
    }
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_freed_organisations_index_and_storage_rows_go_with_it() {
    let db = database();
    db.migrate().await.unwrap();
    let org = fresh_org_id();
    let (a, b) = (org, org + 1);
    // Storage repository IDs unlike the organisations', so that a row stored under the wrong one is caught.
    let (repo_a, repo_b, repo_moved) = (org + 100, org + 101, org + 102);
    // (organisation, storage repository)
    for (org_id, repo_id) in [(a, repo_a), (b, repo_b)] {
        db.record_committed(org_id, repo_id, "index/a", "s1")
            .await
            .unwrap();
        db.record_storage_repository(org_id, repo_id, "acme/crates-store")
            .await
            .unwrap();
    }
    // The server writing where a's records judged makes the row b's.
    db.record_judged(a, repo_moved, "index/a", "s1", IndexBlobSource::Refused)
        .await
        .unwrap();
    db.record_committed(b, repo_moved, "index/a", "s1")
        .await
        .unwrap();
    let lapse = Lapse {
        freed: vec![a],
        ..Lapse::default()
    };
    let now = datetime!(2026-01-01 0:00 UTC);
    for _ in 0..2 {
        db.record_lapse(&lapse, now).await.unwrap();
        // (storage repository, row found)
        for (repo_id, found) in [(repo_a, false), (repo_b, true), (repo_moved, true)] {
            assert_eq!(
                db.index_head(repo_id, "index/a").await.unwrap().is_some(),
                found,
                "{repo_id}"
            );
        }
        assert_eq!(db.storage_repository(a).await.unwrap(), None);
        assert!(db.storage_repository(b).await.unwrap().is_some());
    }
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_storage_repository_follows_a_rename_and_keeps_its_id() {
    let db = database();
    db.migrate().await.unwrap();
    let org = fresh_org_id();
    let (repo, other) = (org + 100, org + 101);
    let stored = |repo_id, name: &str| StoredRepo {
        repo_id,
        full_name: name.to_owned(),
    };
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL is set for these tests");
    let pool = sqlx::PgPool::connect(&url).await.unwrap();
    // The transaction that last wrote the row: a row an upsert leaves alone keeps it.
    let writer = || async {
        sqlx::query_scalar::<_, String>(
            "select xmin::text from storage_repositories where org_id = $1",
        )
        .bind(i64::try_from(org).unwrap())
        .fetch_optional(&pool)
        .await
        .unwrap()
    };
    // (repository recorded, the row after, whether the row was written)
    for ((repo_id, name), after, written) in [
        ((repo, "a/x"), stored(repo, "a/x"), true),
        ((repo, "a/y"), stored(repo, "a/y"), true),
        ((repo, "a/y"), stored(repo, "a/y"), false),
        ((other, "a/z"), stored(repo, "a/y"), false),
    ] {
        let before = writer().await;
        db.record_storage_repository(org, repo_id, name)
            .await
            .unwrap();
        assert_eq!(writer().await != before, written, "{repo_id} {name}");
        assert_eq!(
            db.storage_repository(org).await.unwrap(),
            Some(after.clone())
        );
        assert_eq!(
            db.storage_repositories().await.unwrap().get(&org),
            Some(&after)
        );
    }
}
