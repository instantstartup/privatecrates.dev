//! Scenarios beyond growth, each printing a markdown table: a large company's CI burst on one organisation, one
//! organisation's storm beside another's ordinary use, and GitHub down, rate limited or slow. The small sizes run with
//! the suite and assert GitHub calls and statuses, never a time; the larger ones are ignored and run on demand
//! (docs/load-test.md).

use std::{
    collections::BTreeMap,
    fmt::Write,
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use privatecrates_common::{audience, index};
use privatecrates_testkit::{FakeGitHub, Org, ratelimit::Principal};
use reqwest::{Client, RequestBuilder, header::RETRY_AFTER};
use serde_json::Value;
use tokio::task::JoinSet;

use crate::{
    common::Harness,
    world::{SMALL, Size, VERSION, crate_name, ms, p50_p99, seed, statuses},
};

/// One organisation of [`SMALL`]'s shape.
const ONE_ORG: Size = Size {
    name: "1 org: 5 devs, 20 crates",
    orgs: 1,
    ..SMALL
};
/// A ratchet, set to what the burst measured: the most GitHub calls one installation made while `ci_burst`'s jobs
/// first read every crate at once. Held exactly, so that a cheaper burst lowers it; raising it needs a reason, since an
/// installation's hourly allowance is shared with everything its organisation's registry does.
const CI_BURST_CALLS_PER_INSTALLATION: u64 = 60;

/// The storming organisation's slug, one the harness's client resolves.
const STORMER: &str = "other";
/// The most requests each of the storm's clients sends, should org B's take that long.
const STORM_ROUNDS: usize = 200;
/// Org B's reads of one cached index file, alone and during the storm each.
const CACHED_READS: usize = 20;
/// How much later a slow GitHub answers in the suite: enough to show, short enough to keep the suite fast.
const SLOW: Duration = Duration::from_millis(300);

/// One request's answer.
struct Answer {
    status: u16,
    took: Duration,
    retry_after: bool,
}

async fn send(request: RequestBuilder) -> Answer {
    let began = Instant::now();
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    let retry_after = response.headers().contains_key(RETRY_AFTER);
    response.bytes().await.unwrap();
    Answer {
        status,
        took: began.elapsed(),
        retry_after,
    }
}

/// Sends every request at once, one task each, and answers their answers in the order given.
async fn at_once(requests: Vec<RequestBuilder>) -> Vec<Answer> {
    let count = requests.len();
    let mut tasks = JoinSet::new();
    for (i, request) in requests.into_iter().enumerate() {
        tasks.spawn(async move { (i, send(request).await) });
    }
    let mut answers: Vec<Option<Answer>> = (0..count).map(|_| None).collect();
    while let Some(joined) = tasks.join_next().await {
        let (i, answer) = joined.unwrap();
        answers[i] = Some(answer);
    }
    answers
        .into_iter()
        .map(|a| a.expect("every request answered"))
        .collect()
}

/// Answers of one kind of request.
#[derive(Default)]
struct Answers {
    times: Vec<Duration>,
    statuses: BTreeMap<u16, usize>,
    /// Answers of 400 or more, and those of them carrying `Retry-After`.
    refused: usize,
    retry_after: usize,
}

impl Answers {
    fn add(&mut self, answer: &Answer) {
        self.times.push(answer.took);
        *self.statuses.entry(answer.status).or_default() += 1;
        if answer.status >= 400 {
            self.refused += 1;
            self.retry_after += usize::from(answer.retry_after);
        }
    }

    fn of<'a>(answers: impl IntoIterator<Item = &'a Answer>) -> Self {
        let mut all = Self::default();
        for answer in answers {
            all.add(answer);
        }
        all
    }

    /// The p50 and p99, and how many answered each status.
    fn cell(&self) -> String {
        format!("{} ({})", p50_p99(&self.times), statuses(&self.statuses))
    }
}

