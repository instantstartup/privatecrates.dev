//! Start-up's discovery: how widely it loads organisations, and the bound our Apps' own calls keep meanwhile.

mod common;

use std::time::Duration;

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
    // The delays only make calls overlap, as GitHub's latency does: the assertions count requests, not time. Each
    // organisation's first call after its token is slow enough that many organisations' are waiting at once.
    h.fake.slow_down("/app/", Duration::from_millis(20));
    h.fake
        .slow_down("/installation/repositories", Duration::from_millis(200));

    h.state.discover().await.unwrap();

    assert_eq!(h.state.tenants.all().unwrap().len(), ORGS);
    let app = h.fake.peak_in_flight("/app/");
    assert!(
        app <= APP_CALL_CONCURRENCY,
        "{app} App calls at once, past {APP_CALL_CONCURRENCY}"
    );
    let tenants = h.fake.peak_in_flight("/installation/repositories");
    assert!(
        tenants > APP_CALL_CONCURRENCY,
        "only {tenants} organisations loading at once, no wider than the App's calls"
    );
}
