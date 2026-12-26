# How far the registry scales

What limits the server meets as organisations are added, which it meets first, what to do before launch, how to
operate it, and what one customer costs. Every number is marked **measured** (a load-test row, with its scenario and
size) or **computed** (with its arithmetic and inputs).

1. [What was measured and how](#1-what-was-measured-and-how)
2. [Limits](#2-limits)
3. [What is met first](#3-what-is-met-first)
4. [Before launch, and what can wait](#4-before-launch-and-what-can-wait)
5. [Operating it](#5-operating-it)
6. [Cost per customer](#6-cost-per-customer)
7. [Sources](#7-sources)

## 1. What was measured and how

The measured numbers are rows printed by the server's load test, `crates/privatecrates-server/tests/it/load/`.
[load-test.md](load-test.md) says how to run it and [what each column measures](load-test.md#what-each-column-measures).

- **Machine:** a 10-core arm64 Linux VM with 8 to 14 GiB of memory.
- **Build:** the test profile (unoptimised), so times are upper bounds on a release build's.
- **GitHub:** the in-process fake of `privatecrates-testkit`, which applies GitHub's published REST rate limits
  ([G]). It answers at once unless a test slows it, so a time here is the server's own work, plus the fake's, unless
  the row says a latency. Nothing was measured against GitHub itself or a deployed server.
  A latency a row gives, such as 150 ms a GitHub call, is one the fake was told to add, assumed and not measured
  from any server. Production runs in Railway's europe-west4 region (the Netherlands) and GitHub's API is hosted in
  the United States, so each call crosses the Atlantic: the 150 ms rows need a latency measured from production
  before they are trusted.
- **Runs:** one run of each ignored test, in three sessions. The growth sizes (`load_100`, `load_1000`, `load_10000`)
  ran first; the scenarios (`ci_burst_large`, `github_slow_large`) and `startup_1000_with_github_latency` ran later, at
  commit 1795130. Start-up was made cheaper between the first two sessions, so the growth sizes' start-up figures are
  those of the older start-up. `load_one_large_org` was re-run on its own at commit 59a22f1, after the fixes to
  publishing landed. One run each: no spread is known.
- **Shape:** every growth size has 5 developers and 20 crates in each organisation.

### Growth (measured)

| test | organisations | start-up, fake answering at once | GitHub calls | memory MiB, started |
|---|---|---|---|---|
| `load_100` | 100 | 0.52 s | 2,404 (at most 23 on one installation) | 41 |
| `load_1000` | 1,000 | 4.8 s | 24,022 | 109 |
| `load_10000` | 10,000 | 50.0 s | 240,202 | 762 |

The server's own memory (`started` less `seeded`) is about 34 KiB per organisation. At every size: cached read p50 and
p99 0.2 to 0.3 ms; cold read about 2.1 ms; download p50 4 to 6 ms (p99 8.2 ms at 10,000); 5 MB publish about 120 ms
p50 and 180 ms p99; calls by cached reads 0; `/healthz` and the index answer 503 for the whole start-up. These runs
predate the index's wait for the first discovery: an index read now waits up to 3 s for it before that 503.

### One large organisation (measured)

| test | organisations | start-up, fake answering at once | GitHub calls | memory MiB: before / seeded / started | `/healthz` and index read at start-up | cached read p50 / p99 | cold read p50 / p99 | download p50 / p99 | 5 MB publish p50 / p99 | calls by cached reads |
|---|---|---|---|---|---|---|---|---|---|---|
| `load_one_large_org` | 1: 1,000 developers, 5,000 crates | 468.1 ms | 7 (at most 3 on one installation) | 24 / 33 / 58 | 503 / 503 (during) | 0.3 / 0.5 ms (fake 0%; 200 x 200) | 2.3 / 2.9 ms (fake 1%; 199 x 200) | 4.9 / 7.1 ms (fake 9%; 200 x 302) | 142.2 / 196.7 ms (fake 78%; 10 x 200) | 0 |

The organisation loaded and no request was refused: every read answered 200, every download 302, and the publish
figures are of 10 publishes that all answered 200. Its run took 5.4 s on a 10-core arm64 VM with 8 GiB.

### Scenarios (measured)

| test | what | result |
|---|---|---|
| `ci_burst_large`, cold | 200 jobs at once, 1 organisation, 200 crates, 80,400 requests | index read 5.7 / 13.8 ms, download 8.0 / 12.0 ms (p50 / p99); 604 GitHub calls, 600 on the storage installation, 1 on the reader one |
| `ci_burst_large`, warm | the same jobs again | index read 5.6 / 10.3 ms, download 5.5 / 9.8 ms; 0 GitHub calls |
| `github_slow_large`, warmed requests | every GitHub call 5 s slow | reads and downloads 1.2 / 24.1 ms; 0 GitHub calls |
| `github_slow_large`, requests that need GitHub | the same | unwarmed read 5.0 s, unwarmed download 10.0 s, a new user's first read 10.0 s, a CI job's exchange 5.0 s |
| `startup_1000_with_github_latency` | 1,000 organisations, every GitHub call 150 ms | start-up 38.9 s, 38.9 ms per organisation; 24,022 GitHub calls, 1,022 of them App calls; 8 organisations at once |

SPEC §8's targets (cached under 20 ms, cold under 500 ms, a 5 MB publish under 5 s) hold in every row where GitHub
answers at once. A cold request's real time is the row's plus GitHub's own latency for each call it makes in a row.

When GitHub is down or has limited the rate, a request that needs GitHub answers 503 with `Retry-After` (30 seconds,
or GitHub's own wait when it is the rate limit), which Cargo waits out and retries; cached reads keep being served
(SPEC §8). The small `github_degraded` test asserts it; no large row measures it.

## 2. Limits

| Limit | Value | Kind and source | Met at |
|---|---|---|---|
| Start-up against the deploy's health check | 120 s (`railway.json`); start-up 38.9 ms per organisation at 150 ms GitHub latency | timeout: config. Start-up: measured, `startup_1000_with_github_latency` | about 3,085 organisations at 150 ms, about 1,540 at 300 ms (computed, §3) |
| App calls at once | 8 (`APP_CALL_CONCURRENCY`, `github.rs`) | code; measured as 8 organisations at once | sets start-up's rate at any size (§3) |
| Requests in flight | the server's `MAX_CONCURRENT_REQUESTS` (`request_limits.rs`), and inside it each registry's share, `MAX_PER_REGISTRY`, and the webhooks', `MAX_WEBHOOKS` (`request_share.rs`); past either, 503 with `Retry-After: 1` | code | one registry at its share leaves the others served. `ci_burst_large`'s jobs on one organisation stay within its share (code: the share is above the job count) |
| Connections open | the server's `MAX_CONNECTIONS`, each to send its request headers within `HEADER_READ_TIMEOUT` and closed after as long with no request in flight (`serve.rs`); past the cap, a new connection is closed unread | code | at least twice `MAX_CONCURRENT_REQUESTS` (code: a compile-time check) |
| Organisations loading at once | 32 (`TENANT_CONCURRENCY`, `tenant.rs`) | code | not reached at start-up: the App gate holds it to 8 (measured) |
| Registries unavailable while starting | the whole start-up: 503 from `/healthz`; the index waits up to 3 s for the first discovery, then answers 503 with `Retry-After: 1` | measured (the 503s, before the index waited), every growth size; the wait: code (`FIRST_DISCOVERY_WAIT`, `config.rs`) | every start with no earlier deployment serving, such as a restart after a crash, and every Railway rollback, which moves traffic before `/healthz` passes (about a second on dev, measured): 39 s at 1,000 organisations (measured), about 6.5 min at 10,000 (computed, §3) |
| GitHub primary limit, per installation | 5,000 requests an hour, rising by 50 for each repository and each user past 20, to at most 12,500; 15,000 on Enterprise Cloud [G] | published | per organisation, so it does not shrink as organisations are added. Start-up spends at most 23 (measured, `load_100`): 23 / 5,000 = 0.5% (computed) |
| GitHub primary limit, per user token | 5,000 requests an hour [G] | published | a developer costs one to three calls per `PERMISSION_TTL_SECS` of 300 s (SPEC §8): at most 3 x 12 = 36 an hour, 0.7% (computed) |
| GitHub secondary limit: concurrent requests | 100 at once [G] | published | not met by 200 CI jobs at once on one organisation (measured, `ci_burst_large`: every request answered 200 or 302). Larger bursts: not measured |
| GitHub secondary limit: points a minute | 900 a minute for REST; a read costs 1 point, a write 5 [G] | published | a cold burst spends 600 calls / 200 crates = 3 on the storage installation per crate downloaded (measured), so about 900 / 3 = 300 crates first downloaded within a minute in one organisation (computed). Past it those requests answer 503 with `Retry-After` and Cargo retries. Warm downloads spend none (measured) |
| GitHub secondary limit: content creation | 80 content-generating requests a minute, 500 an hour, in general [G] | published | at most 500 publishes an hour in one organisation (computed: a publish makes at least one), fewer if a publish makes several. The load test does not count them |
| Calls signed with the App's JWT | no figure on the page read [G]; the fake applies none | not known | start-up makes one per organisation plus the installation lists' pages: 1,022 at 1,000 organisations (measured). Find the limit before several thousand organisations (§4) |
| Server memory | about 34 KiB per organisation of 5 developers and 20 crates | measured, growth sizes | 10,000 organisations: about 332 MiB (computed: 10,000 x 34 KiB). Railway's Pro plan allows 24 GB a replica [R2]: 24 GiB / 34 KiB is about 740,000 such organisations (computed). One organisation of 1,000 developers and 5,000 crates: 58 - 33 = 25 MiB (measured, `load_one_large_org`) |
| Replicas | exactly 1 ([deploy.md §1](deploy.md#1-decisions)) | design | growth is a larger replica, never more of them |
| Database | the durable records of SPEC §10.1 (`records.rs`) | code | a row per acceptance, and one per verified version. The load test reports no database figure |
| Open files | the server raises its soft limit to the hard limit at start-up and logs both (`open files limit`) | code | the deployed values are read from the server's start-up log and stay out of this repository (§4) |
| One large organisation | 1,000 developers, 5,000 crates | measured, `load_one_large_org` | start-up 468 ms, memory 58 MiB once started, cold read p99 2.9 ms (measured) |

## 3. What is met first

**Start-up time, against the health check of a deploy.** A new deployment replaces the old one only once `/healthz`
answers 200, which it does when the first discovery of every organisation has ended. `railway.json` gives it 120 s.
Past that the deploy is marked failed and the previous deployment keeps serving
([deploy.md §11](deploy.md#11-roll-back)): nothing goes down, but no new version can go out.

Start-up is bound by the App call gate. Each organisation's load begins with a token mint signed with the App's JWT,
and `github.rs` lets `APP_CALL_CONCURRENCY` = 8 of those calls run at once. So 8 organisations load at once, not the
`TENANT_CONCURRENCY` = 32 that `tenant.rs` allows (measured: `startup_1000_with_github_latency` reports 8 organisations
at once).

Measured: 1,000 organisations at 150 ms a call start in 38.9 s, 38.9 ms each. The gate's own floor is 1,000 mints x
150 ms / 8 = 18.75 s (computed); the test does not break down the rest.

Computed from that row, taking start-up as proportional to the organisations and to GitHub's latency (the server's own
work, 5 ms per organisation in `load_10000` before start-up was made cheaper, is counted inside the measured 38.9 ms):

| GitHub latency a call | per organisation | start-up at 10,000 | organisations that start in 120 s | with a 2x margin |
|---|---|---|---|---|
| 100 ms | 38.9 x 100 / 150 = 25.9 ms | 259 s | 120 / 0.0259 = about 4,630 | about 2,310 |
| 150 ms | 38.9 ms (measured) | 389 s | 120 / 0.0389 = about 3,085 | about 1,540 |
| 300 ms | 38.9 x 300 / 150 = 77.8 ms | 778 s | 120 / 0.0778 = about 1,540 | about 770 |

So the first limit is met at **about 1,500 organisations** if a margin of 2x is kept at 150 ms, and at about 3,000
with none. These are organisations of 5 developers and 20 crates. With GitHub answering at once, one organisation of
1,000 developers and 5,000 crates starts in 468 ms with 7 GitHub calls, against 0.52 s and 2,404 calls for `load_100`
(measured, [§1](#one-large-organisation-measured)); its start-up under GitHub's latency is not measured.

[load-test.md](load-test.md#start-up-with-githubs-latency) also has rows measured at 64 organisations, of about 57 ms
per organisation. The 1,000 row is the one used here, as the larger and the nearer to the limit.

The same time is felt sooner as downtime. A start with no earlier deployment to keep serving, such as a restart after a
crash, answers 503 with `Retry-After: 1` on every registry for the whole start-up, each request after a wait of up to
3 s for it: 39 s at 1,000 organisations (measured), 389 s at 10,000 (computed above).

What moves the limit, in the order of least change:

1. Raise `healthcheckTimeout`. Railway's default is 300 s [R3]: 300 / 0.0389 = about 7,700 organisations at 150 ms
   with no margin (computed). It moves the deploy limit only; the downtime of a restart stays.
2. Raise `APP_CALL_CONCURRENCY`. At 64 organisations more than 8 bought nothing while 32 organisations loaded at once
   ([load-test.md](load-test.md#start-up-with-githubs-latency)); at 1,000 the gate is what binds, so measure again
   there before changing it, and find GitHub's limit on those calls first (§2).
3. Serve before discovery has ended, from what the last run knew. This is a design change, not a setting.

No other limit in §2 is met by adding organisations of the measured shape below 10,000: GitHub's limits are per
organisation, and memory at 10,000 is about 332 MiB.

## 4. Before launch, and what can wait

Before launch:

- Read the deployed server's open-files limit from its start-up log line, `open files limit`: the server raises its
  soft limit to the hard limit at start-up and logs both. The load test ran client and server in one process, so it
  shows nothing about the server alone. The values read stay out of this repository.

Can wait:

- Raise the health-check timeout or the App gate: needed before about 1,500 organisations (§3), not at launch.
- Find GitHub's limit on calls signed with an App's JWT: start-up makes one per organisation, which matters in the
  thousands.
- Re-run `load_1000` and `load_10000` on `dev`: their start-up figures are those of the older start-up.
- Count the content-generating requests one publish makes: it sets the publishes an hour one organisation can make.
- Measure the database under load: it holds one small table, and the load test reports nothing about it.
- Serve during discovery: only when a restart's downtime (39 s at 1,000 organisations) is too long.
- Cache `.crate` bytes outside GitHub (SPEC §8, "Later"): only if a large tenant's cold downloads meet GitHub's
  points-a-minute limit.

## 5. Operating it

| Task | Where |
|---|---|
| Deploy to dev, promote to production | [deploy.md §10](deploy.md#10-promote-to-production) |
| Verify a deployment | [deploy.md §9](deploy.md#9-verify-a-deployment) |
| Roll back; what `/healthz` says while starting | [deploy.md §11](deploy.md#11-roll-back) |
| Migrations (run by the server at start-up) and backups | [deploy.md §6.3](deploy.md#63-the-database-and-its-backups) |
| Status page and its probes | [deploy.md §14](deploy.md#14-status-page) |
| Alerts to the owner | [deploy.md §14.5](deploy.md#145-alerts-ntfy-and-email), [§14.6](deploy.md#146-railway-notifications), [§14.7](deploy.md#147-scheduled-health-check) |

What scaling adds, to watch as organisations grow:

| Watch | Why | Act when |
|---|---|---|
| Time from a deploy's start to `/healthz` answering `ok` | it is the first limit (§3) | it passes 60 s, half the health check's 120 s |
| The number of organisations served | start-up is about 39 ms each at 150 ms latency | it nears 1,500 |
| The service's memory in Railway's metrics | about 34 KiB per organisation of 5 developers and 20 crates; about 25 MiB for one of 1,000 developers and 5,000 crates | it grows faster than the organisations do |
| GitHub errors in `/api/status`, which the status page reads | a rate limit shows there first | they appear with GitHub's own status healthy |

Keep one replica ([deploy.md §1](deploy.md#1-decisions)): give the service more memory or CPU, never a second replica.

## 6. Cost per customer

All **computed**, from the measured rows above and Railway's published prices [R1]: RAM USD 10 a GB a month, CPU
USD 20 a vCPU a month, network egress USD 0.05 a GB, volume storage USD 0.15 a GB a month. The Pro plan is USD 20 a
month and includes USD 20 of usage. A month is taken as 30 days, 2,592,000 s, so a vCPU-second is 20 / 2,592,000 =
USD 0.0000077. Times are wall times on the test profile with the fake's share included, so the CPU figures are upper
bounds.

| Item | Arithmetic | USD |
|---|---|---|
| Memory, one organisation (5 developers, 20 crates) | 34 KiB = 0.0000324 GB, x 10 | 0.0003 a month |
| Memory, 10,000 such organisations | 332 MiB = 0.32 GB, x 10 | 3.24 a month |
| Memory, one organisation of 1,000 developers and 5,000 crates | 58 - 33 = 25 MiB (measured, `load_one_large_org`) = 0.024 GB, x 10 | 0.24 a month |
| CPU, one cached read | 0.3 ms x 0.0000077 | 0.0000000023 |
| CPU, one download | 6 ms x 0.0000077 | 0.000000046 |
| CPU, one 5 MB publish | 180 ms x 0.0000077 | 0.0000014 |
| Egress, one 5 MB publish sent on to GitHub | 0.005 GB x 0.05 | 0.00025 |
| Database, one terms acceptance | a row of well under 1 KB, at 0.15 a GB a month | under 0.0000002 a month |

A download is a redirect to GitHub (SPEC §4.3), so a crate's bytes cost no egress. The CPU of an idle organisation,
the egress of index reads and the Postgres service's own memory were not measured. Postgres is one small service per
environment whatever the number of organisations, so it is a fixed cost with the plan, not a cost per customer.

An example month for one organisation, its load assumed and not measured: 100,000 cached reads, 10,000 downloads and
1,000 publishes of 5 MB.

| | Arithmetic | USD a month |
|---|---|---|
| Memory | above | 0.0003 |
| CPU | 100,000 x 0.3 ms + 10,000 x 6 ms + 1,000 x 180 ms = 270 vCPU-seconds, x 0.0000077 | 0.0021 |
| Egress | 1,000 x 0.00025 | 0.25 |
| Total | | about 0.25 |

Against the price (SPEC §2.2: free up to 5 members, then USD 10 a month for each member past 5 up to USD 100, USD
250 above 50 members and USD 500 above 200):

| Organisation | Price a month | Cost a month, example load | Cost as a share of the price |
|---|---|---|---|
| Free, 5 members or fewer | 0 | about 0.25; 0.0003 if it only reads | not covered by its own price |
| 10 members | (10 - 5) x 10 = 50 | about 0.25 | 0.5% |
| 15 to 50 members | 100 | about 0.25 | 0.25% |
| 51 to 200 members | 250 | about 0.25 | 0.1% |
| More than 200 members | 500 | about 0.25 | 0.05% |

Publishing 5 MB crates is nearly all of the cost. A free organisation with the example load costs about USD 3 a year,
so one organisation paying USD 50 a month covers about 200 of them (50 / 0.25). An organisation of 1,000
developers and 5,000 crates holds about 25 MiB, USD 0.24 a month (measured memory, computed cost): about as much as
the example load's whole cost, so with that load it costs about 0.24 + 0.25 = USD 0.49 a month, 0.1% of the USD 500
it pays.

Not in these figures: Stripe's fees, the fixed USD 20 a month of the plan, the dev environment, the status page
(inside Cloudflare's free allowance, [deploy.md §14.4](deploy.md#144-changes-and-rollback)), and anyone's time.

## 7. Sources

Read on 23 December 2026.

- [G] GitHub, *Rate limits for the REST API* (primary limits per installation and per user token; secondary limits and
  their points): <https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api>
- [R1] Railway, *Plans* (subscription prices, resource usage
  pricing): <https://docs.railway.com/reference/pricing/plans>
- [R2] Railway, *Pricing* (Pro: up to 24 vCPU and 24 GB RAM a replica): <https://railway.com/pricing>
- [R3] Railway, *Healthchecks* (default timeout 300 seconds; a deploy that does not answer 2xx in time is marked
  failed): <https://docs.railway.com/reference/healthchecks>
