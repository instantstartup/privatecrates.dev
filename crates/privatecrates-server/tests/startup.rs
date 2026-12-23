//! Start-up's discovery: how widely it loads organisations, and the bound our Apps' own calls keep meanwhile.

mod common;

use common::Harness;
use privatecrates_server::github::APP_CALL_CONCURRENCY;

/// Organisations loaded: several times both bounds, so that either one held too wide shows.
const ORGS: usize = 40;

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
    let release = async {
        mints.until_held(APP_CALL_CONCURRENCY).await;
        mints.release();
        loads.until_held(APP_CALL_CONCURRENCY + 1).await;
        loads.release();
    };

    let (discovered, ()) = tokio::join!(h.state.discover(), release);
    discovered.unwrap();

    assert_eq!(h.state.tenants.all().unwrap().len(), ORGS);
    let app = h.fake.peak_in_flight("/app/");
    assert_eq!(
        app, APP_CALL_CONCURRENCY,
        "App calls at once: the bound filled and never passed"
    );
    let tenants = h.fake.peak_in_flight("/installation/repositories");
    assert!(
        tenants > APP_CALL_CONCURRENCY,
        "only {tenants} organisations loading at once, no wider than the App's calls"
    );
}
