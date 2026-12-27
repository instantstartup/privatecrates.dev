# PrivateCrates: a hosted private Cargo registry that is a thin wrapper over GitHub

Status: specification, revised 27 September 2026 for a hosted, paid product.

## 1. Purpose

GitHub Packages does not support Cargo, so private Rust crates are usually consumed as git dependencies. That works,
but it has no semver ranges, no `cargo publish`, no search and slow clone-based fetches.

PrivateCrates (privatecrates.dev) is a hosted service that implements Cargo's registry protocol, while **GitHub remains the store, the
identity provider and the source of truth for permissions**:
- crate files are stored as GitHub Release assets in a repository the customer owns;
- the registry index lives in that same repository;
- a caller may do what GitHub allows them to do on the repository that owns the crate.

Anyone who can read a crate's repository on GitHub can use the crate. Anyone who can push to it can publish it. No
separate accounts, keys or access lists.

### Positioning

- **Security is GitHub's.** Authentication, SAML SSO, SCIM provisioning and offboarding all apply with nothing to
  configure, because every permission decision is GitHub's. Competitors charge heavily for SSO; here it is included.
- **We hold nothing that matters.** Customer data lives in the customer's own organisation. The tokens we see are
  narrow (§6), and everything we write is an auditable, verifiable commit in the customer's repository (§10). What we
  store ourselves is listed in §10.1: no registry data, code or tokens.
- **Don't trust us, verify us.** Every version is an immutable GitHub release carrying GitHub-signed proof of the
  workflow that built it. Even a fully compromised PrivateCrates cannot publish or alter a crate in the customer's
  storage repository without the customer's own verifier noticing (§10.3). It could still hand a build a version that
  is not in the storage repository, which the history check cannot see; the verifier's check of each build's
  Cargo.lock against the storage repository is what catches that.
- **Leave any time.** The index and crates are already in the customer's repository.
- **Rust only.** The target is Rust shops on GitHub, not buyers comparing breadth across package formats.

First customers (dogfooding): worldbuilding.dev and the movie production site, both depending on `story_engine` and
its packs from `worldbuilding-dev/story-engine`.

### Goals
- Cargo's sparse registry protocol with `auth-required`: index, download, publish, yank, unyank and search.
- Many GitHub organisations (tenants) on one deployment.
- Developers sign in with a GitHub device flow; tokens carry only metadata read access.
- CI on GitHub Actions needs no stored secrets: it authenticates with Actions OIDC.
- No long-lived credentials exist anywhere in the system.
- Every published version has verifiable provenance: which repository and workflow built exactly which bytes.
- Users' GitHub rate limits are barely touched: one permission lookup per user every few minutes, whatever they do.
- Registry data lives on GitHub; the service's only durable records are those of §10.1, and it can be redeployed or
  restarted at any time.
- One Rust binary, deployable on Railway.

### Non-goals, for now
- A crates.io mirror or proxy. Dependencies from crates.io stay on crates.io.
- Download statistics.
- GitHub Enterprise Server (a self-hosted licence may come later, §2.4).
- CI outside GitHub Actions, at launch (§3.3).
- Package formats other than Cargo.

## 2. Product

### 2.1 Tenancy

A tenant is one GitHub organisation that has installed both of our GitHub Apps (§6.1). Each tenant is served on its
own hostname, `{slug}.privatecrates.dev`. The slug is chosen at sign-up and recorded in the
tenant's storage repository (§5), not keyed to the organisation login, so an organisation rename breaks nothing.

The set of tenants is derived at start-up and kept current by webhooks (§7). There is no tenant database beyond
which organisation holds each slug, and which repository holds each organisation's crates (§10.1):
- `GET /app/installations` for each App gives the organisations that have installed it; a tenant needs both, neither
  suspended;
- the storage App is installed on selected repositories, exactly one in the organisation, which is therefore the
  storage repository (an installation on more than one repository, or on all repositories even when there is only
  one, is a configuration error, reported and not served);
- `privatecrates.toml` in that repository gives the slug.

A name, once served, stays with its organisation: no other organisation whose settings name it is served under it,
across restarts and while the holder's repository can't be read. A name nobody holds goes to the organisation that
installed the storage App first. An organisation keeps every name it was served under: naming another gives up none of
them, no other organisation is served under them, and it may name one again. A holder's names are freed together once
it has had neither App installed for 6 years; once it has stopped using PrivateCrates, a holder may ask support to free
its names sooner (`docs/deploy.md` §6.4).
An organisation whose storage repository GitHub can't read for a moment keeps serving what it last served; one whose
`privatecrates.toml` is missing or invalid, whose storage App covers other than one selected repository, or whose
storage App selects another repository than the one holding its crates (§5), is not served until it fixes that, and
its name stays held for it meanwhile. The verifier (§10.3), when the admin runs it, reports a `privatecrates.toml`
that would stop the registry being served.

### 2.2 Pricing and billing

- **Always free for personal GitHub accounts** (§6.8), whatever the member limit or Stripe says, now and after
  general availability.
- **Free for organisations with 5 or fewer members**, with every feature and no card. Growth-led: developers adopt it
  on small teams and bring it to the companies that pay.
- **Larger organisations: $10 a month for each member past 5 up to $100 (reached at 15 members), $100 up to 50
  members, $250 up to 200 and $500 above, never more than $500 a month per GitHub organisation, no user limit**,
  after a **3-month free trial that needs no card**. The ramp avoids a cliff at the sixth member; past 15 members the
  price is a flat step, not per seat. The rule is `pricing::monthly_price_usd` in the server, and the website's
  `site.ts` states the same constants (a server test holds them equal). An organisation that grows past 5 members has
  its trial started automatically, so growth never breaks anything. SSO and every other feature are included at
  every level: no SSO tax.
- Billed through **Stripe**. Stripe is the source of truth: each subscription's metadata names the GitHub
  organisation, and the server loads subscriptions at start-up and keeps them current from Stripe webhooks, so
  billing needs no database of ours. Member counts come from GitHub.
- A tenant is active while free, or while its subscription is trialing, active or past due. Once it ends, publishing
  is refused at once and reads continue for 14 days, then stop, both with an error pointing to the account page.
- The full model, and the website's account API, are in `docs/website-api.md`.
- A higher tier later, priced on things that cost us more: hosted documentation and API search for coding agents
  (§12), several organisations under one enterprise, a support SLA.

### 2.3 Environments and the website

| Environment | Website and account API | Registries | GitHub Apps | Stripe |
|---|---|---|---|---|
| dev | `dev.privatecrates.dev` | `{slug}.dev.privatecrates.dev` | separate dev Apps | a sandbox |
| prod | `privatecrates.dev` | `{slug}.privatecrates.dev` | production Apps | live mode |

The server reads the Stripe key's mode from its prefix and refuses to start with a live key on any domain but
`privatecrates.dev`, or a test key on it. Dev runs billing on a Stripe sandbox with `PREVIEW=false`, and its account
page says that no real money is taken; production stays on the preview until general availability.

One server per environment on Railway serves both: a request for the apex host gets the website (a static SvelteKit
build) and the account API; a request for `{slug}.{apex}` gets that tenant's registry. Slugs that could be confused
with our own hosts (`www`, `dev`, `api`, `docs` and similar) are reserved. Signing in to the website uses the reader
App's web flow; the session is an encrypted cookie holding the user's token, so nothing is stored server-side.

Onboarding (`/account`) walks an organisation administrator through installing the Apps, creating the storage
repository, turning on its immutable releases, choosing a slug (the storage App then *creates* `privatecrates.toml`;
it may never change it afterwards) and starting the subscription. A slug is free to choose only when no other
organisation holds it, whether or not it is served. Whether another holds it is answered only once the settings naming
it are written, by the registry being set up from them or not. Neither App can read the immutable-releases setting
(it needs repository administration, §6.1), so the checklist marks that step `unchecked`, links to the repository's
settings, and ticks it once the index holds a version: a version's index line is written only after its release was
confirmed immutable (§6). An `unchecked` step holds nothing back. `cargo privatecrates setup` checks the setting with
the admin's own `gh` login whenever that login can read it, after the first publish too, so a setting turned off later
shows as a step to do before the next publish is refused.

### 2.4 What is open source

- **Open source (MIT or Apache-2.0):** the credential provider (§3.1) and the storage verifier (§10.3). Customers
  can inspect everything that touches their machines and CI, and can verify everything we write without trusting
  us.
- **Source-available:** the hosted service, under the Business Source License 1.1. Anyone may read, audit and
  self-host it for their own organisation (the Additional Use Grant); offering it as a hosted registry service to
  third parties is not permitted. Each version converts to Apache-2.0 four years after its release, the longest
  delay BSL 1.1 allows. Security reviewers can read the code that handles their tokens; competitors cannot host it.

## 3. How developers and CI use it

Registry name used below: `acme`. Hostname: `acme.privatecrates.dev`.

### 3.1 The credential provider: one tool everywhere

Developers and CI use the same `.cargo/config.toml` and plain Cargo commands: `cargo build`, `cargo publish`,
`cargo yank`. Neither developers nor Cargo need a wrapper command.

```toml
[registries.acme]
index = "sparse+https://acme.privatecrates.dev/index/"
credential-provider = ["cargo-credential-privatecrates"]
```

`Cargo.toml`:

```toml
story_engine = { version = "0.2", registry = "acme" }
```

`cargo-credential-privatecrates` implements Cargo's credential provider protocol (`get`, `login` and `logout`). Cargo
tells it which operation it needs a token for, and for a publish it passes the crate's name, version and checksum.
The provider picks the credential from its environment:

