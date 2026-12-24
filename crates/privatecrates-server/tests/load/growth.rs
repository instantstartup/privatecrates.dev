//! How start-up, memory and GitHub calls grow with the organisations served, whether the server answers while it
//! discovers them, and SPEC §8's latency targets with no other load.

use std::{
    collections::BTreeMap,
    fmt::Write,
    time::{Duration, Instant},
};

use privatecrates_common::index;
use privatecrates_server::github::GitHubError;
use privatecrates_testkit::ratelimit::Principal;
use tokio::task::JoinHandle;

use crate::{
    common::{Crate, Harness},
    world::{SMALL, Size, Timed, VERSION, crate_name, mib, ms, resident_kib, seed, timed},
};

/// Requests in each latency measurement, or as many as the organisation has crates when it has fewer.
const SAMPLES: usize = 200;
const PUBLISH_BYTES: usize = 5_000_000;
/// Longer than any size takes: a start-up still running then is reported, not waited on.
const DISCOVERY_DEADLINE: Duration = Duration::from_secs(30 * 60);
/// A ratchet, set to what start-up measured: the most GitHub calls one installation made at `load_small`'s start-up.
/// Held exactly, so that a cheaper start-up lowers it; raising it needs a reason, since an installation's hourly
/// allowance is shared with everything its organisation's registry does.
const STARTUP_CALLS_PER_INSTALLATION: u64 = 23;
/// The same ratchet for `load_many_crates`, whose start-up reads its owners files from one archive of the storage
/// repository. It may not pass [`STARTUP_CALLS_PER_INSTALLATION`]: start-up's calls don't grow with crates.
const MANY_CRATES_STARTUP_CALLS_PER_INSTALLATION: u64 = 3;
const _: () = assert!(
    MANY_CRATES_STARTUP_CALLS_PER_INSTALLATION <= STARTUP_CALLS_PER_INSTALLATION,
    "more crates may not cost more start-up calls on one installation"
);

/// How long each GitHub call takes when start-up is measured with GitHub's latency: its REST API answers in roughly
/// 100 to 300 ms at the median.
const GITHUB_LATENCY: Duration = Duration::from_millis(150);

fn orgs(name: &'static str, orgs: usize) -> Size {
    Size {
        name,
        orgs,
        publishes: 10,
        ..SMALL
    }
}

/// What one request answered while the first discovery ran.
struct Probe {
    status: u16,
    /// Whether discovery was still running when the answer came.
    during: bool,
}

struct Row {
    size: &'static str,
    /// `None` when it was still running at [`DISCOVERY_DEADLINE`].
    discovered: Option<Result<(), GitHubError>>,
    startup: Duration,
    calls: usize,
    most_per_installation: u64,
    /// Resident memory in KiB before seeding, once seeded, and once started.
    resident: [Option<u64>; 3],
    healthz: Probe,
    index_read: Probe,
    cached: Timed,
    cold: Timed,
    download: Timed,
    publish: Timed,
    cached_calls: usize,
}

async fn probe(
    request: reqwest::RequestBuilder,
    discovery: &JoinHandle<Result<(), GitHubError>>,
) -> Probe {
    let status = request.send().await.unwrap().status().as_u16();
    Probe {
        status,
        during: !discovery.is_finished(),
    }
}