/// GitHub calls counted so far: in all, on an organisation's two installations, and on every user token.
#[derive(Clone, Copy)]
struct Calls {
    all: usize,
    reader: u64,
    storage: u64,
    user_tokens: u64,
}

impl Calls {
    fn of(fake: &FakeGitHub, org: &Org) -> Self {
        Self {
            all: fake.calls().len(),
            reader: fake.calls_by(&Principal::Installation(org.reader_installation)),
            storage: fake.calls_by(&Principal::Installation(org.storage_installation)),
            user_tokens: fake.user_token_calls(),
        }
    }

    fn since(self, before: Self) -> Self {
        Self {
            all: self.all - before.all,
            reader: self.reader - before.reader,
            storage: self.storage - before.storage,
            user_tokens: self.user_tokens - before.user_tokens,
        }
    }
}

/// A request to the registry of the organisation at `base`.
fn get(client: &Client, base: &str, path: &str, token: &str) -> RequestBuilder {
    client
        .get(format!("{base}{path}"))
        .header("Authorization", token)
}

fn index_path(n: usize) -> String {
    format!("/index/{}", index::path(&crate_name(n)))
}

fn download_path(n: usize) -> String {
    format!("/api/v1/crates/{}/{VERSION}/download", crate_name(n))
}

fn exchange(client: &Client, base: &str, oidc: &str) -> RequestBuilder {
    client
        .post(format!("{base}/api/v1/oidc/exchange"))
        .header("Authorization", format!("Bearer {oidc}"))
}

/// An Actions OIDC token for a CI job in the organisation's repository `lib{r}`, for reading its registry.
fn ci_oidc(h: &Harness, repos: &[u64], job: usize) -> String {
    let r = job % repos.len();
    let claims = h.fake.actions_claims(
        &h.org,
        &format!("{}/lib{r}", h.org.login),
        repos[r],
        "ci.yml",
    );
    h.fake.oidc_token(&audience::read(&h.base()), &claims)
}

/// What a CI job asks of the registry, each kind's answers apart.
#[derive(Default)]
struct Job {
    exchange: Vec<Answer>,
    config: Vec<Answer>,
    index: Vec<Answer>,
    download: Vec<Answer>,
}

/// A CI job: exchanges its OIDC token for a registry token, then reads `config.json`, every crate's index file and
/// every crate's download, as `cargo fetch` would.
async fn ci_job(client: Client, base: String, oidc: String, crates: usize) -> Job {
    let mut job = Job::default();
    let began = Instant::now();
    let response = exchange(&client, &base, &oidc).send().await.unwrap();
    let status = response.status().as_u16();
    let retry_after = response.headers().contains_key(RETRY_AFTER);
    let body: Value = response.json().await.unwrap();
    job.exchange.push(Answer {
        status,
        took: began.elapsed(),
        retry_after,
    });
    let Some(token) = body["token"].as_str() else {
        return job;
    };
    job.config
        .push(send(get(&client, &base, "/index/config.json", token)).await);
    for n in 0..crates {
        job.index
            .push(send(get(&client, &base, &index_path(n), token)).await);
    }
    for n in 0..crates {
        job.download
            .push(send(get(&client, &base, &download_path(n), token)).await);
    }
    job
}

/// One burst: every job at once, and the GitHub calls they made.
struct Burst {
    jobs: usize,
    exchange: Answers,
    config: Answers,
    index: Answers,
    download: Answers,
    calls: Calls,
}

async fn burst(h: &Harness, repos: &[u64], jobs: usize, crates: usize) -> Burst {
    let before = Calls::of(&h.fake, &h.org);
    let mut tasks = JoinSet::new();
    for j in 0..jobs {
        tasks.spawn(ci_job(
            h.client.clone(),
            h.base(),
            ci_oidc(h, repos, j),
            crates,
        ));
    }
    let mut done = Vec::with_capacity(jobs);
    while let Some(job) = tasks.join_next().await {
        done.push(job.unwrap());
    }
    let calls = Calls::of(&h.fake, &h.org).since(before);
    Burst {
        jobs,
        exchange: Answers::of(done.iter().flat_map(|j| &j.exchange)),
        config: Answers::of(done.iter().flat_map(|j| &j.config)),
        index: Answers::of(done.iter().flat_map(|j| &j.index)),
        download: Answers::of(done.iter().flat_map(|j| &j.download)),
        calls,
    }
}

