//! Discovery: how widely start-up loads organisations, and the bound our Apps' own calls keep meanwhile; what an
//! organisation whose load fails keeps serving; and which organisation serves each registry name, across restarts,
//! failed loads, discoveries at once and records that can't be reached.

use crate::common::Harness;
use async_trait::async_trait;
use privatecrates_server::{
    github::APP_CALL_CONCURRENCY,
    records::{
        Acceptance, Accepted, Holder, HolderChange, IndexBlobSource, IndexHead, Lapse, Memory,
        Records, RecordsError,
    },
    tenant::{DiscoveryError, NotDiscovered, Scope, Tenants},
};
use privatecrates_testkit::{Org, READER_APP_ID, STORAGE_APP_ID};
use std::{
    collections::HashMap,
    future::poll_fn,
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::Poll,
    time::Duration,
};
use time::{OffsetDateTime, macros::datetime};
use tokio::time::timeout;

/// Organisations loaded: several times both bounds, so that either one held too wide shows.
const ORGS: usize = 40;

/// How long a held wait may go unmet before the test fails naming the bound that narrowed: far past any real run.
const BOUND_BROKEN: Duration = Duration::from_secs(10);

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn app_calls_stay_within_their_bound_while_tenants_load_widely() {
    let h = Harness::start_undiscovered(|_, _| {}).await;
    for i in 1..ORGS {
        h.fake.add_org(&format!("org{i}"), &format!("org{i}"));
    }
    // Token mints are held until as many as the App's bound wait at once, then each organisation's first call after
    // its token until more organisations than that wait at once: overlap by events, never by time.
    let mints = h.fake.hold("/access_tokens");
    let loads = h.fake.hold("/installation/repositories");
    // Each wait's deadline only turns a narrowed bound, which would leave discovery held for good, into a failure that
    // names it; passing never waits on it.
    let release = async {
        timeout(BOUND_BROKEN, mints.until_held(APP_CALL_CONCURRENCY))
            .await
            .expect("fewer than APP_CALL_CONCURRENCY GitHub calls in flight at once");
        mints.release();
        timeout(BOUND_BROKEN, loads.until_held(APP_CALL_CONCURRENCY + 1))
            .await
            .expect("fewer than APP_CALL_CONCURRENCY + 1 organisations loaded at once");
        loads.release();
    };

    let (discovered, ()) = tokio::join!(h.state.discover(), release);
    discovered.unwrap();

    assert_eq!(h.state.tenants.all().unwrap().len(), ORGS);
    // The held mints showed the bound filled; the peak over the whole discovery shows it was never passed.
    let app = h.fake.peak_in_flight("/app/");
    assert!(
        app <= APP_CALL_CONCURRENCY,
        "{app} App calls at once, past APP_CALL_CONCURRENCY ({APP_CALL_CONCURRENCY})"
    );
    let tenants = h.fake.peak_in_flight("/installation/repositories");
    assert!(
        tenants > APP_CALL_CONCURRENCY,
        "only {tenants} organisations loading at once, no wider than the App's calls"
    );
}

/// The requests that read `org`'s storage repository's tree.
fn tree_path(org: &Org) -> String {
    format!("/repos/{}/crates-store/git/trees", org.login)
}

#[tokio::test]
async fn an_organisation_whose_load_fails_keeps_serving_its_last_known_state() {
    let h = Harness::start().await;
    let served = h.state.tenants.by_org(h.org.id).unwrap().unwrap();
    h.fake.fail_every(&tree_path(&h.org), 500, &[], "");
    h.state.discover().await.unwrap();
    let kept = h.state.tenants.by_org(h.org.id).unwrap().unwrap();
    assert!(
        Arc::ptr_eq(&served, &kept),
        "the same tenant, snapshot and all"
    );

    // Only an organisation GitHub no longer lists drops out, whether its load would fail or not.
    h.fake.uninstall_app(&h.org, STORAGE_APP_ID);
    h.state.discover().await.unwrap();
    assert!(h.state.tenants.by_org(h.org.id).unwrap().is_none());
}

