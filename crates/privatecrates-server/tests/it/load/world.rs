//! The world every load test serves: organisations seeded straight into the fake GitHub, and requests timed against
//! the server.

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use bytes::Bytes;
use privatecrates_common::{
    index::{IndexFile, IndexLine},
    sha256_hex,
    storage::{crate_asset_name, index_path, owner_path, release_tag},
};
use privatecrates_server::records::IndexBlobSource;
use privatecrates_testkit::{FakeGitHub, Org};

use crate::common::Harness;
use reqwest::{RequestBuilder, header::RETRY_AFTER};

/// Crates governed by each repository.
const CRATES_PER_REPO: usize = 5;
pub const VERSION: &str = "1.0.0";

/// The organisations served, the first of them `acme`, which the latencies are measured on; each has the same
/// members and crates.
pub struct Size {
    pub name: &'static str,
    pub orgs: usize,
    pub devs_per_org: u64,
    pub crates_per_org: usize,
    /// 5 MB publishes timed: each leaves its bytes in the fake.
    pub publishes: usize,
}

pub const SMALL: Size = Size {
    name: "10 orgs",
    orgs: 10,
    devs_per_org: 5,
    crates_per_org: 20,
    publishes: 2,
};

/// One request's answer.
pub struct Answer {
    pub status: u16,
    pub took: Duration,
    pub retry_after: bool,
}

/// Sends `request` and reads its whole body, timing both. Answers the answer and the body.
pub async fn send_for_body(request: RequestBuilder) -> (Answer, Bytes) {
    let began = Instant::now();
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    let retry_after = response.headers().contains_key(RETRY_AFTER);
    let body = response.bytes().await.unwrap();
    let answer = Answer {
        status,
        took: began.elapsed(),
        retry_after,
    };
    (answer, body)
}

/// Sends `request`, reading and dropping its body; see [`send_for_body`].
pub async fn send(request: RequestBuilder) -> Answer {
    send_for_body(request).await.0
}

/// Answers of one kind of request.
#[derive(Default)]
pub struct Answers {
    pub times: Vec<Duration>,
    pub statuses: BTreeMap<u16, usize>,
    /// Answers of 400 or more.
    pub refused: usize,
    /// Those of them carrying `Retry-After`.
    pub retry_after: usize,
}

impl Answers {
    pub fn add(&mut self, answer: &Answer) {
        self.times.push(answer.took);
        *self.statuses.entry(answer.status).or_default() += 1;
        if answer.status >= 400 {
            self.refused += 1;
            self.retry_after += usize::from(answer.retry_after);
        }
    }

    pub fn of<'a>(answers: impl IntoIterator<Item = &'a Answer>) -> Self {
        let mut all = Self::default();
        for answer in answers {
            all.add(answer);
        }
        all
    }

    /// The p50 and p99, and how many answered each status.
    pub fn cell(&self) -> String {
        format!("{} ({})", p50_p99(&self.times), statuses(&self.statuses))
    }
}

/// Requests sent one after another.
#[derive(Default)]
pub struct Timed {
    pub answers: Answers,
    /// The time the fake GitHub spent in its handlers meanwhile.
    pub fake: Duration,
}

pub fn crate_name(n: usize) -> String {
    format!("crate{n:05}")
}

/// Gives `org` its members and its crates as a registry holding them would have them: each crate's index file, owners
/// file and release written straight into the storage repository, so that start-up meets size, not publishing. Each
/// index file is recorded as one the registry wrote, so the loads measure a registry's steady state, not the one-time
/// look at the history of an index file from before the registry kept that record.
/// Answers the repositories governing the crates.
pub async fn seed(h: &Harness, org: &Org, size: &Size) -> Vec<u64> {
    let fake = &h.fake;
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
        let blob = fake.commit_as_storage_app(
            org.storage_repo,
            &index_path(&name),
            &file.render(),
            &format!("Publish {name} {VERSION}"),
        );
        h.state
            .terms
            .records()
            .record_index_blob(
                org.id,
                org.storage_repo,
                &index_path(&name),
                &blob,
                IndexBlobSource::Written,
            )
            .await
            .unwrap();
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
pub fn resident_kib() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let kib = status
        .lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))
        .expect("a VmRSS line");
    Some(kib.trim().trim_end_matches("kB").trim().parse().unwrap())
}

#[cfg(not(target_os = "linux"))]
pub fn resident_kib() -> Option<u64> {
    None
}

pub async fn timed(fake: &FakeGitHub, requests: impl IntoIterator<Item = RequestBuilder>) -> Timed {
    let mut timed = Timed::default();
    let fake_before = fake.handler_time();
    for request in requests {
        timed.answers.add(&send(request).await);
    }
    timed.fake = fake.handler_time() - fake_before;
    timed
}

pub fn ms(d: Duration) -> String {
    format!("{:.1} ms", d.as_secs_f64() * 1000.0)
}

pub fn mib(kib: Option<u64>) -> String {
    kib.map_or_else(|| "n/a".into(), |k| (k / 1024).to_string())
}

/// The p50 and p99 of `times`, `none` when there are none.
pub fn p50_p99(times: &[Duration]) -> String {
    let mut times = times.to_vec();
    times.sort();
    let Some(last) = times.len().checked_sub(1) else {
        return "none".into();
    };
    format!(
        "{} / {}",
        ms(times[last * 50 / 100]),
        ms(times[last * 99 / 100])
    )
}

/// How many requests answered each status, as `18×200, 2×503`.
pub fn statuses(counts: &BTreeMap<u16, usize>) -> String {
    let cells: Vec<String> = counts.iter().map(|(s, n)| format!("{n}×{s}")).collect();
    cells.join(", ")
}

impl Timed {
    /// The p50 and p99, the fake's handler time summed over the requests' time, and how many requests answered each
    /// status.
    pub fn cell(&self) -> String {
        let times = &self.answers.times;
        if times.is_empty() {
            return "none".into();
        }
        let total: Duration = times.iter().sum();
        let share = 100.0 * self.fake.as_secs_f64() / total.as_secs_f64();
        format!(
            "{} (fake {share:.0}%; {})",
            p50_p99(times),
            statuses(&self.answers.statuses)
        )
    }
}
