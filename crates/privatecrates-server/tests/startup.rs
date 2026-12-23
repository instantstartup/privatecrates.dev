//! Start-up's discovery: how widely it loads organisations, and the bound our Apps' own calls keep meanwhile.

mod common;

use common::Harness;
use privatecrates_server::github::APP_CALL_CONCURRENCY;
use std::time::Duration;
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