#[tokio::test]
async fn an_organisation_whose_settings_turn_invalid_stops_serving_and_keeps_its_name() {
    let h = Harness::start().await;
    let globex = h.fake.add_org("globex", "acme");
    h.state.discover().await.unwrap();
    assert_eq!(serving(&h.state.tenants, "acme"), Some(h.org.id));

    h.fake
        .write_file(h.org.storage_repo, "privatecrates.toml", "slug = \n");
    h.state.discover().await.unwrap();
    assert!(h.state.tenants.by_org(h.org.id).unwrap().is_none());
    assert_eq!(serving(&h.state.tenants, "acme"), None);
    assert!(h.state.tenants.by_org(globex.id).unwrap().is_none());
    let holders = holder_orgs(h.state.terms.records()).await;
    assert_eq!(holders.get("acme"), Some(&h.org.id));
}

/// Which organisation holds each registry name in `records`.
async fn holder_orgs(records: &dyn Records) -> HashMap<String, u64> {
    records
        .slug_holders()
        .await
        .unwrap()
        .into_iter()
        .map(|(slug, holder)| (slug, holder.org_id))
        .collect()
}

#[tokio::test]
async fn an_organisation_that_suspends_either_app_stops_serving_and_keeps_its_name() {
    for app in [READER_APP_ID, STORAGE_APP_ID] {
        let h = Harness::start().await;
        let globex = h.fake.add_org("globex", "acme");
        h.state.discover().await.unwrap();
        assert_eq!(
            serving(&h.state.tenants, "acme"),
            Some(h.org.id),
            "App {app}: acme served before the suspension"
        );

        h.fake.suspend_app(&h.org, app);
        h.state.discover().await.unwrap();
        assert!(
            h.state.tenants.by_org(h.org.id).unwrap().is_none(),
            "App {app}: acme still served after suspending it"
        );
        assert_eq!(
            serving(&h.state.tenants, "acme"),
            None,
            "App {app}: the name is served after its holder suspended the App"
        );
        assert!(
            h.state.tenants.by_org(globex.id).unwrap().is_none(),
            "App {app}: globex took the suspended holder's name"
        );
        let holders = holder_orgs(h.state.terms.records()).await;
        assert_eq!(
            holders.get("acme"),
            Some(&h.org.id),
            "App {app}: acme no longer recorded as holding its name"
        );
    }
}

/// The organisation `tenants` serve under `slug`.
fn serving(tenants: &Tenants, slug: &str) -> Option<u64> {
    tenants.get(slug).unwrap().map(|t| t.org_id)
}

/// A server started afresh on the same GitHub and `records`: what its first discovery serves.
async fn restarted(h: &Harness, records: &dyn Records) -> Tenants {
    let tenants = Tenants::default();
    tenants
        .discover(
            &h.state.gh,
            &h.state.blobs,
            records,
            OffsetDateTime::now_utc(),
            &Scope::All,
        )
        .await
        .unwrap();
    tenants
}

/// A discovery for one organisation loads it and any organisation newly listed, keeps the other tenants as they were
/// without a call for them, and drops one GitHub no longer lists.
#[tokio::test]
async fn a_scoped_discovery_loads_only_its_organisation_and_changed_ones() {
    let h = Harness::start().await;
    let beta = h.fake.add_org("beta", "beta");
    let gamma = h.fake.add_org("gamma", "gamma");
    h.state.discover().await.unwrap();
    let beta_before = h.state.tenants.by_org(beta.id).unwrap().unwrap();
    let delta = h.fake.add_org("delta", "delta");
    h.fake.uninstall_app(&gamma, STORAGE_APP_ID);

    h.fake.clear_calls();
    h.state
        .tenants
        .discover(
            &h.state.gh,
            &h.state.blobs,
            h.state.terms.records(),
            OffsetDateTime::now_utc(),
            &Scope::org(h.org.id),
        )
        .await
        .unwrap();

    let calls = h.fake.calls();
    let read = |org: &Org| {
        let repo = format!("/repos/{}/", org.login);
        calls.iter().any(|c| c.contains(&repo))
    };
    let minted = |org: &Org| {
        let mint = format!("/app/installations/{}/", org.storage_installation);
        calls.iter().any(|c| c.contains(&mint))
    };
    assert!(read(&h.org), "acme, asked for, loads: {calls:?}");
    assert!(read(&delta), "delta, newly listed, loads: {calls:?}");
    assert!(
        !read(&beta) && !minted(&beta),
        "beta, unchanged, costs no call: {calls:?}"
    );
    let beta_after = h.state.tenants.by_org(beta.id).unwrap().unwrap();
    assert!(Arc::ptr_eq(&beta_before, &beta_after));
    assert!(h.state.tenants.by_org(delta.id).unwrap().is_some());
    assert!(h.state.tenants.by_org(gamma.id).unwrap().is_none());
}