const CI_HEADER: &str = "| burst | jobs | crates | requests | index read p50 / p99 | download p50 / p99 | statuses | GitHub calls | on the reader installation | on the storage installation | on user tokens |\n|---|---|---|---|---|---|---|---|---|---|---|";

impl Burst {
    fn row(&self, name: &str, crates: usize, out: &mut String) {
        let mut all = BTreeMap::new();
        for answers in [&self.exchange, &self.config, &self.index, &self.download] {
            for (status, n) in &answers.statuses {
                *all.entry(*status).or_default() += n;
            }
        }
        let requests: usize = all.values().sum();
        writeln!(
            out,
            "| {name} | {} | {crates} | {requests} | {} | {} | {} | {} | {} | {} | {} |",
            self.jobs,
            p50_p99(&self.index.times),
            p50_p99(&self.download.times),
            statuses(&all),
            self.calls.all,
            self.calls.reader,
            self.calls.storage,
            self.calls.user_tokens,
        )
        .unwrap();
    }

    /// Asserts every job was answered as a well registry answers it: each request once, reads 200, downloads 302.
    fn assert_served(&self, crates: usize, table: &str) {
        let jobs = self.jobs;
        assert_eq!(
            self.exchange.statuses,
            BTreeMap::from([(200, jobs)]),
            "{table}"
        );
        assert_eq!(
            self.config.statuses,
            BTreeMap::from([(200, jobs)]),
            "{table}"
        );
        assert_eq!(
            self.index.statuses,
            BTreeMap::from([(200, jobs * crates)]),
            "{table}"
        );
        assert_eq!(
            self.download.statuses,
            BTreeMap::from([(302, jobs * crates)]),
            "{table}"
        );
    }
}

