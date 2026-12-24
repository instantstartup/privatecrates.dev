# The server's load test

`crates/privatecrates-server/tests/it/load/` measures how the server grows with the organisations it serves: how long
its first discovery takes, how much memory and how many GitHub calls that costs, whether it answers while discovering,
and the latency targets of SPEC §8 (cached requests under 20 ms, cold ones under 500 ms, a 5 MB publish under 5 s)
with no other load.

What its numbers mean for how far the registry scales, and what it costs to run, is in [scaling.md](scaling.md).

It runs the server against the in-process fake GitHub of `privatecrates-testkit`, never GitHub itself. The world is
seeded straight into the fake: organisations with both Apps installed, their members, repositories, and for each crate
its index file, owners file and release, so that start-up meets the registry's size without timing a publish per
crate. The fake applies GitHub's published REST rate limits (an hourly budget per installation and per user token, and
the secondary limits), as `crates/privatecrates-testkit/src/ratelimit.rs` describes.

## Running it

The server is its own workspace, so run from `crates/privatecrates-server`. Its tests are one binary, `it`, and the
load test is its `load` module, so each command names `--test it` and a `load::` filter:

```sh
# The smallest size, which the normal test suite runs too:
cargo nextest run --test it load::growth::load_small --no-capture

# One larger size, on demand:
cargo nextest run --test it --run-ignored only load::growth::load_1000 --no-capture

# Every ignored load test: every larger size, and ci_burst_large, one_org_storm_large and
# github_slow_large too. The large sizes are best run one at a time (see below).
cargo nextest run --test it --run-ignored only load:: --no-capture
```

`cargo test --test it -- --ignored --nocapture load::` works as well. Each test prints its row of one markdown table,
header included; the rows of several runs paste together under one header.

| test | organisations | developers each | crates each | in the normal suite |
|---|---|---|---|---|
| `load_small` | 10 | 5 | 20 | yes |
| `load_many_crates` | 1 | 5 | 1,000 | yes |
| `load_100` | 100 | 5 | 20 | no |
| `load_1000` | 1,000 | 5 | 20 | no |
| `load_10000` | 10,000 | 5 | 20 | no |
| `load_one_large_org` | 1 | 1,000 | 5,000 | no |
| `startup_64_counts` | 64 | 5 | 20 | yes |
| `startup_64_with_github_latency` | 64 | 5 | 20 | no |
| `startup_1000_with_github_latency` | 1,000 | 5 | 20 | no |

The large sizes take memory and minutes: run them on a machine with room to spare, and one at a time.

Every size asserts counts only, never a time, so it holds on any machine: discovery ended without error, cached index
reads make no GitHub call, and each request answers the status expected. A size that serves nothing fails.

`load_small` and `load_many_crates` also hold the most GitHub calls one installation makes at start-up to a budget
each (a ratchet: lower it when start-up gets cheaper). A cold start reads the storage repository's owners files from
one archive, so `load_many_crates`'s budget, with 50 times the crates, is no more than `load_small`'s.

## What each column measures

Latencies are measured on the first organisation, one request after another, by a reader with access to its crates.

- **start-up**: wall time from the first discovery's start to its end; `still running` when it passed the test's
  deadline, or `failed` with the error.
- **GitHub calls**: every request the fake answered during that discovery.
- **most on one installation**: the most of those calls made with one App installation's tokens. An installation's
  hourly budget is shared with everything its organisation's registry does.
- **memory MiB: before / seeded / started**: the process's resident memory (`VmRSS` from `/proc/self/status`; `n/a`
  off Linux) once the server is serving, once the fake holds the seeded world, and once discovery ended. The fake
  runs in the same process, so the server's own share is roughly `started` less `seeded`.
- **/healthz at start-up** and **index read at start-up**: the status of each, sent as discovery starts, and whether
  discovery was still running (`during`) or done (`after`) when it answered. The index read waits up to 3 s for the
  first discovery, so it answers 503 only when start-up takes longer; rows recorded before that wait show 503 at once.