async fn measure(size: &Size) -> Row {
    let h =
        Harness::start_undiscovered(|_, config| config.max_crate_bytes = 2 * PUBLISH_BYTES).await;
    let before = resident_kib();
    let mut orgs = vec![h.org.clone()];
    orgs.extend((1..size.orgs).map(|i| h.fake.add_org(&format!("org{i}"), &format!("org{i}"))));
    let readable: Vec<(u64, bool)> = seed(&h.fake, &h.org, size)
        .into_iter()
        .map(|repo| (repo, false))
        .collect();
    for org in &orgs[1..] {
        seed(&h.fake, org, size);
    }
    let seeded = resident_kib();
    let reader = h.fake.add_user("reader", "ghu_", &readable);
    let names: Vec<String> = (0..size.crates_per_org.min(SAMPLES))
        .map(crate_name)
        .collect();
    let read = |name: &str| {
        h.client
            .get(h.url(&format!("/index/{}", index::path(name))))
            .header("Authorization", &reader)
    };

    h.fake.clear_calls();
    let began = Instant::now();
    let state = h.state.clone();
    let discovery = tokio::spawn(async move { state.discover().await });
    let healthz = probe(h.client.get(h.apex("/healthz")), &discovery).await;
    // Read by the probe, which may answer once discovery is done and cache it: it stays out of the cold reads.
    let (probed, unread) = names.split_first().expect("crates to read");
    let index_read = probe(read(probed), &discovery).await;
    let discovered = tokio::time::timeout(DISCOVERY_DEADLINE, discovery)
        .await
        .ok()
        .map(|joined| joined.unwrap());
    let startup = began.elapsed();
    let calls = h.fake.calls().len();
    let most_per_installation = orgs
        .iter()
        .flat_map(|o| [o.reader_installation, o.storage_installation])
        .map(|i| h.fake.calls_by(&Principal::Installation(i)))
        .max()
        .unwrap();
    let started = resident_kib();

    // The reader's permissions, looked up once, so that the reads below time the index alone.
    h.get("/index/config.json", Some(&reader)).await;
    eprintln!(
        "DIAG after discovery: since start {:?}, calls by storage {}",
        began.elapsed(),
        h.fake
            .calls_by(&Principal::Installation(h.org.storage_installation))
    );
    h.fake.clear_calls();
    let cold = timed(&h.fake, unread.iter().map(|n| read(n))).await;
    eprintln!(
        "DIAG cold: since start {:?}, calls by storage {}, calls {}",
        began.elapsed(),
        h.fake
            .calls_by(&Principal::Installation(h.org.storage_installation)),
        h.fake.calls().len()
    );
    read(probed).send().await.unwrap().bytes().await.unwrap();
    let calls_before = h.fake.calls().len();
    let cached = timed(&h.fake, (0..SAMPLES).map(|_| read(probed))).await;
    let cached_calls = h.fake.calls().len() - calls_before;
    let download = timed(
        &h.fake,
        names.iter().map(|n| {
            h.client
                .get(h.url(&format!("/api/v1/crates/{n}/{VERSION}/download")))
                .header("Authorization", &reader)
        }),
    )
    .await;
    eprintln!(
        "DIAG download: since start {:?}, calls by storage {}, calls since cached {}: {:?}",
        began.elapsed(),
        h.fake
            .calls_by(&Principal::Installation(h.org.storage_installation)),
        h.fake.calls().len() - calls_before,
        h.fake.calls().iter().rev().take(6).collect::<Vec<_>>()
    );

    let big = h.repo("big");
    let publishes: Vec<_> = (0..size.publishes)
        .map(|i| {
            let mut krate = Crate::new("big", &format!("1.0.{i}"), "acme/big").stored();
            krate.extra = "x".repeat(PUBLISH_BYTES);
            let token = h.publish_token("acme/big", big, "release.yml", &krate);
            h.client
                .put(h.url("/api/v1/crates/new"))
                .header("Authorization", token)
                .body(krate.body())
        })
        .collect();
    let storage = Principal::Installation(h.org.storage_installation);
    let reader_i = Principal::Installation(h.org.reader_installation);
    eprintln!(
        "DIAG before publishes: since start {:?}, storage calls {}, reader calls {}",
        began.elapsed(),
        h.fake.calls_by(&storage),
        h.fake.calls_by(&reader_i)
    );
    let mut publish = crate::world::Timed::default();
    for (i, request) in publishes.into_iter().enumerate() {
        h.fake.clear_calls();
        let storage_before = h.fake.calls_by(&storage);
        let (answer, body) = crate::world::send_for_body(request).await;
        eprintln!(
            "DIAG publish {i}: {} after {:?} retry_after={} storage calls {} body={} calls={:?}",
            answer.status,
            answer.took,
            answer.retry_after,
            h.fake.calls_by(&storage) - storage_before,
            String::from_utf8_lossy(&body),
            h.fake.calls()
        );
        publish.answers.add(&answer);
    }

    Row {
        size: size.name,
        discovered,
        startup,
        calls,
        most_per_installation,
        resident: [before, seeded, started],
        healthz,
        index_read,
        cached,
        cold,
        download,
        publish,
        cached_calls,
    }
}

impl Probe {
    fn cell(&self) -> String {
        let when = if self.during { "during" } else { "after" };
        format!("{} ({when})", self.status)
    }
}

const HEADER: &str = "| size | start-up | GitHub calls | most on one installation | memory MiB: before / seeded / started | /healthz at start-up | index read at start-up | cached read p50 / p99 | cold read p50 / p99 | download p50 / p99 | 5 MB publish p50 / p99 | calls by cached reads |\n|---|---|---|---|---|---|---|---|---|---|---|---|";

fn table(row: &Row) -> String {
    let startup = match &row.discovered {
        Some(Ok(())) => ms(row.startup),
        Some(Err(e)) => format!("failed after {}: {e}", ms(row.startup)),
        None => format!("still running after {}", ms(row.startup)),
    };
    let mut out = format!("{HEADER}\n");
    writeln!(
        out,
        "| {} | {startup} | {} | {} | {} / {} / {} | {} | {} | {} | {} | {} | {} | {} |",
        row.size,
        row.calls,
        row.most_per_installation,
        mib(row.resident[0]),
        mib(row.resident[1]),
        mib(row.resident[2]),
        row.healthz.cell(),
        row.index_read.cell(),
        row.cached.cell(),
        row.cold.cell(),
        row.download.cell(),
        row.publish.cell(),
        row.cached_calls,
    )
    .unwrap();
    out
}