| Where | Operation | Credential |
|---|---|---|
| GitHub Actions (with `id-token: write`) | read | Actions OIDC token exchanged for a one-hour read-only registry token (§6.4); cached until it expires |
| GitHub Actions (with `id-token: write`) | publish | Actions OIDC token bound to that crate, version and checksum (§3.4); never cached |
| A developer's machine | any | reader App user token from the device flow (below) |

On a developer's machine, the first time a token is needed the provider runs GitHub's device flow for the **reader
App** (§6.1): it prints a code, the developer approves it in the browser, and the provider stores the refresh token
in the operating system's keyring. On GitHub, the resulting user access token (`ghu_…`) can do only what the reader
App is allowed to do, which is read repository metadata; the registry accepts it as the developer's credential
(§6.1). It expires after 8 hours and is refreshed silently. The prompt beside the code tells the developer to enter
only a code their own terminal printed just now, because a code signs in whoever started the flow, with the access of
whoever approves it.
`cargo login --registry acme` runs the device flow on demand; `cargo logout --registry acme` deletes the stored
tokens.
The provider, in CI or on a developer's machine, and `cargo privatecrates` answer only for registries under
PrivateCrates' domains over https (`https://acme.privatecrates.dev`), and on loopback hosts
(`http://acme.localhost:8080`) for local development; any other registry is refused before a request is made.
Sign-ins and refreshes go to `https://github.com` whatever a registry answers, except that tests against a fake
GitHub may set `PRIVATECRATES_TRUST_REGISTRY_GITHUB_URL` to take a loopback registry's answer.

Installing it: `cargo binstall cargo-credential-privatecrates` on a developer's machine, or `cargo install
cargo-credential-privatecrates --locked` without cargo-binstall. Prebuilt, checksummed binaries are published with
every release (`SHA256SUMS`), built by the release workflow with GitHub artifact attestations. Each archive also
carries a minisign signature (`<archive>.sig`), made with a key pair the release run generates for that release alone
and deletes once it has signed; the public key is in each binary crate's `[package.metadata.binstall.signing]` on
crates.io at that version, and `cargo binstall` checks the signature before it installs. In CI, the workflows
we write use our composite action (§3.2), which downloads the binary for the runner, pinned to a version, and checks
it against `SHA256SUMS` and with `gh attestation verify` before installing it: seconds rather than a compile. The
other way is the same check as a plain-shell step (`privatecrates_common::install::ci_step`).

Other GitHub tokens (`gh auth token`, classic and fine-grained personal access tokens) are still accepted through
`cargo:token-from-stdout` for compatibility, but documentation steers towards the credential provider, because those
tokens are usually far broader than we need. Such a token can use the registry once a crate owned by one of its
repositories exists (§4.1); until then, a first publish goes through the credential provider or CI.

### 3.2 CI on GitHub Actions

No App to create and no secret to store. The provider is installed by our composite action
`instantstartup/privatecrates.dev/actions/install` (`actions/install/action.yml` in this repository), pinned by full
commit sha, never by tag. It is composite only and uses no other action; it asks for no token or permission beyond
the job's own `github.token`; and it fails closed: a version or tool outside what it accepts, a runner that isn't
Linux, a checksum or an attestation that doesn't verify each fail the step before anything is installed. Its
`version` input is the release without the `v`; its `tool` input is `cargo-credential-privatecrates` (the default),
`cargo-privatecrates` or `privatecrates-verify`.

It adds no trust: the binary is already trusted by its checksum and by the build attestation of our release workflow
at that version's tag, and the action is only the script that checks them, readable at the pinned commit.

```yaml
permissions:
  id-token: write
  contents: read
steps:
  - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1
  - uses: instantstartup/privatecrates.dev/actions/install@<full commit sha>
    with: { version: "0.4.0" }
  - run: cargo build --locked
```

For organisations that allow no third-party actions, the same check runs as a plain-shell step
(`privatecrates_common::install::ci_step`):

```yaml
  - name: Install cargo-credential-privatecrates (checksummed and attested)
    env: { GH_TOKEN: "${{ github.token }}", VERSION: "0.4.0" }
    run: |   # the release's archive for this runner, checked against SHA256SUMS and its build attestation
      …
```

`cargo install cargo-credential-privatecrates --locked` works too, but compiles for minutes unless cached.

The provider detects Actions from `ACTIONS_ID_TOKEN_REQUEST_URL`, requests an OIDC token with audience
`https://acme.privatecrates.dev`, and exchanges it at `POST /api/v1/oidc/exchange` for a read-only registry token.

If `id-token: write` is missing, the provider fails with a message saying exactly which line to add, rather than
falling back to the device flow, which would hang in CI.

Workflows triggered from forks do not receive OIDC tokens, so they cannot read private crates. That is the intended
behaviour.

### 3.3 Docker builds and CI outside GitHub

At launch, only GitHub Actions is supported for CI, so that no long-lived credential exists anywhere. Other
environments get their dependencies from a GitHub Actions job:
- **Build the image in GitHub Actions** and push it to a container registry the platform deploys from. The registry
  token is available to a BuildKit secret mount (`RUN --mount=type=secret`), never to an image layer.
- **Or vendor:** run `cargo vendor` in GitHub Actions and hand the vendored tree to the external build, which then
  needs no registry access.

Platforms that build the image themselves from Git (Railway, Render and others) cannot use either route without
changing how they deploy. They use a fine-grained GitHub token instead, created by a person on a service account
with only *Metadata: Read-only* on the repositories whose crates the app needs; the registry checks it like any
other GitHub token (§6.6), and GitHub creates, expires and revokes it. It reaches `cargo build` as `cargo:token`,
through a BuildKit secret mount where the platform has one (Render), or a build `ARG` declared only in a build stage
the final image does not inherit (Railway, which offers only `ARG`s). `/docs/deploy` has the Dockerfiles.

Support for other CI (GitLab, Buildkite and CircleCI all issue OIDC tokens) can be added later by mapping their
claims to a GitHub repository; it is not a launch requirement.

### 3.4 A publisher

Publishing is plain `cargo publish --registry acme`. What differs is where it runs.

**From GitHub Actions (the default, with provenance):**

```yaml
on:
  push:
    tags: ["v*"]
permissions:
  id-token: write
  contents: read
jobs:
  publish:
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1
      - …   # install the credential provider (§3.2)
      - run: cargo publish --registry acme
```

Cargo packages the crate and asks the provider for a publish token, passing the name, version and checksum of the
exact `.crate` it is about to upload. The provider requests an Actions OIDC token whose audience binds it to those:
`https://acme.privatecrates.dev/publish/{name}/{version}/{sha256}`. It answers Cargo with that token, marked as not
cacheable and valid for this operation only.

The service accepts the publish only if the audience matches the uploaded bytes, the token's `repository_id` is the
crate's owning repository, its workflow (and environment and ref, if configured) is allowed in
`owners/{name}.toml` (§5), the run was triggered by `push`, `release` or `workflow_dispatch`, and the person who
started it can create releases in the owning repository (§6.4). A workflow of another repository is told which
repository owns the crate (`publish::not_owning_repository`) only when the run's actor can read that repository;
otherwise the answer is not found, as for a crate it cannot read. The token is stored with the release as its
provenance (§10.3). Because it names one immutable version and checksum, it cannot be replayed for anything else.
Publishing a whole workspace works the same way: Cargo asks for one token per crate.

**From a developer's machine:** the same command, but by default it is refused with an error that explains why and
includes the workflow above, ready to paste:

```
error: story_engine is published from CI only, so every version has verifiable provenance.
       Add .github/workflows/publish.yml (see https://acme.privatecrates.dev/login#publish) and push a tag.
```

Publishing from developers' machines is the organisation's choice, made when the registry is created:
`allow_manual_publish` in `privatecrates.toml` is the default for every repository, a `[repositories.<name>]` table
overrides it for one repository (both ways), and a crate's owners file can allow it for that crate alone (§5). Where
it is allowed, anyone with Write access to the owning repository can publish from their machine, first versions
included, if the package was built from a clean git checkout: Cargo's `.cargo_vcs_info.json` must name a commit and
not be dirty, and the commit is recorded with the publisher. The commit is the publisher's claim, not provenance: such
versions have none, and the verifier, search and the compliance dashboard label them as manual publishes.

**A brand-new crate** is first published from CI too (§6.2), so its first version always has provenance. The error
above tells a developer who tries it from their machine what to do.

**Who may publish.** One rule, from CI and from a machine alike: only people who can create releases in a crate's
owning repository, meaning GitHub's Write, Maintain or Admin role (a custom role counts as the role it is based on),
may publish the crate. Triage and Read are not enough. A workflow run must also have been triggered by an event only
such people can cause: `push`, `release` or `workflow_dispatch`. Bots, which cannot hold a role, may publish only
when listed by id in `publish_bots` in the crate's owners file (§5, §6.4).

Yanking and unyanking (`cargo yank`) are allowed to anyone with push access, from a machine or CI, without
provenance: yanking a bad version must be quick, it does not change any bytes, and it can be undone.

## 4. Cargo protocol surface

All paths are relative to the tenant's base URL (e.g. `https://acme.privatecrates.dev`). Every endpoint except
the unauthenticated `config.json` probe, `/login` and `/healthz` requires a token.