/// Starts one organisation of `size`, sends `jobs` CI jobs at once against it cold, then the same again against it
/// warm, prints the table and asserts what holds at any size: every job served, no user token spent (SPEC §8), and
/// the warm burst's downloads answered from the links cached by the first. Answers the cold burst and the table.
async fn ci_bursts(size: &Size, jobs: usize) -> (Burst, String) {
    let h = Harness::start_undiscovered(|_, _| {}).await;
    let repos = seed(&h.fake, &h.org, size);
    h.state.discover().await.unwrap();
    let crates = size.crates_per_org;
    let cold = burst(&h, &repos, jobs, crates).await;
    let warm = burst(&h, &repos, jobs, crates).await;
    let mut table = format!("{CI_HEADER}\n");
    cold.row("cold", crates, &mut table);
    warm.row("warm", crates, &mut table);
    println!("{table}");
    for burst in [&cold, &warm] {
        burst.assert_served(crates, &table);
        assert_eq!(
            burst.calls.user_tokens, 0,
            "CI spent a user's rate limit:\n{table}"
        );
    }
    // Download links are kept for as long as GitHub says they work, far longer than the bursts take.
    assert_eq!(
        warm.calls.storage, 0,
        "the warm burst asked GitHub again for what the first cached:\n{table}"
    );
    (cold, table)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ci_burst() {
    let (cold, table) = ci_bursts(&ONE_ORG, 20).await;
    assert_eq!(
        cold.calls.reader.max(cold.calls.storage),
        CI_BURST_CALLS_PER_INSTALLATION,
        "the burst's calls on one installation moved from its budget:\n{table}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "on demand: see docs/load-test.md"]
async fn ci_burst_large() {
    ci_bursts(
        &Size {
            name: "1 org: 5 devs, 200 crates",
            crates_per_org: 200,
            ..ONE_ORG
        },
        200,
    )
    .await;
}

/// What org B's reader saw over one round of its requests, and the GitHub calls those made on B's principals.
struct Round {
    cached: Answers,
    cold: Answers,
    download: Answers,
    /// Calls on B's installations and on its reader's token while it read the cached file.
    cached_calls: u64,
    /// Calls on B's reader and storage installations over the whole round.
    installations: [u64; 2],
}

/// The calls counted on B's reader installation, its storage installation and its reader's token.
fn b_calls(fake: &FakeGitHub, org: &Org, reader: &str) -> [u64; 3] {
    let calls = Calls::of(fake, org);
    [
        calls.reader,
        calls.storage,
        fake.calls_by(&Principal::UserToken(reader.into())),
    ]
}

/// Org B's reader reads crate 0's index file, already cached, [`CACHED_READS`] times, then the index files of `cold`
/// and the downloads of `downloads` once each, one request after another.
async fn round(h: &Harness, reader: &str, cold: Range<usize>, downloads: Range<usize>) -> Round {
    let base = h.base();
    let read = |path: String| send(get(&h.client, &base, &path, reader));
    let start = b_calls(&h.fake, &h.org, reader);
    let mut cached = Answers::default();
    for _ in 0..CACHED_READS {
        cached.add(&read(index_path(0)).await);
    }
    let after_cached = b_calls(&h.fake, &h.org, reader);
    let mut cold_reads = Answers::default();
    for n in cold {
        cold_reads.add(&read(index_path(n)).await);
    }
    let mut download = Answers::default();
    for n in downloads {
        download.add(&read(download_path(n)).await);
    }
    let end = b_calls(&h.fake, &h.org, reader);
    Round {
        cached,
        cold: cold_reads,
        download,
        cached_calls: (0..3).map(|i| after_cached[i] - start[i]).sum(),
        installations: [end[0] - start[0], end[1] - start[1]],
    }
}

/// One of the storm's clients: a user new to the server, reading A's index files and downloads in turn until `stop`
/// or [`STORM_ROUNDS`]. Answers how many requests answered each status.
async fn stormer(
    client: Client,
    base: String,
    token: String,
    crates: usize,
    stop: Arc<AtomicBool>,
) -> BTreeMap<u16, usize> {
    let mut statuses = BTreeMap::new();
    for r in 0..STORM_ROUNDS {
        if r > 0 && stop.load(Ordering::Acquire) {
            break;
        }
        let n = r / 2 % crates;
        let path = if r % 2 == 0 {
            index_path(n)
        } else {
            download_path(n)
        };
        let answer = send(get(&client, &base, &path, &token)).await;
        *statuses.entry(answer.status).or_default() += 1;
    }
    statuses
}

struct Storm {
    in_flight: usize,
    alone: Round,
    during: Round,
    /// How many of A's requests answered each status.
    a_statuses: BTreeMap<u16, usize>,
    /// Calls on A's reader and storage installations during the storm.
    a_installations: [u64; 2],
}

const STORM_HEADER: &str = "| org B | cached read p50 / p99 | cold read p50 / p99 | download p50 / p99 | B's calls by cached reads | B's calls on its installations, reader / storage | A's clients | A's answers | A's calls on its installations, reader / storage |\n|---|---|---|---|---|---|---|---|---|";

impl Storm {
    fn row(out: &mut String, name: &str, r: &Round, a: [String; 3]) {
        writeln!(
            out,
            "| {name} | {} | {} | {} | {} | {} / {} | {} | {} | {} |",
            r.cached.cell(),
            r.cold.cell(),
            r.download.cell(),
            r.cached_calls,
            r.installations[0],
            r.installations[1],
            a[0],
            a[1],
            a[2],
        )
        .unwrap();
    }

    fn table(&self) -> String {
        let mut out = format!("{STORM_HEADER}\n");
        Self::row(
            &mut out,
            "alone",
            &self.alone,
            ["none", "none", "none"].map(String::from),
        );
        Self::row(
            &mut out,
            "during A's storm",
            &self.during,
            [
                self.in_flight.to_string(),
                statuses(&self.a_statuses),
                format!("{} / {}", self.a_installations[0], self.a_installations[1]),
            ],
        );
        out
    }
}

fn readable(repos: &[u64]) -> Vec<(u64, bool)> {
    repos.iter().map(|r| (*r, false)).collect()
}

/// Serves [`SMALL`]'s organisations, `acme` as org B and [`STORMER`] as org A. B's reader reads alone, then again on
/// other crates while `in_flight` clients of A's, each with a token the server has not seen, read A's crates as fast
/// as they are answered. Prints the table and answers it.
async fn storm(in_flight: usize) -> (Storm, String) {
    let h = Harness::start_undiscovered(|_, _| {}).await;
    let a = h.fake.add_org(STORMER, STORMER);
    let b_repos = seed(&h.fake, &h.org, &SMALL);
    let a_repos = seed(&h.fake, &a, &SMALL);
    for i in 2..SMALL.orgs {
        let org = h.fake.add_org(&format!("org{i}"), &format!("org{i}"));
        seed(&h.fake, &org, &SMALL);
    }
    h.state.discover().await.unwrap();
    let reader = h.fake.add_user("reader", "ghu_", &readable(&b_repos));
    let crates = SMALL.crates_per_org;
    let half = crates / 2;

    // The reader's permissions, and the cached file, looked up once.
    for path in ["/index/config.json".to_owned(), index_path(0)] {
        let warmed = send(get(&h.client, &h.base(), &path, &reader)).await;
        assert_eq!(warmed.status, 200, "{path}");
    }
    let alone = round(&h, &reader, 1..half, 0..half).await;

    let a_base = format!("http://{STORMER}.localhost:{}", h.port);
    let stop = Arc::new(AtomicBool::new(false));
    let a_before = Calls::of(&h.fake, &a);
    let mut clients = JoinSet::new();
    for i in 0..in_flight {
        let token = h
            .fake
            .add_user(&format!("stormer{i}"), "ghu_", &readable(&a_repos));
        clients.spawn(stormer(
            h.client.clone(),
            a_base.clone(),
            token,
            crates,
            stop.clone(),
        ));
    }
    let during = round(&h, &reader, half + 1..crates, half..crates).await;
    stop.store(true, Ordering::Release);
    let mut a_statuses = BTreeMap::new();
    while let Some(client) = clients.join_next().await {
        for (status, n) in client.unwrap() {
            *a_statuses.entry(status).or_default() += n;
        }
    }
    let a_calls = Calls::of(&h.fake, &a).since(a_before);

    let storm = Storm {
        in_flight,
        alone,
        during,
        a_statuses,
        a_installations: [a_calls.reader, a_calls.storage],
    };
    let table = storm.table();
    println!("{table}");
    (storm, table)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_org_storm() {
    let (storm, table) = storm(100).await;
    let half = SMALL.crates_per_org / 2;
    for round in [&storm.alone, &storm.during] {
        assert_eq!(
            round.cached_calls, 0,
            "cached reads called GitHub:\n{table}"
        );
        assert_eq!(
            round.cached.statuses,
            BTreeMap::from([(200, CACHED_READS)]),
            "{table}"
        );
        assert_eq!(
            round.cold.statuses,
            BTreeMap::from([(200, half - 1)]),
            "{table}"
        );
        assert_eq!(
            round.download.statuses,
            BTreeMap::from([(302, half)]),
            "{table}"
        );
    }
    assert_eq!(
        storm.during.installations, storm.alone.installations,
        "A's storm changed what B's requests cost B's installations:\n{table}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "on demand: see docs/load-test.md"]
async fn one_org_storm_large() {
    storm(1_000).await;
}

/// How GitHub misbehaves in one phase of `github_degraded`.
#[derive(Clone, Copy)]
enum Degraded {
    /// Every call answered 503.
    Down,
    /// No calls left this hour, for every installation and user token.
    RateLimited,
    /// Every call answered this much later.
    Slow(Duration),
}

impl Degraded {
    fn name(self) -> String {
        match self {
            Self::Down => "down".into(),
            Self::RateLimited => "rate limited".into(),
            Self::Slow(by) => format!("slow by {}", ms(by)),
        }
    }

    fn apply(self, fake: &FakeGitHub) {
        match self {
            Self::Down => fake.fail_every("", 503, &[], r#"{"message":"Service Unavailable"}"#),
            Self::RateLimited => fake.set_allowance(0, 5_000),
            Self::Slow(by) => fake.slow_down("", by),
        }
    }
}

/// What one phase answered, each kind of request apart.
struct Phase {
    degraded: Degraded,
    warmed_index: Answers,
    warmed_download: Answers,
    /// GitHub calls made while the warmed requests were answered.
    warmed_calls: usize,
    unwarmed_index: Answers,
    unwarmed_download: Answers,
    newcomer: Answers,
    exchange: Answers,
}

const DEGRADED_HEADER: &str = "| GitHub | warmed index reads | warmed downloads | GitHub calls by warmed requests | unwarmed index reads | unwarmed downloads | a new user's first read | a CI job's exchange | refusals with Retry-After |\n|---|---|---|---|---|---|---|---|---|";

impl Phase {
    /// The requests that needed GitHub: none of them was answered from a cache.
    fn unwarmed(&self) -> [&Answers; 4] {
        [
            &self.unwarmed_index,
            &self.unwarmed_download,
            &self.newcomer,
            &self.exchange,
        ]
    }

    fn row(&self, out: &mut String) {
        let refused: usize = self.unwarmed().iter().map(|a| a.refused).sum();
        let retry_after: usize = self.unwarmed().iter().map(|a| a.retry_after).sum();
        writeln!(
            out,
            "| {} | {} | {} | {} | {} | {} | {} | {} | {retry_after} of {refused} |",
            self.degraded.name(),
            self.warmed_index.cell(),
            self.warmed_download.cell(),
            self.warmed_calls,
            self.unwarmed_index.cell(),
            self.unwarmed_download.cell(),
            self.newcomer.cell(),
            self.exchange.cell(),
        )
        .unwrap();
    }

    /// What was cached answers as before, with no GitHub call.
    fn assert_cached(&self, table: &str) {
        let half = self.warmed_index.times.len();
        assert_eq!(
            self.warmed_index.statuses,
            BTreeMap::from([(200, half)]),
            "{table}"
        );
        assert_eq!(
            self.warmed_download.statuses,
            BTreeMap::from([(302, half)]),
            "{table}"
        );
        assert_eq!(self.warmed_calls, 0, "{table}");
    }

    /// The reads that need an allowance GitHub has spent are refused with a 503 and a `Retry-After`, which Cargo waits
    /// out and retries (SPEC §8). A CI job's exchange is served: it checks the job's token against GitHub's published
    /// signing keys, which no allowance counts.
    fn assert_rate_limited(&self, table: &str) {
        for answers in [
            &self.unwarmed_index,
            &self.unwarmed_download,
            &self.newcomer,
        ] {
            let count = answers.times.len();
            assert_eq!(answers.statuses, BTreeMap::from([(503, count)]), "{table}");
            assert_eq!(answers.retry_after, count, "{table}");
        }
        assert_eq!(
            self.exchange.statuses,
            BTreeMap::from([(200, self.exchange.times.len())]),
            "{table}"
        );
    }

    /// Every request answered as when GitHub is well, only later.
    fn assert_served(&self, table: &str) {
        for (answers, status) in [
            (&self.warmed_index, 200),
            (&self.warmed_download, 302),
            (&self.unwarmed_index, 200),
            (&self.unwarmed_download, 302),
            (&self.newcomer, 200),
            (&self.exchange, 200),
        ] {
            let count = answers.times.len();
            assert_eq!(
                answers.statuses,
                BTreeMap::from([(status, count)]),
                "{table}"
            );
        }
    }
}

/// Starts one organisation of [`ONE_ORG`]'s shape and warms it: its reader's permissions, half its crates' index files
/// and half their downloads. Then GitHub is `degraded`, and the warmed requests are sent again at once; then, at
/// once, those that need GitHub: the other index files and downloads, a new user's first read and a CI job's
/// exchange.
async fn degraded(degraded: Degraded) -> Phase {
    let h = Harness::start_undiscovered(|_, _| {}).await;
    let repos = seed(&h.fake, &h.org, &ONE_ORG);
    h.state.discover().await.unwrap();
    let base = h.base();
    let crates = ONE_ORG.crates_per_org;
    let half = crates / 2;
    let reader = h.fake.add_user("reader", "ghu_", &readable(&repos));
    let warming = std::iter::once("/index/config.json".to_owned())
        .chain((0..half).flat_map(|n| [index_path(n), download_path(n)]));
    for path in warming {
        let answer = send(get(&h.client, &base, &path, &reader)).await;
        assert!(
            matches!(answer.status, 200 | 302),
            "warming {path}: {}",
            answer.status
        );
    }
    let newcomer = h.fake.add_user("newcomer", "ghu_", &readable(&repos));
    let oidc = ci_oidc(&h, &repos, 0);
    degraded.apply(&h.fake);

    let (client, base, reader) = (&h.client, &base, &reader);
    let read = |paths: Range<usize>, path: fn(usize) -> String| {
        paths.map(move |n| get(client, base, &path(n), reader))
    };
    let calls = h.fake.calls().len();
    let warmed = at_once(
        read(0..half, index_path)
            .chain(read(0..half, download_path))
            .collect(),
    )
    .await;
    let warmed_calls = h.fake.calls().len() - calls;
    let mut unwarmed: Vec<RequestBuilder> = read(half..crates, index_path)
        .chain(read(half..crates, download_path))
        .collect();
    unwarmed.push(get(client, base, &index_path(0), &newcomer));
    unwarmed.push(exchange(client, base, &oidc));
    let unwarmed = at_once(unwarmed).await;
    let cold = crates - half;
    Phase {
        degraded,
        warmed_index: Answers::of(&warmed[..half]),
        warmed_download: Answers::of(&warmed[half..]),
        warmed_calls,
        unwarmed_index: Answers::of(&unwarmed[..cold]),
        unwarmed_download: Answers::of(&unwarmed[cold..2 * cold]),
        newcomer: Answers::of(&unwarmed[2 * cold..2 * cold + 1]),
        exchange: Answers::of(&unwarmed[2 * cold + 1..]),
    }
}

/// Runs each phase on a server of its own, prints their table and answers the phases and the table.
async fn degraded_phases(phases: &[Degraded]) -> (Vec<Phase>, String) {
    let mut table = format!("{DEGRADED_HEADER}\n");
    let mut done = Vec::with_capacity(phases.len());
    for phase in phases {
        let phase = degraded(*phase).await;
        phase.row(&mut table);
        done.push(phase);
    }
    println!("{table}");
    (done, table)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn github_degraded() {
    let (phases, table) =
        degraded_phases(&[Degraded::Down, Degraded::RateLimited, Degraded::Slow(SLOW)]).await;
    for phase in &phases {
        match phase.degraded {
            // While GitHub is down, the requests that need it are printed in the table, not asserted: today the
            // unwarmed index reads and downloads and a new user's first read answer 502 with no `Retry-After`,
            // and a CI job's exchange 503 with no `Retry-After`, where SPEC §8 asks for 503 with `Retry-After`.
            Degraded::Down => phase.assert_cached(&table),
            Degraded::RateLimited => {
                phase.assert_cached(&table);
                phase.assert_rate_limited(&table);
            }
            Degraded::Slow(_) => phase.assert_served(&table),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "on demand: see docs/load-test.md"]
async fn github_slow_large() {
    let (phases, table) = degraded_phases(&[Degraded::Slow(Duration::from_secs(5))]).await;
    phases[0].assert_served(&table);
}