#[tokio::test]
async fn a_name_is_freed_six_years_after_its_holder_stops_using_privatecrates() {
    let h = Harness::start().await;
    let globex = h.fake.add_org("globex", "acme");
    let records = h.state.terms.records();
    let discover_at = |now| {
        h.state
            .tenants
            .discover(&h.state.gh, &h.state.blobs, records, now, &Scope::All)
    };
    let left_at = datetime!(2026-03-10 12:00 UTC);
    discover_at(left_at - time::Duration::days(1))
        .await
        .unwrap();
    assert_eq!(serving(&h.state.tenants, "acme"), Some(h.org.id));

    h.fake.uninstall_app(&h.org, READER_APP_ID);
    h.fake.uninstall_app(&h.org, STORAGE_APP_ID);
    discover_at(left_at).await.unwrap();
    assert_eq!(
        records.slug_holders().await.unwrap()["acme"].left_at,
        Some(left_at)
    );

    discover_at(datetime!(2032-03-09 12:00 UTC)).await.unwrap();
    assert_eq!(serving(&h.state.tenants, "acme"), None);
    assert!(h.state.tenants.by_org(globex.id).unwrap().is_none());
    assert_eq!(
        records.slug_holders().await.unwrap()["acme"].left_at,
        Some(left_at)
    );

    discover_at(datetime!(2032-03-10 12:00 UTC)).await.unwrap();
    assert_eq!(serving(&h.state.tenants, "acme"), Some(globex.id));
    assert_eq!(
        holder_orgs(records).await,
        HashMap::from([("acme".to_owned(), globex.id)])
    );
}

fn settings(slug: &str) -> String {
    format!("slug = \"{slug}\"\n")
}

#[tokio::test]
async fn a_recorded_holder_keeps_its_name_across_a_restart() {
    let h = Harness::start().await;
    let globex = h.fake.add_org("globex", "shared");
    h.state.discover().await.unwrap();
    // acme installed the storage App first, but globex holds the name by then.
    h.fake.write_file(
        h.org.storage_repo,
        "privatecrates.toml",
        &settings("shared"),
    );
    h.state.discover().await.unwrap();
    assert_eq!(serving(&h.state.tenants, "shared"), Some(globex.id));

    let tenants = restarted(&h, h.state.terms.records()).await;
    assert_eq!(serving(&tenants, "shared"), Some(globex.id));
    assert!(tenants.by_org(h.org.id).unwrap().is_none());
    // acme still holds its own name, which nobody else may take while its settings name another.
    assert_eq!(serving(&tenants, "acme"), None);
    let holders = holder_orgs(h.state.terms.records()).await;
    assert_eq!(holders.get("acme"), Some(&h.org.id));
}

#[tokio::test]
async fn a_name_nobody_holds_goes_to_the_first_installation_also_after_its_record_is_lost() {
    let h = Harness::start_undiscovered(|fake, _| {
        fake.add_org("globex", "acme");
    })
    .await;
    h.state.discover().await.unwrap();
    assert_eq!(serving(&h.state.tenants, "acme"), Some(h.org.id));

    let lost = Memory::default();
    let tenants = restarted(&h, &lost).await;
    assert_eq!(serving(&tenants, "acme"), Some(h.org.id));
    assert_eq!(
        holder_orgs(&lost).await,
        HashMap::from([("acme".to_owned(), h.org.id)])
    );
}