- **cached read p50 / p99**: one index file read again and again, after its first read.
- **cold read p50 / p99**: each crate's index file read once, up to 199 crates: all but the one the start-up probe
  read, which that probe may have cached.
- **download p50 / p99**: each crate's download, answered with a redirect to the asset.
- **5 MB publish p50 / p99**: a 5 MB `.crate` published from CI with a bound OIDC token, after the fake's clock is moved
  past the minute, so the publishes are measured without the per-minute budget the reads and downloads spent.
- **calls by cached reads**: GitHub calls made by the 200 cached reads; SPEC §8 expects none.

Each latency cell also gives the fake's share, the time it spent in its own handlers summed over every GitHub call
the requests made, over the time the requests took; and how many requests answered each status. The fake runs in the
test's process behind one lock, so its share is time GitHub would have spent. When one request makes GitHub calls at
once, their handler times overlap and are each counted, so the share can overstate the fake's part of the wall time,
and can pass 100%.

## Scenarios

`tests/it/load/scenarios.rs` puts the server under three kinds of pressure beyond growth. Each test prints one markdown
table. The small sizes run in the normal suite and assert GitHub calls and statuses, never a time; the larger ones are
ignored and run on demand, as the growth sizes are:

```sh
cargo nextest run --test it load::scenarios:: --no-capture
cargo nextest run --test it --run-ignored only load::scenarios::ci_burst_large --no-capture
```

| test | what | in the normal suite |
|---|---|---|
| `ci_burst` | 1 organisation of `load_small`'s shape, 20 CI jobs at once | yes |
| `ci_burst_large` | 1 organisation with 200 crates, 200 CI jobs at once | no |
| `one_org_storm` | 10 organisations, one storming with 100 clients | yes |
| `one_org_storm_large` | 10 organisations, one storming with 1,000 clients | no |
| `github_degraded` | 1 organisation, GitHub down, then rate limited, then 300 ms slow | yes |
| `github_slow_large` | 1 organisation, GitHub 5 s slow | no |

### A CI burst

Each job exchanges its own Actions OIDC token at `/api/v1/oidc/exchange`, then reads `config.json`, every crate's
index file and every crate's download, as `cargo fetch` would. Every job starts at once against a server that has read
nothing yet (`cold`), then the same jobs run again against it (`warm`).

Columns: jobs, crates, requests sent, index read and download p50 / p99, how many requests answered each status, and
the GitHub calls the burst made: in all, on the organisation's reader installation, on its storage installation, and
on any user token.