| Method and path | Purpose | Permission |
|---|---|---|
| `GET /index/config.json` | Registry configuration | Unauthenticated: 401. Authenticated: caller can read at least one repository in the tenant other than the storage repository (below). |
| `GET /index/{prefix}/{name}` | Sparse index file for one crate, served only when the registry wrote it (§10.3) | read on the crate's owning repository |
| `GET /api/v1/crates/{name}/{version}/download` | Download a `.crate` | read on the owning repository |
| `PUT /api/v1/crates/new` | Publish | a bound OIDC token from the owning repository's allowed workflow; or, if the crate allows manual publishing, push on the owning repository |
| `DELETE /api/v1/crates/{name}/{version}/yank` | Yank | push on the owning repository |
| `PUT /api/v1/crates/{name}/{version}/unyank` | Unyank | push on the owning repository |
| `GET /api/v1/crates?q=&per_page=` | Search (§9) | returns private crates the caller can read, then crates.io results |
| `POST /api/v1/oidc/exchange` | Actions OIDC token to read-only registry token (§6.4) | a valid OIDC token from a repository in the tenant |
| `POST /webhooks/github` | GitHub webhooks (§7) | valid `X-Hub-Signature-256` |

### 4.1 `config.json`

```json
{
  "dl": "https://acme.privatecrates.dev/api/v1/crates/{crate}/{version}/download",
  "api": "https://acme.privatecrates.dev",
  "auth-required": true
}
```

Cargo fetches `config.json` first. If that returns HTTP 401, Cargo retries with the token (RFC 3139). So an
unauthenticated request returns `401` with:

```
WWW-Authenticate: Cargo login_url="https://acme.privatecrates.dev/login"
```

`/login` is a static page explaining the credential provider, the `.cargo/config.toml` block and the CI action.

Because the check is "can read at least one repository in the tenant", outside collaborators with access to a single
repository can use that repository's crates and nothing else. Reading the storage repository never counts: only its
admins should be able to (§6.3). Through the credential provider, any other repository the reader App sees counts.
Other GitHub tokens (§3.1) cannot list those repositories, so for them only a repository that owns a crate counts: such
a token works once a crate owned by one of its repositories exists, and the first publish from a repository that owns
no crate yet goes through the credential provider or CI.

### 4.2 Sparse index files

The path layout follows the Cargo Book (names lowercased):

| Name length | Path |
|---|---|
| 1 character | `1/{name}` |
| 2 characters | `2/{name}` |
| 3 characters | `3/{first char}/{name}` |
| 4 or more | `{chars 1–2}/{chars 3–4}/{name}` |

Each file has one JSON line per published version, in publish order, in the index format from the Cargo Book:
- `name`, `vers`, `cksum` (sha256 of the `.crate`)
- `deps`, each with `name`, `req`, `features`, `optional`, `default_features`, `target`, `kind`, and optionally
  `registry` and `package`
- `features`, `features2` and `v` (2 when `features2` is present)
- `yanked`, `links`, `rust_version`

Dependencies from crates.io keep `"registry": "https://github.com/rust-lang/crates.io-index"`. Dependencies on the
tenant's own crates have no `registry` field.

Responses carry an `ETag` (the git blob sha of the file) and honour `If-None-Match` with `304`.

An unknown crate returns 404. So does a crate the caller cannot read, so that its existence is not revealed. The one
exception is SSO (§6.5).

### 4.3 Download

The service looks up the release asset for `{name}` and `{version}` (§5) and answers `302 Found` → the asset's
short-lived signed download URL, obtained with the tenant's **storage App** installation token:
- `GET /repos/{storage}/releases/assets/{id}` with `Accept: application/octet-stream`, without following the
  redirect;
- the `Location` header is returned to Cargo.