#[tokio::test]
async fn a_registry_name_stays_with_its_holder_while_the_holder_fails_to_load() {
    let h = Harness::start().await;
    let globex = h.fake.add_org("globex", "acme");
    h.fake.fail_every(&tree_path(&h.org), 500, &[], "");
    h.state.discover().await.unwrap();
    assert_eq!(serving(&h.state.tenants, "acme"), Some(h.org.id));

    // Nor after a restart while it still fails: the record, not the load, decides.
    let tenants = restarted(&h, h.state.terms.records()).await;
    assert_eq!(serving(&tenants, "acme"), None);
    assert!(tenants.by_org(globex.id).unwrap().is_none());

    h.fake.clear_faults();
    h.state.discover().await.unwrap();
    assert_eq!(serving(&h.state.tenants, "acme"), Some(h.org.id));
}

#[tokio::test]
async fn a_discovery_started_during_another_records_the_later_state() {
    let h = Harness::start().await;
    // The first discovery waits at the fake while reading acme's tree, after listing acme as installed.
    let hold = h.fake.hold(&tree_path(&h.org));
    let state = h.state.clone();
    let first = tokio::spawn(async move { state.discover().await });
    hold.until_held(1).await;

    h.fake.uninstall_app(&h.org, STORAGE_APP_ID);
    let records = Watched {
        records: h.state.terms.records(),
        read: AtomicBool::new(false),
    };
    let mut second = pin!(h.state.tenants.discover(
        &h.state.gh,
        &h.state.blobs,
        &records,
        OffsetDateTime::now_utc(),
        &Scope::All
    ));
    // One poll takes the second discovery as far as it goes without waiting: to its first read of the records,
    // unless it waits for the first discovery to end.
    let polled = poll_fn(|cx| Poll::Ready(second.as_mut().poll(cx))).await;
    assert!(polled.is_pending());
    assert!(
        !records.read.load(Ordering::SeqCst),
        "the second discovery read the records while the first was running"
    );

    hold.release();
    first.await.unwrap().unwrap();
    second.await.unwrap();
    assert!(h.state.tenants.by_org(h.org.id).unwrap().is_none());
}

/// Records that note when a discovery first reads them.
struct Watched<'a> {
    records: &'a dyn Records,
    read: AtomicBool,
}

#[async_trait]
impl Records for Watched<'_> {
    async fn migrate(&self) -> Result<(), RecordsError> {
        Err(unreachable())
    }

    async fn accept(&self, _: &Acceptance<'_>) -> Result<bool, RecordsError> {
        Err(unreachable())
    }

    async fn acceptance(&self, _: u64, _: &str) -> Result<Option<Accepted>, RecordsError> {
        Err(unreachable())
    }

    async fn provenance_verified(&self, _: &[u8; 32]) -> Result<bool, RecordsError> {
        Err(unreachable())
    }

    async fn record_provenance_verified(&self, _: &[u8; 32]) -> Result<(), RecordsError> {
        Err(unreachable())
    }

    async fn slug_holders(&self) -> Result<HashMap<String, Holder>, RecordsError> {
        self.read.store(true, Ordering::SeqCst);
        self.records.slug_holders().await
    }

    async fn set_slug_holders(&self, changes: &[HolderChange]) -> Result<(), RecordsError> {
        self.records.set_slug_holders(changes).await
    }

    async fn record_lapse(&self, lapse: &Lapse, now: OffsetDateTime) -> Result<(), RecordsError> {
        self.records.record_lapse(lapse, now).await
    }

    async fn index_head(&self, _: u64, _: &str) -> Result<Option<IndexHead>, RecordsError> {
        Err(unreachable())
    }

    async fn clear_pending(
        &self,
        _: u64,
        _: &str,
        _: &str,
    ) -> Result<Option<IndexHead>, RecordsError> {
        Err(unreachable())
    }

    async fn record_pending(
        &self,
        _: u64,
        _: u64,
        _: &str,
        _: &str,
    ) -> Result<IndexHead, RecordsError> {
        Err(unreachable())
    }

    async fn record_committed(
        &self,
        _: u64,
        _: u64,
        _: &str,
        _: &str,
    ) -> Result<IndexHead, RecordsError> {
        Err(unreachable())
    }

    async fn promote_pending(
        &self,
        _: u64,
        _: &str,
        _: &str,
    ) -> Result<Option<IndexHead>, RecordsError> {
        Err(unreachable())
    }

    async fn record_judged(
        &self,
        _: u64,
        _: u64,
        _: &str,
        _: &str,
        _: IndexBlobSource,
    ) -> Result<Option<IndexHead>, RecordsError> {
        Err(unreachable())
    }
}