Both sizes assert that every exchange and read answers 200 and every download 302, that no call is made on a user
token (CI spends nothing of a developer's rate limit, SPEC §8), and that the warm burst makes no call on the storage
installation: the download links the cold burst fetched are still valid. `ci_burst` also holds the most calls on one
installation during the cold burst to a ratchet, `CI_BURST_CALLS_PER_INSTALLATION`, as `load_small` holds start-up's.

### One organisation's storm

Org B's reader reads alone: one cached index file again and again, then cold index files and downloads, one request
after another. Then it reads other crates the same way while org A's clients, each with a token the server has not
seen, read A's index files and downloads as fast as they are answered.

Columns: B's cached read, cold read and download p50 / p99 and statuses, alone and during the storm; the GitHub calls
B's cached reads made; the calls on B's reader and storage installations; and during the storm, A's clients, how many
of A's requests answered each status (a 503 and a 429 are counted apart), and the calls on A's installations.

`one_org_storm` asserts that B's cached reads make no GitHub call, that every B request answers 200 or 302, and that
B's installations make as many calls during the storm as alone: A's storm spends none of B's GitHub allowance.

### GitHub down, rate limited or slow

Each phase starts a server of its own and warms it: the reader's permissions, half the crates' index files and half
their downloads. Then GitHub is degraded and the warmed requests are sent again at once; then, at once, those that
need GitHub: the other index files and downloads, a new user's first read and a CI job's exchange.

- **down**: every GitHub call answers 503.
- **rate limited**: every installation and user token has no calls left this hour.
- **slow**: every GitHub call answers 300 ms later (5 s in `github_slow_large`).

Columns, one row per phase: each kind of request's p50 / p99 and statuses, the GitHub calls the warmed requests made,
and how many refusals carried `Retry-After`.

`github_degraded` asserts that in the down and rate limited phases the warmed index reads answer 200 and the warmed
downloads 302 with no GitHub call. In the down phase, every request that needs GitHub answers 503 with `Retry-After`
(SPEC §8), the CI job's exchange included: it can't fetch GitHub's signing keys. The reads take about 1.5 s, the two
retries of GitHub's 503 before the server gives up. In the rate limited phase, the reads that need GitHub answer 503
with `Retry-After`, and the CI job's exchange answers 200: it checks the job's token against GitHub's published
signing keys, which no allowance counts. In the slow phase every request answers as when GitHub is well.

How long the warmed answers keep coming without GitHub is not measured: it follows the caches' lifetimes, not
anything this test waits for. A reader's permissions last `PERMISSION_TTL_SECS` (SPEC §8), an index file until the
server restarts or a webhook clears it, and a download link `DOWNLOAD_URL_TTL` (`src/routes.rs`).

## Start-up with GitHub's latency

The fake answers at once, so the growth sizes above time the server's own work, not how long a deploy waits on GitHub.
The `startup_*` tests slow every fake GitHub call and time the first discovery alone. Their row gives the latency,
the most calls to `/installation/repositories` and to `/app/` answered at once, the start-up, its share per
organisation, and the GitHub and App calls. `startup_1000_with_github_latency` and `startup_64_with_github_latency` slow
each call to 150 ms (GitHub's REST API answers in roughly 100 to 300 ms at the median). `startup_64_counts`, in the
suite, slows each to 20 ms: the counts depend on which calls overlap, as concurrent misses merge, and a round's calls
all overlap at 20 ms as they do at 150 ms. Both 64-organisation tests hold the calls exactly (1,538, of which 66 are
App calls: one token mint per organisation and one page of each installation list); their time is printed, never
asserted. To time start-up at GitHub's latency:

```sh
cargo nextest run --test it --run-ignored only load::growth::startup_64_with_github_latency --no-capture
```

Measured at 64 organisations while choosing the two bounds (`APP_CALL_CONCURRENCY` in `github.rs`,
`TENANT_CONCURRENCY` in `tenant.rs`):

| App calls at once (bound set) | organisations at once (bound set) | start-up | per organisation |
|---|---|---|---|
| 4 | 32 | 3,965 ms | 62.0 ms |
| 8 | 32 | 3,644 ms | 56.9 ms |
| 16 | 32 | 3,630 ms | 56.7 ms |
| 16 | 64 | 2,112 ms | 33.0 ms |

At 64 organisations, more than 8 App calls at once bought nothing, and start-up followed how many organisations
loaded at once. The server runs 8 and 32.

Measured at 1,000 organisations with those bounds, one run of `startup_1000_with_github_latency` (the machine and the
run are in [scaling.md §1](scaling.md#1-what-was-measured-and-how)):

| organisations | organisations at once (measured) | start-up | per organisation | GitHub calls | App calls |
|---|---|---|---|---|---|
| 1,000 | 8 | 38.9 s | 38.9 ms | 24,022 | 1,022 |

At this size start-up is bound by the App call gate: each organisation's load begins with a token mint signed with
the App's JWT, and 8 of those run at once, so 8 organisations load at once and not 32. How many organisations that
starts within the 120 s Railway's health check waits (`railway.json`) is computed in
[scaling.md §3](scaling.md#3-what-is-met-first).
