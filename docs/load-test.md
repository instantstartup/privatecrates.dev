# The server's load test

`crates/privatecrates-server/tests/load.rs` measures how the server grows with the organisations it serves: how long
its first discovery takes, how much memory and how many GitHub calls that costs, whether it answers while discovering,
and the latency targets of SPEC §8 (cached requests under 20 ms, cold ones under 500 ms, a 5 MB publish under 5 s)
with no other load.

It runs the server against the in-process fake GitHub of `privatecrates-testkit`, never GitHub itself. The world is
seeded straight into the fake: organisations with both Apps installed, their members, repositories, and for each crate
its index file, owners file and release, so that start-up meets the registry's size without timing a publish per
crate. The fake applies GitHub's published REST rate limits (an hourly budget per installation and per user token, and
the secondary limits), as `crates/privatecrates-testkit/src/ratelimit.rs` describes.

## Running it

The server is its own workspace, so run from `crates/privatecrates-server`:

```sh
# The smallest size, which the normal test suite runs too:
cargo nextest run --test load load_small --no-capture

# One larger size, on demand:
cargo nextest run --test load --run-ignored only load_1000 --no-capture

# Every larger size:
cargo nextest run --test load --run-ignored only --no-capture
```

`cargo test --test load -- --ignored --nocapture` works as well. Each test prints its row of one markdown table,
header included; the rows of several runs paste together under one header.

| test | organisations | developers each | crates each | in the normal suite |
|---|---|---|---|---|
| `load_small` | 10 | 5 | 20 | yes |
| `load_many_crates` | 1 | 5 | 1,000 | yes |
| `load_100` | 100 | 5 | 20 | no |
| `load_1000` | 1,000 | 5 | 20 | no |
| `load_10000` | 10,000 | 5 | 20 | no |
| `load_one_large_org` | 1 | 1,000 | 5,000 | no |
| `startup_64_with_latency` | 64 | 5 | 20 | yes |
| `startup_1000_with_latency` | 1,000 | 5 | 20 | no |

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
  discovery was still running (`during`) or done (`after`) when it answered.
- **cached read p50 / p99**: one index file read again and again, after its first read.
- **cold read p50 / p99**: each crate's index file read once, up to 199 crates: all but the one the start-up probe
  read, which that probe may have cached.
- **download p50 / p99**: each crate's download, answered with a redirect to the asset.
- **5 MB publish p50 / p99**: a 5 MB `.crate` published from CI with a bound OIDC token.
- **calls by cached reads**: GitHub calls made by the 200 cached reads; SPEC §8 expects none.

Each latency cell also gives the fake's share, the time it spent in its own handlers summed over every GitHub call
the requests made, over the time the requests took; and how many requests answered each status. The fake runs in the
test's process behind one lock, so its share is time GitHub would have spent. When one request makes GitHub calls at
once, their handler times overlap and are each counted, so the share can overstate the fake's part of the wall time,
and can pass 100%.

## Start-up with GitHub's latency

The fake answers at once, so the sizes above time the server's own work, not how long a deploy waits on GitHub. The
`startup_*_with_latency` tests slow every fake GitHub call to 150 ms (GitHub's REST API answers in roughly 100 to
300 ms at the median) and time the first discovery alone. Their row gives the most calls to
`/installation/repositories` and to `/app/` answered at once, the start-up, its share per organisation, and the
GitHub and App calls. `startup_64_with_latency` holds its calls exactly (1,538, of which 66 are App calls: one token
mint per organisation and one page of each installation list); its time is printed, never asserted.

Measured at 64 organisations while choosing the two bounds (`APP_CALL_CONCURRENCY` in `github.rs`,
`TENANT_CONCURRENCY` in `tenant.rs`):

| App calls at once | organisations at once | start-up | per organisation |
|---|---|---|---|
| 4 | 32 | 3,965 ms | 62.0 ms |
| 8 | 32 | 3,644 ms | 56.9 ms |
| 16 | 32 | 3,630 ms | 56.7 ms |
| 16 | 64 | 2,112 ms | 33.0 ms |

Past 8 App calls at once, start-up is set by how many organisations load at once: one organisation's calls in a row
take about 1.8 s, so start-up is about (organisations / 32) x 1.8 s. The server runs 8 and 32. Projected from that,
not measured:

| organisations | start-up (projected) |
|---|---|
| 100 | about 6 s |
| 1,000 | about 57 s |
| 5,000 | about 285 s |

Railway's health check waits up to 120 s (`railway.json`), which covers about 1,050 organisations with twice their
projected start-up as margin. Run `startup_1000_with_latency` on a host to measure the 1,000 row.