The signed URL is cached per crate version until 60 seconds before the expiry it states (an Azure-style `se`, an
S3-style `X-Amz-Date` plus `X-Amz-Expires`, or a `jwt` parameter's `exp`; the earliest if several), and for at most
30 minutes; a URL that states no expiry is kept for 60 seconds. A cached URL is never handed out with less than 60
seconds left, and a burst of CI jobs fetching the same crate costs one GitHub call, not one per job (§8). The asset
ID behind a version is cached forever: releases are immutable.

The bytes then come straight from GitHub's CDN. Cargo verifies them against `cksum` from the index. If the signed-URL
approach ever fails (for example, a proxy strips redirects), fall back to streaming the body.

### 4.4 Publish

Request body, from Cargo's web API: a 32-bit little-endian length, the JSON metadata, a 32-bit little-endian length,
then the `.crate` bytes.

Before any of the body is read, the publisher is identified from the `Authorization` header alone: a person who may
use the registry (§4.1), or a workflow in the organisation, from its OIDC token's signature, issuer and expiry. Anyone
else, and a read-only registry token, is refused there, and so is a body whose declared length passes the cap. The
body is then read up to the cap, and the OIDC token's audience checked once the bytes are known.

Validation, rejected with Cargo's error format `{"errors":[{"detail":"…"}]}` and a plain-words message:
1. **Token:** either
   - a bound OIDC token (§6.4) whose audience names this crate, version and the sha256 of the uploaded bytes, from the
     owning repository and an allowed workflow; or
   - where manual publishing is allowed for the crate (§3.4), a token whose user has push permission on the owning
     repository, and a `.crate` packaged from a clean git checkout (`publish::not_clean` otherwise).
   For a crate's first publish, see §6.2.
2. **Name:** a valid crate name, not reserved. If the name also exists on crates.io, the publish is refused, unless
   `name_clash = "warn"` in `privatecrates.toml`; see §9.3.
3. **Version:** valid semver, and not already in the index. Versions are immutable; a yanked version cannot be
   re-published.
4. **Size:** the `.crate` is at most `MAX_CRATE_BYTES` (default 20 MiB).
5. **Metadata:** the `.crate` is a gzip tar whose `Cargo.toml` agrees with the metadata on name, version,
   dependencies, features, `links` and `rust-version`. Its entries are regular files and directories only, and it
   unpacks to at most 100 times its compressed size (at least 16 MiB, at most 512 MiB).
6. **Dependencies:** each one is either in this registry (and readable by the publisher) or from crates.io. Any
   other registry is refused.

Steps, in an order chosen so that a crash never leaves the index pointing at a missing or mutable file:
1. Compute the sha256. For a bound OIDC token, it must equal the checksum in the token's audience.
2. For a crate's first publish, check again, under the crate's lock, that no crate Cargo takes for this name has an
   owner (`publish::created_concurrently` otherwise; a retry gets the usual answer), and create `owners/{name}.toml`
   (§6.2). A failure or crash after it, such as a refusal at step 5, leaves the name recorded for this repository
   with no version, which the same repository's retry publishes.
3. Create a **draft** release tagged `{name}-{version}` and upload two assets to it: `{name}-{version}.crate` and,
   for a trusted publish, `{name}-{version}.provenance.jwt` (the OIDC token, §10.3). A stale draft left by an
   earlier failed attempt, among the repository's newest 100 releases, is deleted first; an older one stays an
   untagged draft no reader sees.
4. Check that the `digest` GitHub reports for the `.crate` asset equals the computed sha256.
5. Publish the release. The storage repository has immutable releases enabled (§5), so from this point the tag and
   both assets can never be changed. Check that the published release reports `immutable: true`. If it does not, delete
   the release and refuse the publish with an error telling the organisation to enable immutable releases.
6. Append the index line with the GitHub Contents API, using the file's current blob sha for optimistic concurrency.
   On a sha conflict (a concurrent publish), re-read and retry up to 5 times.
7. Update the caches and the search index, then respond
   `200 {"warnings":{"invalid_categories":[],"invalid_badges":[],"other":[]}}`, with any warning in `other`.

If a crash happens between steps 5 and 6, a retried publish finds a published release with no index line. If its
`.crate` digest matches and, for a publish from a workflow, it holds the provenance file, it is reused and step 6
runs. If not, the version is taken for good (the release is immutable), and the publish is refused with a message to
publish a new version.

### 4.5 Yank and unyank

Rewrite the crate's index file with `yanked` flipped for that version (optimistic concurrency as in §4.4), then
respond `{"ok": true}`. Assets are never deleted.

## 5. GitHub storage layout

One private **storage repository** per tenant, created by the customer (conventionally `{org}/crates-store`), with
**immutable releases enabled**. Only the storage App is installed on it. Neither App has repository administration
permission, so the service cannot turn immutability off.

Only the storage repository's admins should be able to read it. It holds every crate's files, so per-crate read
limits (§6) hold only while the storage repository is readable by its admins alone: an outside collaborator, a team or
the organisation's base permission that reads it reads every crate. GitHub grants that read, not the service, so the
set-up checklist checks it: when the checklist reads GitHub, at most once every 30 seconds per organisation and again
after a webhook about it, its `storage_access` step lists the repository's collaborators
(`GET /repos/{owner}/{repo}/collaborators?affiliation=all`, with the storage App's token, which reads metadata) and
warns admins while any account that is not an admin can read it, naming the fix (no access there, and a base permission of
No permission). The warning holds nothing back: the registry keeps serving.

Only its admins should be able to write to it as well: an index file changed by anything but the registry, or set
back to an earlier version, is not served, and its crate can't be published or yanked until an admin restores the file
as the registry last wrote it (§10.3).

The storage repository can change while it holds no crates: an admin selects another repository for the storage App,
and the set-up checklist checks it as at first setup. Once it holds crates it is fixed, by its GitHub repository ID
(§10.1), as builds check each crate's index history there (§10.3) and crates copied elsewhere would lose it. Renaming
the repository keeps serving, under its new name. Moving the storage App off it stops the registry being served,
its name held, until the App is put back; the checklist names the repository to put it back on. Support may delete the
record on an admin's request (`docs/deploy.md` §6.4), which lets the storage repository change again.

```
crates-store/
  privatecrates.toml              # tenant settings
  index/                      # sparse index files, same layout as §4.2
    st/or/story_engine
  owners/                     # which repository governs each crate (§6)
    story_engine.toml
  README.md
```

`privatecrates.toml`:

```toml
slug = "acme"                 # hostname and suggested registry name
name_clash = "refuse"         # "refuse" (default) or "warn" when a crate name also exists on crates.io
ci_read = "same-access"       # what an Actions OIDC token may read (§6.4): "same-access" (default) or "organisation"
allow_manual_publish = false  # the default: may crates also be published from developers' machines (§3.4)

[repositories.tools]          # one repository's own settings, by name (current, or as at its first publish)
allow_manual_publish = true
```

`owners/story_engine.toml`:

```toml
repository_id = 123456789                        # authoritative; survives renames and transfers
repository = "worldbuilding-dev/story-engine"    # for humans, updated on rename (§7)
publish_workflows = ["release.yml"]              # trusted publishing: allowed workflow files in that repository
publish_environment = "crates"                   # optional: require this GitHub environment (e.g. with reviewers)
publish_refs = ["refs/tags/*"]                   # optional: git refs whose workflow runs may publish
allow_manual_publish = false                     # default; true allows `cargo publish` from machines, without provenance
# optional: bots whose runs may publish, by account id (§6.4)
publish_bots = [{ login = "release-please[bot]", id = 123456 }]
```

`publish_environment` lets a customer require GitHub's environment protection rules, such as a required reviewer,
before a version can be published: a two-person rule enforced by GitHub, not by us. `publish_refs` limits publishing
to runs on those refs, such as release tags; without `publish_environment`, anyone with Write access who can push a
matching ref can still publish.

- **Crate files:** one immutable GitHub Release per crate version, tagged `{name}-{version}` (e.g.
  `story_engine-0.2.0`), with the asset `{name}-{version}.crate` and, for trusted publishes,
  `{name}-{version}.provenance.jwt`.
- **Retention:** every version is kept forever. Cargo needs yanked versions to stay downloadable for existing
  lockfiles, and immutable releases make the history tamper-proof. Nothing is ever pruned.
- **Why a separate storage repository:** writes happen in one place, the storage App needs write access to only one
  repository, and the crates' own repositories keep clean release pages. Permissions still come from each crate's
  own repository (§6).
- **Settings are in the repository**, not in a database: customers can read and change them with a pull request, and
  the history is their audit log.

## 6. Authorisation model: GitHub permissions are the registry permissions

### 6.1 Two GitHub Apps

GitHub App permissions apply to every repository in an installation. One App with contents write, installed on the
crates' repositories, could write to all of them. So there are two:

| App | Installed on | Permissions | Used for |
|---|---|---|---|
| **reader** | all repositories (or those owning crates) | metadata read; organisation members read | user sign-in (device flow), permission lookups, most webhooks |
| **storage** | the storage repository only | contents read and write | index and release reads and writes, signed download URLs, push webhooks |

The account page shows admins each App's installation, its selected repositories and a link to configure it on GitHub,
and warns when the storage App reaches anything other than the storage repository alone.

A developer's `ghu_` token comes from the reader App, so on GitHub it can list repository metadata and nothing more.
The registry accepts it as that developer's credential: it reads every crate the developer can read, yanks where
they have push, and publishes where the crate allows manual publishing and they have push (§3.4). It expires after
8 hours, and the refresh token the credential provider keeps renews it. Signing out everywhere on the account page
has GitHub revoke the developer's authorisation of the reader App, refresh tokens included, and the
`github_app_authorization` webhook (§7) drops their cached access; access removed on GitHub ends it the same way, or
at the latest when the cache period ends (§8).

### 6.2 Owning repository

Each crate has one, recorded in `owners/{name}.toml` at its first publish. It is stored by repository ID, so renames
and transfers inside the organisation do not break it.

**First publish.** There is no owners file yet, so:
- the name may not equal an existing crate's once `-` and `_` are taken alike, as Cargo takes them
  (`publish::name_taken`, naming the existing crate to a publisher who can read it; to anyone else the answer is not
  found, as for a crate they cannot read);
- `package.repository` in the crate's metadata must point at a repository in the tenant's organisation;
- the bound OIDC token's `repository_id` must be that repository;
- the service creates `owners/{name}.toml` with that repository and the token's workflow file as the only entry in
  `publish_workflows`, in the same publish.

Where manual publishing is allowed for the repository `package.repository` names (§3.4), a first publish can instead
come from a developer's machine: the user must be able to read and push to that repository, and the owners file is
created with an empty `publish_workflows`, meaning any workflow in the owning repository may publish later versions
(narrow it by listing workflows). Otherwise a crate's first version always has provenance.

Changing a crate's owning repository or its trusted-publishing workflows is an administrator's edit to
`owners/{name}.toml`. It is deliberately not an API.

If the owning repository is deleted, leaves the organisation or is no longer among the repositories the reader App is
installed on, the crate stays readable only by organisation owners until an administrator assigns a new owner.

### 6.3 Developers: one repository-set lookup per user

For a reader App user token, the service makes one paginated call,
`GET /user/installations/{installation_id}/repositories` (100 per page), which lists every repository in the
installation the user can access, with their `permissions`. The resulting set of repository IDs, and the subset with
push permission, is cached by sha256(token) (§8).

Every read check (index, download, search, `config.json`) is answered from that set. A developer costs one to three
GitHub calls per cache period, however many crates they build or search.

For other token types (personal access tokens, `gh` OAuth tokens), which cannot list installation repositories, the
service falls back to `GET /repos/{owner}/{repo}` per owning repository the reader App still sees, cached per (token
hash, repository). Such a token uses the registry when it reads at least one owning repository; reading the storage
repository does not count (§5).

### 6.4 CI: Actions OIDC

Every Actions OIDC token is checked for:
- its signature, against GitHub's published signing keys (cached);
- its expiry;
- `repository_owner_id`, which must be the tenant's organisation;
- its audience, which depends on the use (below).

**Reading.** `POST /api/v1/oidc/exchange` accepts a token whose audience is the tenant's base URL. It returns a
read-only registry token (`pcr_…`): an ES256 JWT signed by the service (key in a KMS, §10.2), valid for one hour, naming
the server that issued it (`iss`, the service's URL; another deployment refuses it) and carrying the tenant,
`repository_id` and the run's `actor` and `actor_id`. The service verifies it without storing it.
- With `ci_read = "same-access"` (the default), it reads a crate when the crate's owning repository is the workflow's
  own repository, or when the run's actor can read the owning repository: any permission but `none`. The service asks
  `GET /repositories/{id}/collaborators/{actor}/permission` with the reader App's installation token, by the owners
  file's `repository_id`, checks the answer is about `actor_id`, and caches it for a minute. A token that names no
  actor reads only its own repository's crates. A bot (Dependabot, Renovate, `release-please[bot]`) holds no
  repository role, so a run a bot starts reads only its own repository's crates; set `ci_read = "organisation"` for
  such runs to read the others. A workflow's publish checks its dependencies by the same rule, and refuses a
  dependency that is missing or that it cannot read with one answer, `publish::workflow_dependency_not_found`.
- With `ci_read = "organisation"`, an opt-in, any workflow in the organisation reads every crate in the tenant.
- A run started by `pull_request_target` gets no token (`auth::oidc_event_refused`), under either setting: it runs
  with the repository's OIDC token, yet may run code from outside the repository.

A leaked `pcr_` token expires within the hour. To revoke sooner, rotate the signing key; that invalidates every
outstanding token, which costs CI jobs a fresh exchange at most. The distinctive prefix lets us apply to GitHub's
secret scanning partner programme, so leaks in public code are reported to us.

**Publishing.** There is no exchange: the bound OIDC token, requested by the credential provider (§3.4), is sent
as the publish credential itself. Its
audience, `{base_url}/publish/{name}/{version}/{sha256}`, must match the request exactly. Then:
- `repository_id` must equal the owners file's (or satisfy the first-publish rule, §6.2);
- the workflow file from `job_workflow_ref` must be listed in `publish_workflows`;
- if `publish_environment` is set, the token's `environment` claim must equal it;
- if `publish_refs` is set, the token's `ref` must match one of its entries (an entry ending in `*` matches by
  prefix), or the publish is refused with `publish::ref_not_allowed`;
- `event_name` must be `push`, `release` or `workflow_dispatch`, which only someone with Write access to the
  repository can cause. Anything else is refused with `publish::trigger_not_allowed`: `pull_request_target`,
  `issue_comment`, `pull_request`, `workflow_run`, `schedule`, `merge_group`, `repository_dispatch` and the rest can
  run a workflow for people without Write access, or with no person behind it;
- the run's `actor` must currently be able to create releases in the owning repository. The service asks
  `GET /repos/{owner}/{repo}/collaborators/{actor}/permission` with the reader App's installation token (metadata
  read is enough) and accepts `permission` `write` or `admin` only: GitHub reports Maintain as `write` and Triage as
  `read`. The response's `user.id` must equal the token's `actor_id`, so a login renamed since the run started
  cannot stand for someone else. Not a collaborator (404) is a refusal. The answer is cached per (reader installation,
  repository ID, actor ID) for at most 60 seconds, as is the reading answer above; both are dropped when a webhook
  changes that installation's permissions or the actor's (§7). A refusal is `publish::actor_cannot_release`, naming
  the actor and the repository;
- a bot (a login ending in `[bot]`, such as `release-please[bot]`) cannot hold a repository role, so it may publish
  only when its account id (the token's `actor_id`) is listed in the owners file's `publish_bots` as
  `{ login, id }`; the login is for people reading the file, and is not compared. The id is found with
  `gh api users/<login> --jq .id`. An entry with a login alone makes the owners file invalid. `github-actions[bot]`
  acts for every workflow of every repository, so it is refused even when listed. The trigger rule still applies.
  A crate's first publish has no owners file yet, so it must be started by a person.

The commit and release notes of a trusted publish name the actor, workflow, run, trigger and ref ("Published by
alice via workflow … (run 42, attempt 1), triggered by push on refs/tags/v1"), for the audit trail. The verifier
checks the trigger in the stored provenance (§10.3), but cannot re-check the actor: GitHub answers for current
permissions only, not for when a version was published.

Manual publishing (`allow_manual_publish`) applies the same rule to the developer's own token: GitHub's `push`
permission, which is true for Write, Maintain and Admin and false for Triage and Read.

This is trusted publishing: no publish secrets anywhere, and nothing that can publish any bytes other than the ones
the workflow built.

Permission checks for CI use our installation tokens, so CI never consumes a developer's rate limit.

### 6.5 SSO

When an organisation enforces SAML SSO, GitHub refuses calls with tokens that have not been authorised for it,
answering `403` with an `X-GitHub-SSO` header. The service turns that into a Cargo error saying the token needs SSO
authorisation, with the URL from the header, instead of the usual 404. This reveals nothing about any crate: the lack
of authorisation applies to the whole organisation.

How SSO applies differs by token type: classic personal access tokens and OAuth tokens must be explicitly authorised;
GitHub App user tokens depend on the user having an active SAML session. Both paths are tested against a
SAML-enabled test organisation before launch.

### 6.6 Tokens

Tokens are read from the raw `Authorization` header (Cargo sends the token verbatim; a `Bearer ` or `token ` prefix
is tolerated). Accepted:
- reader App user tokens (`ghu_…`), preferred for developers;
- read-only registry tokens from the OIDC exchange (`pcr_…`);
- bound Actions OIDC tokens, for publishing only;
- OAuth tokens (`gho_…`) and classic and fine-grained personal access tokens, for compatibility.

Caller tokens are never forwarded anywhere except GitHub's API, and only to make permission lookups on the caller's
behalf. Every storage read and write uses the storage App's installation token.

### 6.7 Registry names reveal nothing

Registry names are guessable (usually the organisation's login), so the registry must not confirm which
organisations use PrivateCrates, or which organisation a registry belongs to, to anyone who cannot use it:

- A well-formed name with no registry is served as an empty registry that nobody can use. Every request gets the
  answer a registry gives an outsider: 401 with Cargo's login challenge without a token, 403 `auth::no_access` for
  the registry's configuration, 404 for crates, and 403 `auth::workflow_outside_organisation` for an Actions token.
- The `/login` page is the same for every name and does not name the organisation; neither do the errors an outsider
  can receive.
- The subscription is checked only once the caller is known to be able to use the registry (§2.2); anyone else gets
  `auth::no_access`. A manual publish checks that the caller can use the registry before anything about its settings.
- Certificates are a single wildcard, so certificate transparency logs list no registry names.
- Choosing a registry name answers the same for a held name and a free one until `privatecrates.toml` naming it is
  written to the organisation's own storage repository. After that the name is either given to the organisation for
  good or not given, so each name tried past that point costs an organisation with both Apps installed and a storage
  repository.

Response times still differ slightly (a real registry makes more GitHub lookups for some callers); this reveals less
than the above did, and is accepted.

### 6.8 Personal accounts

A personal GitHub account can have a registry, as an organisation does. GitHub reports each installation's account
type; the tenant records it (`personal`).

- **Its only admin is its owner.** The account API treats the signed-in user's own login as an organisation they
  administer (GitHub has no membership for a personal account), and lists it first once the reader App is installed
  on it or it has a registry. Installations are looked up at `/users/{login}/installation` instead of
  `/orgs/{org}/installation`.
- **Reads** follow the reader App's installation as for an organisation: the owner and each repository's
  collaborators can read the crates of repositories they can read. The owner stands in for organisation owners where
  those may read a crate whose repository was deleted (§6.2).
- **Publishing** from Actions works unchanged: a personal repository's `repository_owner_id` is the account's ID.
- **Always free:** no member count is taken; the plan is `free`; the trial, Checkout, the billing portal and the
  billing email are refused with `409 billing::personal_account`.

## 7. Webhooks

Webhooks keep caches, tenants and search current without polling. They are an optimisation: GitHub does not
guarantee delivery, so the TTLs in §8 remain the upper bound on staleness. Every delivery is verified with
`X-Hub-Signature-256` and de-duplicated by `X-GitHub-Delivery`.

| Event | App | Effect |
|---|---|---|
| `installation` (created, deleted, suspend, unsuspend) | both | add, remove or suspend a tenant |
| `installation_repositories` (added, removed) | reader | drop the tenant's cached repository sets |
| `organization` (member_removed, member_added) | reader | drop that user's cached repository sets |
| `membership` (team membership added, removed) | reader | drop that user's cached repository sets |
| `team` (added_to_repository, removed_from_repository, edited) | reader | drop the tenant's cached repository sets |
| `member` (collaborator added, removed, edited) | reader | drop that user's cached repository sets |
| `repository` (renamed, transferred, deleted, visibility changed) | reader | handle owning repositories deleted or moved out (§6.2); drop the tenant's caches. Owners files are not rewritten: `repository_id` is authoritative, and the storage App may never change an existing owners file |
| `github_app_authorization` (revoked) | reader | drop that user's cached repository sets |
| `push` to the storage repository | storage | reload `privatecrates.toml`, `owners/` and changed index files; update the search index. For a storage repository no organisation is served from, a push to its default branch that changes `privatecrates.toml` asks for a discovery of that organisation; discoveries start at most every 10 s |

To drop a user's cached sets, the permission cache keeps a secondary index from GitHub user ID to token hashes.

With these, removing someone from the organisation or a team cuts off their access usually within seconds; without
the webhook, a developer's access ends at the cache TTL (`PERMISSION_TTL_SECS`, 5 minutes by default) at most, and a
CI token already issued (`pcr_`) ends within the hour (§6.4).

Stripe webhooks (`checkout.session.completed`, `customer.subscription.created|updated|deleted`) arrive at
`POST /webhooks/stripe`, verified with `Stripe-Signature`, and update the tenant's billing state.

Later: publish automatically when a version tag is pushed on an owning repository (trusted publishing covers most of
this need already).

## 8. Caching, rate limits and performance

- **Repository-set cache (§6.3):** keyed by sha256(token), holding repository IDs with read and push flags and the
  GitHub user ID. TTL `PERMISSION_TTL_SECS` (default 300), 30 seconds for failures. Cleared early by webhooks (§7).
  Tokens are never stored; only their hashes are used as keys.
- **Per-repository cache (fallback token types):** keyed by (sha256(token), repository ID), same TTLs.
- **Index cache:** index files by path with their GitHub blob sha as the ETag. Updated directly on publish, yank and
  unyank, and on storage-repository `push` webhooks, so steady-state reads cost no GitHub calls.
- **Owners and settings:** loaded at start and updated by `push` webhooks, with a conditional refresh every 10
  minutes as a backstop. A load missing many of them reads them from one archive of the storage repository, so a
  cold start costs the same few calls for any number of crates; a file from the archive is kept only when its git
  blob sha is the one the repository's tree names, and any other is fetched as its own blob. A load missing a few,
  as after a push, fetches each as its own blob.
- **Signed download URLs:** cached per crate version until 60 seconds before the expiry the URL states, at most 30
  minutes, or 60 seconds when it states none (§4.3).
- **GitHub unavailable or rate limited:** a request that needs GitHub answers 503 with `Retry-After`, which Cargo
  waits out and retries. That is GitHub's own wait when it is rate limited, and 30 seconds when GitHub can't be
  reached or answers 5xx (a 502, 503 or 504 is first retried twice, for methods safe to repeat); the same holds when
  the Actions OIDC signing keys can't be fetched. Cached reads keep being served.
- **Budgets:**
  - a developer: one to three calls on their own rate limit per cache period;
  - CI with OIDC: nothing on any user's rate limit; a few calls on our installation tokens per crate per URL
    minute;
  - an installation starts at 5,000 calls an hour and rises with the organisation's size.
- **Later, if a large tenant needs it:** cache `.crate` bytes in object storage with free egress (for example
  Cloudflare R2). Crates are immutable, so this is safe; GitHub stays the source of truth.
- **Targets:** cached requests under 20 ms; cold ones under 500 ms; publishing a 5 MB crate under 5 s.

## 9. Search

### 9.1 Private crates

Each tenant has an in-memory search index of its crates: name, description, keywords, categories and latest
non-yanked version, from the index files and the published metadata. It is built at start-up from the storage
repository with the storage App's token and updated on publish, yank and `push` webhooks. No user token is ever used
to build it. A tenant has a few hundred crates at most, so this is small; use `tantivy` only if simple ranking proves
insufficient.

Queries are filtered by the caller's cached repository set (§6.3), so search costs the caller no GitHub calls when
the set is cached.

### 9.2 crates.io results

`GET /api/v1/crates?q=` returns the caller's matching private crates first, then crates.io results for the same query.
- Private results are labelled in the description, e.g. `[acme] …`, because `cargo search` shows only names and
  descriptions. A developer should not add a crates.io crate with `registry = "acme"`.
- crates.io responses are cached briefly per query, and requests follow crates.io's crawler policy (identifying
  `User-Agent`, rate limit). Check the current policy when implementing.
- What crates.io receives from a search is the search text, and the name of each private crate on the page of
  results: one lookup per name, whose answer is cached for an hour; a failed lookup is not cached. The requests
  carry the service's identifying `User-Agent` and no organisation, user, token or version.
- The lookups a publish depends on (§9.3) take the rate limit's turns ahead of search and the compliance report's
  checks. Search and those checks wait for a turn only up to a bound; past it search answers as when crates.io is
  slow, and the compliance report lists each name it could not check as such, never as free of clashes.
- If crates.io is slow or down, private results are returned alone, and each one whose name has no cached answer
  says crates.io could not be checked for it.

### 9.3 Name clashes

A private crate whose name also exists on crates.io is a dependency-confusion risk: a developer who forgets
`registry = "acme"` gets the public crate. Publishing a clashing name is refused by default (§4.4).

Someone can also register a private crate's name on crates.io *after* it was published privately. So:
- the service checks a name at its first publish, sending crates.io the crate's name, flags clashes in search
  results, and lists them in the compliance report when it is opened, which looks up the name of every private
  crate in the registry the same way;
- the verifier reports clashes too (§10.3), daily and on every push in the customer's own CI, the one check that
  runs on a schedule;
- the documentation recommends reserving important names on crates.io with a placeholder crate.

## 10. Security

### 10.1 Trust boundary

What the service sees: caller tokens and crate bytes in transit during publish. What it stores durably: the records
below, in Postgres, and nothing else; everything else it keeps is a cache, keyed by token hashes. What it can do:
write to each tenant's storage repository, through the storage App.

| Table | What it holds | Personal data | Kept | Why not in the customer's repository |
|---|---|---|---|---|
| `terms_acceptances` | who accepted which version of the terms for which GitHub organisation, and when | yes: the GitHub IDs and logins of the admin who accepted the terms and of the account they accepted for | for as long as the organisation uses PrivateCrates, then for 6 years, as evidence of the agreement | it is our evidence of the acceptance, and the customer can delete their repository |
| `provenance_verdicts` | a SHA-256 fingerprint of each version whose provenance was verified, so it is checked once per version | no: the fingerprint names no crate | for as long as the service runs; a fingerprint names no crate and no person | a verdict found in a repository we write to would vouch for nothing |
| `index_heads` | for each index file, keyed by a SHA-256 fingerprint of the storage repository ID and its path: the git blob sha the registry last committed there, or that its App's history vouched for or refused; the blob sha of a commit the registry started there and has not yet recorded; and the GitHub ID of the organisation owning the repository | yes: the GitHub ID of the account owning the storage repository (a person's own ID for a personal account); the fingerprint names no crate | until 6 years after the organisation stops using PrivateCrates, or on its deletion request; names no crate | a record of what the registry wrote, kept where anyone who writes to the repository can change it, would vouch for nothing |
| `storage_repositories` | which repository holds each organisation's crates: its GitHub repository ID, the name it was last seen under, and when that was recorded, so the registry is never served from another repository | yes: the GitHub ID of the account owning the storage repository, and the repository's name, which holds that account's login (a person's own for a personal account) | until 6 years after the organisation stops using PrivateCrates, or on its deletion request | the repository an organisation's storage App selects is what it asks for; once that repository holds crates, serving from another would drop every crate |
| `slug_holders` | which GitHub organisation holds each registry name, since when, and when it stopped using PrivateCrates | yes: the GitHub ID of the account holding a registry name (a person's own ID for a personal account) | for as long as the organisation holds its names, then for 6 years after it stops using PrivateCrates, when its records are deleted and every name it held is free | the settings in a repository are what its organisation asks for; which organisation has a name can't depend on what another organisation's repository says |

This table is the single statement of what the service stores durably. `website/src/lib/durable-records.json`
mirrors it for the website, and `website/scripts/check-durable-records.js` (run by `pnpm lint`) fails unless this
table, that file and the tables the migrations in `crates/privatecrates-server/migrations` leave standing all name
the same tables, and unless each row's "Personal data" and "Kept" cells say what that file's `personal` and `kept`
say: "yes: " and its `personal`, or "no" first when it has none (apostrophes may be straight here). It also fails
on a sentence outside this section (in the website's source, this file, `docs/`, or the comments and strings of the
Rust under `crates/`) that names two of these records together by hand: pages render them from `durable-records.json`,
and documents point here.

Threats this design has to survive, and how:

| Threat | Outcome |
|---|---|
| A developer's `ghu_` token is stolen | On GitHub, the thief can list repository metadata. Through the registry it is the developer's credential: for up to 8 hours it reads every crate that developer can read, yanks where they have push, and publishes where the crate allows manual publishing and they have push; the refresh token, if taken too, renews it. Signing out everywhere ends it within seconds; access removed on GitHub ends it within the cache period (§6.1). |
| A `pcr_` token is stolen | The thief can read the tenant's crates for under an hour. |
| The storage App key is stolen, or the service is compromised | Published bytes cannot be changed (immutable releases). A malicious new version has no valid provenance, and a changed owners file or rewritten index line is not an App-authored append; the verifier reports all three. The exception is a crate that allows manual publishing: there, a forged version looks like a manual publish, which is why manual publishing is off by default and the verifier lists every manual publish for review. Deleting releases breaks downloads (availability) and is reported. The service could also hand a build an index line and `.crate` that are in no storage repository: the history check cannot see that, and the verifier's lockfile check, run on the build's Cargo.lock, reports it. A version a Cargo.lock already pins is held to its checksum by Cargo. |
| GitHub itself is compromised | Out of scope: GitHub is the root of trust by design. |

### 10.2 Controls

- **Tokens:** never logged, never stored, never forwarded to anything other than GitHub's API.
- **Narrow tokens by default:** developers hold reader App tokens, which read only metadata on GitHub and act as the
  developer on the registry for up to 8 hours; CI holds one-hour registry tokens with no GitHub access at all.
- **Keys in a KMS:** both Apps' private keys, and the key that signs registry tokens, live in a cloud KMS. The
  service asks the KMS to sign App JWTs and registry tokens; the keys never exist in the environment or on Railway.
  The session key is stored encrypted by a KMS key, and decrypted once at start into memory. The server's environment
  holds only a service-account credential, which can be revoked, that can ask the KMS to sign with those keys and
  decrypt the session key. A deployed server refuses to start with a private key or the session secret in its
  environment.
  A leaked storage App key could write to every tenant's storage repository. Immutable releases and provenance
  (§10.3) make such writes detectable; the KMS makes stealing the key far harder in the first place.
- **Least privilege:** the split between the reader and storage Apps (§6.1).
- **Transport:** HTTPS only, with HSTS.
- **No oracle:** a crate the caller cannot read is a 404, never a 403 (SSO errors excepted, §6.5).
- **Limits:** request bodies capped at `MAX_CRATE_BYTES` + metadata, a publish rate limit per publisher (user, or
  repository for workflows), and timeouts on every GitHub call. Checks with GitHub of tokens not cached are
  limited, each organisation to its own share and then the server as a whole; a token GitHub accepted in the last
  hours is checked again outside the limit, so its user is served while new tokens wait. Requests in flight are
  limited for the server as a whole, and each organisation's registry, and the webhooks, have their own share of
  that limit, so one registry's traffic leaves the others served; a request past either is answered 503 with
  `Retry-After`. A request's headers must arrive within 10 seconds, a connection with no request in flight is
  closed after the same 10 seconds (gracefully: what it is still sending is sent, and an HTTP/2 client gets a
  GOAWAY, for up to 10 seconds more), and the server holds at most 4,096 connections open, closing any past that as
  soon as it is accepted.

### 10.3 Integrity and provenance

- **Immutable releases:** once published, a release's tag and assets cannot be modified or deleted, and a deleted
  release's tag can never be reused. Enabling or disabling this needs repository administration, which neither App
  has. So the bytes behind `{name}-{version}` can never change, whoever holds our keys.
- **Checksums checked at publish:** the service computes the sha256 itself and checks it against the `digest` GitHub
  computes for the uploaded asset before publishing the release (§4.4).
- **Provenance:** a trusted publish stores the bound OIDC token as the release asset
  `{name}-{version}.provenance.jwt`. It is a statement signed by GitHub, not by us, that a specific workflow run in
  a specific repository asked to publish exactly this crate, version and sha256. We cannot forge it, and it cannot be
  reused for other bytes or another version.
- **Append-only index:** the service only ever appends lines or flips `yanked`. It refuses to rewrite a line any
  other way, even when asked by an administrator's edit arriving via `push`: such an edit is reported, not trusted.
  The service keeps, per index file, the git blob sha it last committed there (`index_heads`, §10.1), and it serves
  an index file, answers a download from it, lists it in search, takes it as a dependency, and publishes or yanks on
  top of it only while the file holds that blob. Any other blob is refused, an earlier one the service committed
  included. The new blob's sha is recorded as pending before each commit, as the last commit once GitHub accepts it,
  and as nothing once GitHub's answer shows the commit was not made. A pending blob found in the file is the
  service's own commit whose outcome it did not learn (it stopped, or GitHub's answer was lost), so it is served and
  recorded then, and the next commit started replaces it. At a path the service has not committed to
  since it began keeping this record, the blob found is judged once, the first time it is read: it is vouched for
  when the newest commit that touched the file is the storage App's, verified by GitHub, and holds that very blob;
  otherwise it is refused. A refused index file answers
  `registry::index_not_trusted` (409) until an admin restores the file to the registry's last commit of it; there
  is no fallback to an older version. A GitHub error while judging is the answer, and nothing is recorded, so the
  next read judges again.
- **Every write is a commit** in the customer's storage repository, made through the API by the storage App (so
  GitHub marks it verified), with the publisher's GitHub login in the commit message and the release notes.