/// Records whose database can't be reached: every call fails.
struct Unreachable;

fn unreachable() -> RecordsError {
    RecordsError::from(sqlx::Error::PoolTimedOut)
}

#[async_trait]
impl Records for Unreachable {
    async fn migrate(&self) -> Result<(), RecordsError> {
        Err(unreachable())
    }

    async fn accept(&self, _: &Acceptance<'_>) -> Result<bool, RecordsError> {
        Err(unreachable())
    }

    async fn acceptance(&self, _: u64, _: &str) -> Result<Option<Accepted>, RecordsError> {
        Err(unreachable())
    }

    async fn provenance_verified(&self, _: &[u8; 32]) -> Result<bool, RecordsError> {
        Err(unreachable())
    }

    async fn record_provenance_verified(&self, _: &[u8; 32]) -> Result<(), RecordsError> {
        Err(unreachable())
    }

    async fn slug_holders(&self) -> Result<HashMap<String, Holder>, RecordsError> {
        Err(unreachable())
    }

    async fn set_slug_holders(&self, _: &[HolderChange]) -> Result<(), RecordsError> {
        Err(unreachable())
    }

    async fn record_lapse(&self, _: &Lapse, _: OffsetDateTime) -> Result<(), RecordsError> {
        Err(unreachable())
    }

    async fn clear_pending(
        &self,
        _: u64,
        _: &str,
        _: &str,
    ) -> Result<Option<IndexHead>, RecordsError> {
        Err(unreachable())
    }

    async fn index_head(&self, _: u64, _: &str) -> Result<Option<IndexHead>, RecordsError> {
        Err(unreachable())
    }

    async fn record_pending(
        &self,
        _: u64,
        _: u64,
        _: &str,
        _: &str,
    ) -> Result<IndexHead, RecordsError> {
        Err(unreachable())
    }

    async fn record_committed(
        &self,
        _: u64,
        _: u64,
        _: &str,
        _: &str,
    ) -> Result<IndexHead, RecordsError> {
        Err(unreachable())
    }

    async fn promote_pending(
        &self,
        _: u64,
        _: &str,
        _: &str,
    ) -> Result<Option<IndexHead>, RecordsError> {
        Err(unreachable())
    }

    async fn record_judged(
        &self,
        _: u64,
        _: u64,
        _: &str,
        _: &str,
        _: IndexBlobSource,
    ) -> Result<Option<IndexHead>, RecordsError> {
        Err(unreachable())
    }
}

#[tokio::test]
async fn while_the_records_are_unreachable_discovery_fails_and_no_name_changes_hands() {
    let h = Harness::start().await;
    let served = h.state.tenants.by_org(h.org.id).unwrap().unwrap();
    let globex = h.fake.add_org("globex", "globex");
    h.fake.write_file(
        h.org.storage_repo,
        "privatecrates.toml",
        &settings("acme-2"),
    );

    let failed = h
        .state
        .tenants
        .discover(
            &h.state.gh,
            &h.state.blobs,
            &Unreachable,
            OffsetDateTime::now_utc(),
            &Scope::All,
        )
        .await;
    assert!(
        matches!(failed, Err(DiscoveryError::Records { .. })),
        "{failed:?}"
    );
    let kept = h.state.tenants.by_org(h.org.id).unwrap().unwrap();
    assert!(Arc::ptr_eq(&served, &kept), "the last known tenants serve");
    assert_eq!(kept.slug, "acme");
    assert!(h.state.tenants.by_org(globex.id).unwrap().is_none());
    assert_eq!(
        holder_orgs(h.state.terms.records()).await,
        HashMap::from([("acme".to_owned(), h.org.id)])
    );

    // A server starting while they are unreachable knows no tenants, rather than guessing who holds a name.
    let tenants = Tenants::default();
    let failed = tenants
        .discover(
            &h.state.gh,
            &h.state.blobs,
            &Unreachable,
            OffsetDateTime::now_utc(),
            &Scope::All,
        )
        .await;
    assert!(matches!(failed, Err(DiscoveryError::Records { .. })));
    assert_eq!(tenants.status(), Err(NotDiscovered::Failed));
}
