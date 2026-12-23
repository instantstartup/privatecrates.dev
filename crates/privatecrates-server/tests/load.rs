//! Load: how start-up, memory and GitHub calls grow with the organisations served, whether the server answers while it
//! discovers them, and SPEC §8's latency targets with no other load. Every size asserts it served what it was asked;
//! `load_small` and `load_many_crates` run with the suite and pin start-up's calls, never a time; the larger sizes are
//! ignored, run on demand, and each prints its row of one markdown table. docs/load-test.md says how to run them and
//! what each column measures.

mod common;

use std::{
    collections::BTreeMap,
    fmt::Write,
    time::{Duration, Instant},
};

use common::{Crate, Harness};
use privatecrates_common::{
    index::{self, IndexFile, IndexLine},
    sha256_hex,
    storage::{crate_asset_name, index_path, owner_path, release_tag},
};
use privatecrates_server::github::GitHubError;
use privatecrates_testkit::{FakeGitHub, Org, ratelimit::Principal};
use tokio::task::JoinHandle;

/// Requests in each latency measurement, or as many as the organisation has crates when it has fewer.
const SAMPLES: usize = 200;
/// Crates governed by each repository.
const CRATES_PER_REPO: usize = 5;
const VERSION: &str = "1.0.0";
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

/// The organisations served, the first of them `acme`, which the latencies are measured on; each has the same
/// members and crates.
struct Size {
    name: &'static str,
    orgs: usize,
    devs_per_org: u64,
    crates_per_org: usize,
    /// 5 MB publishes timed: each leaves its bytes in the fake.
    publishes: usize,
}

const SMALL: Size = Size {
    name: "10 orgs",
    orgs: 10,
    devs_per_org: 5,
    crates_per_org: 20,
    publishes: 2,
};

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

/// Requests sent one after another.
#[derive(Default)]
struct Timed {
    times: Vec<Duration>,
    statuses: BTreeMap<u16, usize>,
    /// The time the fake GitHub spent in its handlers meanwhile.
    fake: Duration,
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

fn crate_name(n: usize) -> String {
    format!("crate{n:05}")
}

/// Gives `org` its members and its crates as a registry holding them would have them: each crate's index file, owners
/// file and release written straight into the storage repository, so that start-up meets size, not publishing.
/// Answers the repositories governing the crates.
fn seed(fake: &FakeGitHub, org: &Org, size: &Size) -> Vec<u64> {
    fake.add_org_members(org, size.devs_per_org);
    let repos: Vec<u64> = (0..size.crates_per_org.div_ceil(CRATES_PER_REPO))
        .map(|r| fake.add_repo(org, &format!("lib{r}")))
        .collect();
    for n in 0..size.crates_per_org {
        let name = crate_name(n);
        let r = n / CRATES_PER_REPO;
        // Each owners file differs, so start-up fetches one blob per crate.
        let owner = format!(
            "# {name}\nrepository_id = {}\nrepository = \"{}/lib{r}\"\npublish_workflows = [\"release.yml\"]\n",
            repos[r], org.login
        );
        let bytes = format!("{}/{name}", org.login);
        let line = IndexLine {
            name: name.clone(),
            vers: VERSION.into(),
            deps: Vec::new(),
            cksum: sha256_hex(bytes.as_bytes()),
            features: BTreeMap::new(),
            yanked: false,
            links: None,
            v: None,
            features2: None,
            rust_version: None,
        };
        let mut file = IndexFile::default();
        file.append(&line);
        fake.write_file(org.storage_repo, &index_path(&name), &file.render());
        fake.write_file(org.storage_repo, &owner_path(&name), &owner);
        fake.add_release(
            org.storage_repo,
            &release_tag(&name, VERSION),
            &crate_asset_name(&name, VERSION),
            bytes.as_bytes(),
        );
    }
    repos
}

/// The process's resident memory in KiB, the fake GitHub's included: it runs in this process.
#[cfg(target_os = "linux")]
fn resident_kib() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let kib = status
        .lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))
        .expect("a VmRSS line");
    Some(kib.trim().trim_end_matches("kB").trim().parse().unwrap())
}

#[cfg(not(target_os = "linux"))]
fn resident_kib() -> Option<u64> {
    None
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

async fn timed(
    fake: &FakeGitHub,
    requests: impl IntoIterator<Item = reqwest::RequestBuilder>,
) -> Timed {
    let mut timed = Timed::default();
    let fake_before = fake.handler_time();
    for request in requests {
        let began = Instant::now();
        let response = request.send().await.unwrap();
        let status = response.status().as_u16();
        response.bytes().await.unwrap();
        timed.times.push(began.elapsed());
        *timed.statuses.entry(status).or_default() += 1;
    }
    timed.fake = fake.handler_time() - fake_before;
    timed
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
    let cold = timed(&h.fake, unread.iter().map(|n| read(n))).await;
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
    let publish = timed(&h.fake, publishes).await;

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

fn ms(d: Duration) -> String {
    format!("{:.1} ms", d.as_secs_f64() * 1000.0)
}

fn mib(kib: Option<u64>) -> String {
    kib.map_or_else(|| "n/a".into(), |k| (k / 1024).to_string())
}

impl Probe {
    fn cell(&self) -> String {
        let when = if self.during { "during" } else { "after" };
        format!("{} ({when})", self.status)
    }
}

impl Timed {
    /// The p50 and p99, the fake's handler time summed over the requests' time, and how many requests answered each
    /// status.
    fn cell(&self) -> String {
        let mut times = self.times.clone();
        times.sort();
        let Some(last) = times.len().checked_sub(1) else {
            return "none".into();
        };
        let total: Duration = times.iter().sum();
        let share = 100.0 * self.fake.as_secs_f64() / total.as_secs_f64();
        let statuses: Vec<String> = self
            .statuses
            .iter()
            .map(|(s, n)| format!("{n}×{s}"))
            .collect();
        format!(
            "{} / {} (fake {share:.0}%; {})",
            ms(times[last * 50 / 100]),
            ms(times[last * 99 / 100]),
            statuses.join(", ")
        )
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
    assert_eq!(row.cached.statuses, all(200, SAMPLES), "{table}");
    assert_eq!(row.cold.statuses, all(200, crates - 1), "{table}");
    assert_eq!(row.download.statuses, all(302, crates), "{table}");
    assert_eq!(row.publish.statuses, all(200, size.publishes), "{table}");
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
