//! Scenarios beyond growth, each printing a markdown table: a large company's CI burst on one organisation. The small
//! sizes run with the suite and assert GitHub calls and statuses, never a time; the larger ones are ignored and run on
//! demand (docs/load-test.md).

use std::{
    collections::BTreeMap,
    fmt::Write,
    time::{Duration, Instant},
};

use privatecrates_common::{audience, index};
use privatecrates_testkit::{FakeGitHub, Org, ratelimit::Principal};
use reqwest::{Client, RequestBuilder, header::RETRY_AFTER};
use serde_json::Value;
use tokio::task::JoinSet;

use crate::{
    common::Harness,
    world::{SMALL, Size, VERSION, crate_name, p50_p99, seed, statuses},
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
const CI_BURST_CALLS_PER_INSTALLATION: u64 = 0;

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