- **Open-source verifier** (`privatecrates-verify`), which customers run in their own CI on every push to the storage
  repository and daily, and on pull requests that change `privatecrates.toml` (`--settings-only`), with a read-only
  token. An admin adds the workflow with their own account (the account page's pre-filled GitHub link, offered once
  the registry holds a published crate, or `cargo privatecrates add-verifier` at any time); our Apps never write it.
  A workflow that installs a release other than the one the current workflow pins may fail on every run, so the
  account page and the compliance report call it out of date and offer the current workflow, with GitHub's edit page.
  A failed run opens an issue in the storage repository, or comments on the one still open, from a job that runs
  only when the check fails; its `issues: write` is the workflow's only write permission, so everyone watching the
  repository is told, not only the run's actor.
  It reports:
  - any index history change other than App-authored appends and `yanked` flips;
  - any change to an existing `owners/` file or to an existing `privatecrates.toml` made by the storage App (the App
    only ever creates an owners file at a crate's first publish, and `privatecrates.toml` during onboarding; every
    other change there must come from a person);
  - any version whose release is missing, not immutable, or whose `.crate` digest differs from the index `cksum`;
  - any version whose provenance is missing (unless the crate allows manual publishing, in which case the version is
    listed as a manual publish), has an invalid GitHub signature, has an audience that does not name that crate,
    version and checksum, or names a repository, workflow, environment or ref that the owners file did not allow at
    the time, or a trigger other than `push`, `release` or `workflow_dispatch` (the actor's permission at the
    time cannot be re-checked, §6.4);
  - any version whose provenance or `.crate` release asset is larger than the verifier reads; that version is left
    unchecked and the others are checked;
  - crate names that clash with crates.io (§9.3);
  - a `privatecrates.toml` the service cannot serve the registry from (missing, unparseable or naming an invalid or
    reserved slug), checked with the service's own parser; `--settings-only` checks just that file, for a pull
    request;
  - with `--lockfile`, any package a build's Cargo.lock has from the registry that the storage repository's index
    does not hold with the same checksum, or that has no checksum. It reads a checkout of the storage repository's
    working tree, with no history, state or network, so it runs in a crate repository's own build workflow, which
    checks the storage repository out with a token that can read it. A Cargo.lock with no package from the registry
    is a warning, so a mistyped `--registry` is not quietly clean.

  GitHub rotates its OIDC signing keys, and old keys eventually disappear from its key set, so provenance must be
  verified while the key is still published. The verifier records the versions it has verified in a small state file
  in the customer's CI cache, outside the checkout it verifies (it refuses a state file inside it, where a commit
  could change it). It keeps there too every signing key it has fetched from GitHub's key set, so a version stays
  checkable while GitHub publishes its key or the verifier has seen it. A version signed by a key it never saw and
  GitHub no longer publishes is reported as that, an error kept apart from a forgery: it can be shown neither valid
  nor forged.