/// Measures `size`, prints its row and asserts that it served: discovery ended without error, every request answered
/// the status expected, and cached reads made no GitHub call (SPEC §8). Answers the row and its table.
async fn run(size: &Size) -> (Row, String) {
    let row = measure(size).await;
    let table = table(&row);
    println!("{table}");
    assert!(matches!(row.discovered, Some(Ok(()))), "{table}");
    assert_eq!(row.cached_calls, 0, "{table}");
    let all = |status: u16, n: usize| BTreeMap::from([(status, n)]);
    let crates = size.crates_per_org.min(SAMPLES);
    assert_eq!(row.cached.answers.statuses, all(200, SAMPLES), "{table}");
    assert_eq!(row.cold.answers.statuses, all(200, crates - 1), "{table}");
    assert_eq!(row.download.answers.statuses, all(302, crates), "{table}");
    assert_eq!(
        row.publish.answers.statuses,
        all(200, size.publishes),
        "{table}"
    );
    (row, table)
}

const STARTUP_HEADER: &str = "| size | GitHub latency | organisations at once | App calls at once | start-up | per organisation | GitHub calls | App calls |\n|---|---|---|---|---|---|---|---|";

/// Times the first discovery of `size` alone, with every GitHub call taking [`GITHUB_LATENCY`], prints its row and
/// asserts it found every organisation; answers its GitHub calls and how many of those were App calls. The latencies
/// of [`run`] are left out: with GitHub's latency they would time the fake's delay.
async fn startup_with_latency(size: &Size) -> (usize, usize) {
    let h = Harness::start_undiscovered(|_, _| {}).await;
    let mut orgs = vec![h.org.clone()];
    orgs.extend((1..size.orgs).map(|i| h.fake.add_org(&format!("org{i}"), &format!("org{i}"))));
    for org in &orgs {
        seed(&h.fake, org, size);
    }
    // Every path holds a `/`.
    h.fake.slow_down("/", GITHUB_LATENCY);
    h.fake.clear_calls();
    let began = Instant::now();
    let discovered = tokio::time::timeout(DISCOVERY_DEADLINE, h.state.discover()).await;
    let startup = began.elapsed();
    let calls = h.fake.calls();
    let app_calls = calls.iter().filter(|c| c.contains(" /app/")).count();
    let row = format!(
        "{STARTUP_HEADER}\n| {} | {} | {} | {} | {} | {} | {} | {app_calls} |",
        size.name,
        ms(GITHUB_LATENCY),
        h.fake.peak_in_flight("/installation/repositories"),
        h.fake.peak_in_flight("/app/"),
        ms(startup),
        ms(startup / u32::try_from(size.orgs).unwrap()),
        calls.len(),
    );
    println!("{row}");
    assert!(matches!(discovered, Ok(Ok(()))), "{row}");
    assert_eq!(h.state.tenants.all().unwrap().len(), size.orgs, "{row}");
    (calls.len(), app_calls)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn startup_64_with_latency() {
    // Held exactly, as the per-installation ratchets are: a wider start-up may not make more calls, and the App's
    // are one token mint per organisation and one page of each installation list.
    assert_eq!(
        startup_with_latency(&orgs("64 orgs", 64)).await,
        (1_538, 66),
        "start-up's (GitHub calls, App calls) moved"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "on demand: see docs/load-test.md"]
async fn startup_1000_with_latency() {
    startup_with_latency(&orgs("1,000 orgs", 1_000)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn load_small() {
    let (row, table) = run(&SMALL).await;
    assert_eq!(
        row.most_per_installation, STARTUP_CALLS_PER_INSTALLATION,
        "start-up's calls on one installation moved from its budget:\n{table}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn load_many_crates() {
    let (row, table) = run(&Size {
        name: "1 org: 5 devs, 1,000 crates",
        orgs: 1,
        crates_per_org: 1_000,
        ..SMALL
    })
    .await;
    assert_eq!(
        row.most_per_installation, MANY_CRATES_STARTUP_CALLS_PER_INSTALLATION,
        "start-up's calls on one installation moved from its budget:\n{table}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "on demand: see docs/load-test.md"]
async fn load_100() {
    run(&orgs("100 orgs", 100)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "on demand: see docs/load-test.md"]
async fn load_1000() {
    run(&orgs("1,000 orgs", 1_000)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "on demand: see docs/load-test.md"]
async fn load_10000() {
    run(&orgs("10,000 orgs", 10_000)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "on demand: see docs/load-test.md"]
async fn load_one_large_org() {
    run(&Size {
        name: "1 org: 1,000 devs, 5,000 crates",
        orgs: 1,
        devs_per_org: 1_000,
        crates_per_org: 5_000,
        publishes: 10,
    })
    .await;
}