The pitch this supports: "don't trust us, verify us."

## 11. Implementation

- **Stack:** Rust, axum (HTTP), reqwest (GitHub and Stripe REST), serde, sha2, flate2 and tar (metadata check),
  jsonwebtoken (OIDC and registry tokens), moka (in-memory caches), apollo-errors (every server error has a stable
  code and HTTP status; the client tools use thiserror to stay small). The website is SvelteKit with Tailwind, built
  statically and served by the server. Check the latest version of every dependency when implementing.
- **Code layout (service):**
  - `tenant` (tenant discovery, `privatecrates.toml`, hostname routing)
  - `index` (paths and line format)
  - `publish` (body parsing and validation)
  - `github` (App JWTs via KMS, installation tokens, Contents API, Releases API, repository-set lookups)
  - `auth` (token extraction, repository-set cache, OIDC exchange, registry tokens, SSO errors)
  - `webhooks` (verification, de-duplication, cache and tenant updates)
  - `search` (per-tenant index, crates.io client)
  - `billing` (Stripe subscriptions, Checkout, portal, webhooks)
  - `account` and `session` (website sign-in, onboarding API)
  - `routes`
- **Separate crates, open source:** `cargo-credential-privatecrates` and `privatecrates-verify`, each released with prebuilt,
  attested binaries.
- **Configuration**, from the environment only; `docs/deploy.md` lists every variable per environment. The App
  private keys are Cloud KMS key versions in deployments (`READER_APP_KMS_KEY`, `STORAGE_APP_KMS_KEY`), with the PEM
  variables for local development. The session key is decrypted by Cloud KMS at start in deployments
  (`SESSION_KEY_KMS`, `SESSION_KEY_WRAPPED`), with `SESSION_SECRET` for local development. The registry-token signing
  key is a Cloud KMS EC P-256 key version in deployments (`REGISTRY_TOKEN_KMS_KEY`), whose public half the server
  fetches once at start to verify tokens, with `REGISTRY_TOKEN_PRIVATE_KEY` for local development. The deployments
  (`privatecrates.dev`, `dev.privatecrates.dev`) refuse the `*_PRIVATE_KEY` variables and `SESSION_SECRET` at start:
  they are for local development only.
- **Deployment:** one container on Railway, with health check `GET /healthz` (no GitHub calls: it reports
  whether the first tenant discovery has succeeded, 503 with the reason until then). Logs are structured,
  without tokens.
- **Conventions:** the same as worldbuilding.dev: clippy with warnings as errors, `cargo fmt`, tests as part of done,
  no dead code.

## 12. Later phases (the higher tier)

- **Hosted documentation:** `cargo doc` output for every published version, served under the same permissions. Builds
  run customer code (`build.rs`, proc-macros), so each runs in a throwaway sandbox with no network access. This is
  durable data beyond §10.1's records; add it to that table when it ships.
- **API search for coding agents:** a symbol index built from rustdoc JSON (nightly; the format changes), exposed as
  an MCP server, filtered by the caller's GitHub access.
- **Semver checks at publish:** run `cargo-semver-checks` and warn about breaking changes without a major bump.
- **Dependents view (opt-in):** which repositories depend on which versions. Needs contents read on consuming
  repositories, which works against least privilege, so it must be opt-in.
- **A web page** listing crates and versions the caller can read (GitHub sign-in).
- **Byte caching in object storage** (§8).

## 13. Testing

1. **Unit tests:**
   - index path layout;
   - index line encoding and decoding round trip against examples from the Cargo Book;
   - publish body parsing, including truncated and oversized bodies;
   - metadata and `.crate` consistency;
   - permission decisions from repository sets, including outside collaborators;
   - OIDC validation: signature, audience, expiry, wrong organisation, trusted-publishing workflow, environment
     and ref matching, the first-publish rule;
   - bound publish tokens: refused when the uploaded bytes, crate or version differ from the audience;
   - manual publishing refused unless the crate allows it;
   - registry token signing and verification;
   - webhook signature verification, de-duplication and the cache entries each event drops;
   - `X-GitHub-SSO` responses turned into the SSO error;
   - optimistic-concurrency retry;
   - append-only enforcement.
2. **Integration tests against a fake GitHub:** an in-process axum mock of the GitHub endpoints used (installations,
   installation repositories with permissions, repository metadata, Contents API with blob shas, Releases and assets,
   App token minting, the device flow, OIDC signing keys, webhook deliveries). A fake KMS signs with a local key. The
   service runs against it with two tenants, and the real `cargo` binary drives:
   - `cargo publish` through the credential provider, in a simulated Actions environment with a fake OIDC endpoint,
     of two crates, one depending on the other plus a crates.io dependency;
   - `cargo publish` of a workspace, one bound token per crate;
   - a consumer project with `cargo generate-lockfile` and `cargo fetch`, through the credential provider;
   - a CI-style fetch through the credential provider with an OIDC exchange, and the clear error when
     `id-token: write` is missing;
   - `cargo publish` from a developer's machine, refused by default with the CI instructions, and accepted once the
     crate allows it;
   - `cargo search` returning private and (mocked) crates.io results;
   - yank and unyank;
   - a second user without access, who gets 404 on the index and refused downloads and publishes;
   - a user removed by webhook, who loses access before the TTL expires;
   - a tenant that cannot see the other tenant's crates;
   - a concurrent publish of two different crates;
   - a re-publish of the same version, which is refused;
   - a crash between publishing the release and appending the index, then a retry with the same bytes (reused),
     with different bytes (refused), and a leftover holding the same bytes without provenance (refused);
   - a storage repository without immutable releases, where publishing is refused.
3. **Verifier tests:** storage repository histories that must pass (appends, yanks, manual publishes on a crate that
   allows them, an administrator's owners change) and ones that must be reported:
   - a rewritten index line, and a `cksum` that differs from the asset digest;
   - an App-authored change to an existing owners file or `privatecrates.toml`;
   - a version with no provenance, a forged or re-signed provenance token, and a genuine token reused for another
     version or checksum;
   - a provenance token from a workflow, environment or ref the owners file did not allow;
   - a deleted or mutable release.
4. **Load test against the fake GitHub:** start-up time, memory and GitHub calls from 10 to 10,000 organisations and
   for one organisation of 1,000 developers and 5,000 crates, serving during start-up, and the targets of §8
   (`docs/load-test.md`). The smallest size runs with the suite and pins its call counts.
5. **Live smoke tests, manual and off CI:** against a throwaway test organisation, publish `hello_privatecrates` with
   `cargo publish` from a real Actions workflow and consume it using the credential provider, `gh auth token` and an Actions OIDC token; repeat
   against a second test organisation with SAML SSO enforced.

## 14. Milestones

1. **Read path** (built): both Apps, `config.json` with 401, sparse index, downloads with signed-URL caching,
   repository-set permissions, SSO errors, the credential provider. There is no import tool: existing crates are
   published afresh from CI, so every version has provenance.
2. **Write path** (built): trusted publishing with bound OIDC tokens from the credential provider, immutable releases,
   provenance assets, yank and unyank, append-only enforcement, and `privatecrates-verify`.
3. **CI and freshness:** OIDC exchange for reads in the credential provider, prebuilt provider binaries, webhooks,
   search. Deploy on Railway and move
   worldbuilding.dev and the movie site from git dependencies to the registry, with their Railway images built in
   GitHub Actions (§3.3).
4. **Launch:** the website and onboarding, Stripe billing, dev and production environments, KMS-held keys.
5. **Later phases:** §12.

## 15. Open questions

None at present.

### To confirm in a test organisation before building on it

Every GitHub behaviour below is believed true from GitHub's documentation, and the design depends on it. Each is
exercised only against the fake GitHub in the tests (§13), which is written to match the belief. Each entry gives the
belief, its status, how a test organisation confirms it, and what the code does if it is not so.

1. **Installation repositories carry the user's permissions.** `GET /user/installations/{id}/repositories` returns
   each repository's `permissions`, `push` and `admin` included, for a user token of the reader App, which has only
   metadata read (§6.3).
   - Status: unconfirmed.
   - To confirm: sign in to the reader App as users with Read, Triage, Write, Maintain and Admin on one repository
     each, and record the `permissions` the call returns for each.
   - If not so: a listed repository without `permissions` fails the user's whole lookup with
     `github::permissions_missing`, answered as a 502 (`github::request_failed`) and never cached, so every read,
     yank and publish by that token is refused until GitHub's answer carries them again. A `permissions` object
     without `push` or `admin` reads that one as false, so a missing `push` is no push.
2. **Immutable releases hold against the storage App.** Turning immutable releases on or off needs repository
   administration, so an App with only contents write cannot turn them off; an App can publish a draft release with
   assets, after which the release reports `immutable: true`; and an immutable release's tag cannot be used again,
   even once the release is deleted. Whether an App with contents write can delete an immutable release or its tag
   is not known.
   - Status: unconfirmed. The fake lets the storage App delete an immutable release, and keeps its tag reserved.
   - To confirm: with the storage App's installation token on a test storage repository, publish a release, then try
     to turn immutable releases off, delete the release, and delete its tag; record each answer.
   - If not so: the index is written only after the published release reports `immutable: true` and its `.crate`
     digest matches (§4.4), so a mutable release is never indexed. A release removed after publishing is reported by
     the verifier as an error for that version (`its release is missing`), which fails its run (§10.3).
3. **GitHub issues an Actions OIDC token for the publish audience.** The audience
   `{base_url}/publish/{name}/{version}/{sha256}` is accepted at its longest. A base URL is `https://`, a registry
   name of at most 63 characters (`slug_is_valid` in `privatecrates-common`) and `.privatecrates.dev`: 89
   characters. With `/publish/`, a crate name of at most 64 characters (`MAX_LEN` in `privatecrates-common`'s
   `name` module), the two `/` and a 64-character hex sha256, the audience is 228 characters plus the version's
   length; the code caps a version's length nowhere but in `semver`'s parse, so `1.0.0` makes it 233. Its characters
   are lower-case letters, digits, `:`, `/`, `.`, `-` and `_`, and a version's upper-case letters and `+`.
   - Status: unconfirmed. The fake signs any audience.
   - To confirm: in a test organisation's workflow, request tokens for a 228-character audience with versions of 5,
     64 and 128 characters, one with a `+` build suffix, and record which are issued.
   - If not so: the runner gets no token, the credential provider fails, and nothing is published.
4. **Retired OIDC signing keys stay published for a while.** How long GitHub keeps a retired key in its published
   key set sets how promptly the verifier must run (§10.3).
   - Status: unconfirmed.
   - To confirm: record the key IDs in `https://token.actions.githubusercontent.com/.well-known/jwks` daily, and how
     long each stays after a new one appears.
   - If not so: the verifier remembers every key it has seen in its state file, so a version it checked once still
     checks after the key is retired. A version first checked after its key is gone is reported, not passed.
5. **The storage App's Contents API commits are verified and authored by its bot.** A commit the storage App makes
   through the Contents API is signed by GitHub, reported as verified, and its author is the App's bot account
   (`{app-slug}[bot]`).
   - Status: unconfirmed.
   - To confirm: publish a version to a test storage repository and record the commit's `verification.verified` and
     author login.
   - If not so: the verifier reports every index commit as not made by the storage App, an error that fails its run.
     It fails closed: a commit it cannot attribute is never passed.
6. **Release assets carry a digest.** GitHub reports a `digest` for each release asset.
   - Status: unconfirmed.
   - To confirm: upload an asset to a draft release in a test repository and record its `digest`.
   - If not so: a publish whose `.crate` has no digest is refused before the release is published (§4.4), and the
     verifier hashes the downloaded `.crate` itself.
7. **A reader App user token sees only the reader App's installations.** A `ghu_` token's `/user/installations`
   lists only installations of the App that issued it.
   - Status: unconfirmed.
   - To confirm: in a test organisation with both Apps installed, list `/user/installations` with a reader App user
     token, and call `/user/installations/{id}/repositories` with the storage App's installation ID.
   - If not so: the server never lists a user's installations; it asks only for the tenant's reader installation by
     its ID, so another App's installation never reaches an access decision.
8. **`installation` and `installation_repositories` events reach each App without subscribing to them** (§7,
   docs/deploy.md).
   - Status: unconfirmed.
   - To confirm: install, change the repositories of, and uninstall each App in a test organisation, and record
     the deliveries each App's webhook receives.
   - If not so: webhooks are an optimisation (§7). Cached access ends at its TTL (§8), and a new, changed or removed
     installation is found by the next discovery, which runs on a timer.
9. **Only GitHub.com's Actions OIDC issuer is accepted.** A deployment accepts tokens from one issuer,
   `https://token.actions.githubusercontent.com` by default (`OIDC_ISSUER`). This is a limit, not a belief: runners
   of GitHub Enterprise Server, or of an enterprise with its own issuer, cannot publish or exchange a token for
   reading.
   - Status: a limit of the design.
   - To confirm: nothing; a token from any other issuer is refused.

### Resolved

- **Name and domain:** PrivateCrates, at `privatecrates.dev`.
- **Credential provider name:** `cargo-credential-privatecrates`, following Cargo's naming convention for
  credential providers.
- **Licence:** BSL 1.1, converting to Apache-2.0 after four years (§2.4).
- **CI outside GitHub:** not at launch; no long-lived credentials (§3.3).
- **Railway builds:** Railway exposes build-time variables only as `ARG`s, so images are built in GitHub Actions or
  from vendored sources (§3.3).
- **Publishing:** plain `cargo publish`; from CI it carries provenance, and publishing from machines is opt-in per
  crate (§3.4). Cargo's credential provider protocol passes the crate's checksum with a publish request, so the
  provider can bind the token to the exact bytes without any wrapper.
- **Name clashes with crates.io:** refused by default, and checked afterwards in search, the compliance report and the
  customer's daily verifier run (§9.3).
- **Retention:** every version kept forever, enforced by immutable releases (§5).
- **Outside collaborators:** can use the crates of the repositories they can read (§4.1).

## References

- Cargo Book: [Registry Index](https://doc.rust-lang.org/cargo/reference/registry-index.html),
  [Registry Authentication](https://doc.rust-lang.org/cargo/reference/registry-authentication.html),
  [Credential Provider Protocol](https://doc.rust-lang.org/cargo/reference/credential-provider-protocol.html),
  [Specifying Dependencies](https://doc.rust-lang.org/cargo/reference/specifying-dependencies.html).
- [RFC 3139: Cargo alternative registry authentication](https://rust-lang.github.io/rfcs/3139-cargo-alternative-registry-auth.html).
- GitHub: [OpenID Connect in Actions](https://docs.github.com/en/actions/security-for-github-actions/security-hardening-your-deployments/about-security-hardening-with-openid-connect),
  [device flow for GitHub Apps](https://docs.github.com/en/apps/creating-github-apps/authenticating-with-a-github-app/generating-a-user-access-token-for-a-github-app),
  [webhook events](https://docs.github.com/en/webhooks/webhook-events-and-payloads),
  [Stripe Billing](https://docs.stripe.com/billing),
  [immutable releases](https://docs.github.com/en/code-security/concepts/supply-chain-security/immutable-releases),
  [release asset digests](https://github.blog/changelog/2025-06-03-releases-now-expose-digests-for-release-assets/),
  [installation repositories for a user token](https://docs.github.com/en/rest/apps/installations#list-repositories-accessible-to-the-user-access-token).
- Railway: [build-time and runtime secrets](https://docs.railway.com/guides/build-time-vs-runtime-secrets).
- [Business Source License 1.1](https://mariadb.com/bsl11/).
- [GitHub Packages: Cargo support request (community discussion #12067)](https://github.com/orgs/community/discussions/12067).
- [crates.io trusted publishing](https://crates.io/docs/trusted-publishing), the model for §3.4 and §6.4.
- Existing private registries for comparison: Cloudsmith, JFrog Artifactory, AWS CodeArtifact, Kellnr, Meuse.
