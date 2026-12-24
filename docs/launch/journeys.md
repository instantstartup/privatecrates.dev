# User journeys on dev

Each journey a person takes through PrivateCrates, walked from the code, tests and pages on `dev` at **35100a3**
(23 December 2026): the steps, what the person types or clicks, every wait and what decides its length, and every
error they can meet. It builds on [readiness.md](readiness.md) (what is ready for the paid launch) and
[walkthrough.md](walkthrough.md) (the founder's live run): it does not repeat their findings, and what only the live
site or GitHub's own pages can show is listed under [To check by hand](#to-check-by-hand).

Nothing here was run against a live server or a browser. Pages were read from their Svelte source
(`website/src/routes`, `website/src/lib/account`) and the mock API (`website/src/lib/mock/api.ts`); the server from
`crates/privatecrates-server`; the client tools from `crates/cargo-privatecrates`,
`crates/cargo-credential-privatecrates` and `crates/privatecrates-auth`.

`PREVIEW` is on (`website/src/lib/site.ts`, and the server's default in `config.rs`): every organisation is free and
there is no billing control on any page. Where a journey differs once it is off, both are given.

## Found

What the walk found, one line each, with the code or page that shows it; each is detailed in its journey below.

1. **The website can't check immutable releases**: the checklist asks for them last, and the registry view asks
   again with the link, but the step stays `unchecked` until the first publish (`immutable_releases_step` in
   `account.rs`). A first publish with the setting off fails with `publish::immutable_releases_disabled` (424), whose
   message says how to fix it; `cargo privatecrates setup` does check, with `gh`. Stops the first publish until an
   admin turns the setting on.
2. **An unparseable `privatecrates.toml`** leaves the registry unusable with no pointer to the cause: the checklist
   says only "invalid, or its registry name is taken" (`onboarding_doc`), and every request answers
   `registry::internal`, "internal error; please try again. If it keeps failing, see https://status.privatecrates.dev"
   (`From<TenantError>` in the server's `error.rs`). Stops everyone using the registry.
3. **Resolved: `cargo privatecrates setup`'s note on terms not accepted** said the registry keeps working even for an
   organisation over the free limit, whose registry `billing::terms_not_accepted` stops. When the plan step is to do,
   it now points at that step instead and claims nothing about what works (`terms_pending` in
   `crates/cargo-privatecrates/src/account.rs`). The step's detail says what the registry can still do (it keeps
   working with billing off; builds read until a date inside the read grace period; it has stopped once lapsed), then
   what to do (`inactive_standing` in the server's `account.rs`).
4. **Resolved: `cargo privatecrates doctor` read only the project's `.cargo/config.toml`**, while `/docs/setup` also
   offers `~/.cargo/config.toml`. It now reads Cargo's configuration files as Cargo does (`cargo_config.rs`).
5. **Resolved: `doctor` without `--crate` failed a project that only consumes crates**, on "no workflow runs cargo
   publish". The publishing checks now run only for a registry the project publishes to.
6. **The account page after Checkout** says "contact support" with no address to contact (`waitingForStripe` in
   `website/src/routes/account/+page.svelte`).
7. **Resolved: server errors that did not say what to do** (listed under
   [The server's error codes](#the-servers-error-codes)). Each now names a next step, `account::org_not_found` its
   likeliest cause, the reader App not installed, so `/docs/errors`'s "every one names what to do next" holds.
8. **Resolved: credential-provider and `cargo privatecrates` messages that did not say what to do** (listed under
   [The credential provider](#the-credential-provider-cargo-credential-privatecrates-privatecrates-auth) and
   [`cargo privatecrates`](#cargo-privatecrates-cratescargo-privatecratessrcerrorrs)). Each now names a next step,
   and a test over each crate's error type refuses a variant without one, by the server's rule
   (`privatecrates_testkit::next_step`). Cargo's own "registry URL not supported" is unchanged.
9. **Resolved: page claims the code did not back.** `/` and `/trust` say terms acceptances are the only thing stored,
   but provenance fingerprints are too (`migrations/0003_provenance_verdicts.sql`; `/trust` says so further down);
   `/trust` in preview lists "requests to join the preview" as stored, a table migration 0004 dropped; `/trust`'s
   "In logs" and Grafana rows say organisation, registry and crate names are logged, where the server logs the
   organisation's id and no crate names; `/trust`'s log retention names Railway's 30 days, and logs go nowhere else:
   Grafana Cloud is off in both environments (`deploy.md` §7) and no longer listed;
   `/docs/publishing` says the registry checks crates.io clashes daily, where the server checks when the compliance
   tab is opened and the daily check is the customer's verifier workflow. Each page now says what is stored and
   logged, the one log retention, and when the registry checks crates.io names.
10. **Resolved: per-OS guidance on the site.** `/docs/setup#per-os` says where each OS keeps the token, the file
    fallback over SSH, in containers and WSL, `PRIVATECRATES_CREDENTIAL_STORE`, `PRIVATECRATES_CONFIG_DIR`, the config
    directories, and the targets with no prebuilt binary (Windows on ARM64, musl), which compile from source. Journey 3
    has the table.
11. **Resolved: accessibility gaps in the markup** (listed under
    [Accessibility, from the markup](#accessibility-from-the-markup)). A form refused for a missing or wrong name or
    billing email now moves focus to that field, so a screen reader reads its problem; every wide table scrolls in a
    focusable, named region (`TableScroll.svelte`), which `pnpm lint` enforces; Escape cancels the **Sign out of
    every device** confirmation. No keyboard trap and no colour-only signal found. Contrast and screen-reader checks
    are still a person's.

## 1. A visitor

**Pages:** `/` (`website/src/routes/+page.svelte`), `/pricing`, `/security`, `/trust`.

| Question | First screen of `/` | Where the full answer is |
|---|---|---|
| What is it? | Yes: the h1 "Private Rust crates, signed for by GitHub" and the lede "A Cargo registry for your GitHub organisation …" | the three steps below the hero |
| What does it cost? | Yes, in small muted text under the buttons: "In preview: free … From general availability, free up to 5 members, then $10 a member a month up to $100, $250 above 50 members and $500 above 200, never more than $500" (paid: "Free for organisations with up to 5 members …") | `/pricing`, whose h1 is the price in both modes |
| Why trust it? | Only the h1's "signed for by GitHub"; the argument ("Security that was already yours") is the third section | `/trust` (what is held, subprocessors, certifications: "None yet"), `/docs/security` |

Whether the price line is on a phone's first screen depends on the hero's height at 390 px: `390_home.png` under
[Captures](#captures) shows it.

**Steps:** read `/`, then one of: **Set up your registry** (`/account`), **How to set up a registry**
(`/docs/setup`), **Pricing details**, or the header's Docs, Pricing, Trust. No waits: every page but `/account` and
`/docs/errors` is prerendered. `/docs/errors` loads its list from the server (`GET /api/errors`) and says "The error
list is not available right now" with a retry button when it cannot.

**Claims the code on dev does not back:**

| Page | Claim | What the code does |
|---|---|---|
| `/` ("We hold nothing that matters"), `/trust` hero and "Held by PrivateCrates" table, `/trust` "Limiting the damage" | the only thing stored is the record of terms acceptances | the same database also holds fingerprints of verified provenance (`migrations/0003_provenance_verdicts.sql`), which `/trust` itself describes a few paragraphs lower ("Stored: fingerprints of verified provenance") |
| `/trust` hero, while `PREVIEW` is on (as now) | "and requests to join the preview" are stored | that table was dropped (`migrations/0004_drop_invitation_requests.sql`) |
| `/trust` "In logs", and the Grafana Labs row once in `website/src/lib/trust.ts` (since removed) | logs hold organisation and registry names and crate names | the server logs organisations by id and keeps crate and organisation names out of its log lines (`publish.rs` logs `org_id` and `version`; `error.rs` `InternalReason`; `lib.rs` `telemetry_never_names_a_crate_or_organisation`). The page says more is logged than is |
| `/trust` "Logged" | logs are kept 30 days, Railway's retention | logs go to Grafana Cloud only with the `GRAFANA_CLOUD_*` variables set, which neither environment sets (`deploy.md` §7), so Railway's retention is the only one; `trust.ts` no longer lists Grafana Labs |
| `/docs/publishing` "Names that exist on crates.io" | "the registry checks daily" for crates.io name clashes | the server checks a tenant's names only when someone opens its compliance tab (`compliance.rs`, the `name_clash` risk, report cached for `REPORT_TTL`); the daily check is the verifier's own scheduled run in the customer's repository (`verifyWorkflow` in `snippets.ts`, `privatecrates-verify` `lib.rs`) |
| `/docs/errors` lede (fallback text) | "every one names what to do next" | several do not: see [journey 6](#6-errors) |

The `/`, `/trust`, `trust.ts` and `/docs/publishing` rows are fixed: those pages, and the DPA, now say what the code
above does.

**Could go:** nothing in this journey is a step a visitor must take.

## 2. An organisation's admin: sign-in to first registry

### On the website

The account page is `website/src/routes/account/+page.svelte`; its checklist is `Checklist.svelte`, fed by the
server's `onboarding_doc` (`crates/privatecrates-server/src/account.rs`), six steps in order: `reader_app`,
`storage_repo`, `storage_app` (`account/storage_step.rs`), `settings`, `plan`, `immutable_releases`. The App install
buttons open GitHub in the same tab, and GitHub sends the person back to `/account` with the organisation as `state`,
which selects it (`selection.ts`); the checklist then scrolls to its current step and focuses its button. The
new-repository button, and the storage App's installation-settings button shown when it sees the wrong repositories,
open a new tab, as GitHub sends no one back from those pages; when the person comes back to the tab the checklist
reloads itself (`visibilitychange` in `Checklist.svelte`). **I've done this: check again** does the same by hand.

For an organisation of 5 or fewer members, as admin (a GitHub organisation owner), with one organisation:

| # | Where | Clicks | What happens |
|---|---|---|---|
| 1 | `/` | **Set up your registry** | `/account`, signed out: "Sign in with GitHub to set up your registry" |
| 2 | `/account` | **Sign in with GitHub** | GitHub's authorisation page for the reader App (first time only) |
| 3 | GitHub | **Authorize** | back to `/account`: "Set up your first organisation" (no organisation has the reader App yet) |
| 4 | `/account` | **Set up a new organisation** | same tab: GitHub's install page for the reader App |
| 5–6 | GitHub | choose the organisation; **Install** (all repositories is GitHub's default) | the reader App is installed; GitHub sends the person back to `/account`, where one organisation is selected by itself (`selectedLogin` in `selection.ts`); step 1 is done |
| 7 | `/account` | **Create a new repository on GitHub ↗** | new tab: GitHub's new-repository form, filled in: owner, `crates-store`, private, description (`storage_repo_step`) |
| 8 | GitHub | **Create repository** | |
| 9 | browser | back to the PrivateCrates tab | step 2 is done once the reader App sees `crates-store` (`suggested_repo` in `onboarding_doc`) |
| 10 | `/account` | **Install the storage App on GitHub** | same tab: GitHub's install page with the organisation and `crates-store` pre-selected (`suggested_target_id`, `repository_ids[]` and `state` in `storage_app_step`) |
| 11 | GitHub | **Install** | back to `/account?state=acme&…`: acme is selected, step 3 is done when the App sees exactly one repository, and the name field has focus |
| 12–13 | `/account` | the name is filled in (the organisation's login, `suggested_slug`); tick the terms box; **Create registry** | the storage App commits `privatecrates.toml`; discovery runs; "Every step is done. Opening your registry…"; the plan step is done (free, or "Free during the preview"), so the checklist does not list it |
| 14 | `/account` | **Open the repository’s settings on GitHub ↗**, under "Before your first publish: turn on immutable releases" (`RegistryNextSteps.svelte`) | new tab: `crates-store`'s settings |
| 15–16 | GitHub | General → Releases → turn on immutable releases | never checked on the website (below); the prompt goes once a version is published |

About **16 clicks over 9 pages**, 5 of them GitHub's, plus whatever GitHub adds itself (a password or two-factor
prompt before an install, the organisation picker when the person is in several). That fits the setup page's "about
ten minutes" (`/docs/setup` lede) for someone who knows GitHub's settings pages; the slowest part is finding the
Releases section on the repository's settings page, which the link opens at its top.

Paid mode adds no step for an organisation over 5 members: the registry name's form also asks for a **Billing email**,
and its button reads **Create registry and start 3-month free trial** (`SlugForm.svelte`; test
`billing::the_settings_take_the_trials_billing_email`; the command line's set-up, test
`cli_setup::an_admin_starts_the_trial_with_a_billing_email`). If Stripe fails then, the registry exists but answers
`402` (`Standing::Lapsed` in `billing.rs` `standing`) until the trial starts: the plan step then offers the **Billing
email** field and **Start 3-month free trial** (`TrialForm.svelte`), and the periodic refresh starts it too (test
`billing::the_settings_succeed_whatever_the_trial_does`).

**Waits:**
- each return to the tab: one checklist reload (`onboarding_doc`);
- **Create registry**: one commit through the storage App, then `discover()`;
- an admin who is not an organisation owner: GitHub turns the install into a request to the owners, and the
  checklist waits on them with no deadline (the page says "it needs an organisation owner").

**Errors on the way:** a member who is not an admin sees every open step blocked, "Only admins of … can do this; ask
one of them" (test `cli_setup::members_see_the_checklist_but_cannot_act`). The storage App on the wrong repositories
is a warning with the fix and a link to the installation's settings (`storage_step.rs`, test
`the_step_names_what_the_app_sees_and_the_fix`). The name form checks the format and reserved names before sending
(`SlugForm.svelte`), then shows the server's `account::slug_taken`, `account::slug_reserved`,
`account::settings_exist`, `account::storage_not_ready` or `account::terms_not_accepted` under "The name was not
saved". A checklist that cannot load shows "The set-up checklist could not be loaded" with **Try again**. A sign-in
that expired mid-way adds "Your sign-in may have expired. Reload the page" to any error (`ErrorNotice.svelte`).

**Gaps found:**
- **Immutable releases are not checked on the website.** Neither App can read the setting, so the step stays
  `unchecked` until the first publish: the checklist asks for it last, and the registry view asks again with the
  link. A first publish with it off fails with `publish::immutable_releases_disabled` (424; test
  `registry::publishing_needs_immutable_releases`), which says what to do. The CLI does check it (below).
- **A broken `privatecrates.toml`.** The checklist's settings step says only "invalid, or its registry name is
  taken", without saying which (`onboarding_doc`); `TenantError::InvalidSettings` reaches callers as
  `registry::internal`, "internal error; please try again. If it keeps failing, see https://status.privatecrates.dev"
  (`error.rs`, `From<TenantError>`).
- After Stripe Checkout, if the subscription has not arrived after 10 polls 2 seconds apart, the page says "contact
  support" and names no address (`+page.svelte`, `waitingForStripe`).

### With the CLI

`cargo privatecrates setup <org>` (`crates/cargo-privatecrates/src/account.rs` `setup`, `describe`) prints the same
checklist, with for each step either a link a person must open ("A person must do this on GitHub, which has no API for
it"), or the command to run:

```sh
cargo binstall cargo-privatecrates          # or cargo install cargo-privatecrates --locked
cargo privatecrates login                   # device code: open the link, enter the code, approve
cargo privatecrates setup acme              # step 1: open the reader App's install link
cargo privatecrates setup acme --create-storage  # step 2: runs gh repo create and turns on immutable releases with the admin's own gh login
cargo privatecrates setup acme              # step 3: open the storage App's install link
cargo privatecrates setup acme --slug acme --accept-terms 2026-11-01
```

The CLI adds an `immutable_releases` step between the storage repository and the storage App, checked with the
admin's `gh` (`immutable_releases`); when `gh` cannot say, the step says so and gives the command (test
`cli_setup::an_admin_sets_up_a_registry`). Two installs stay in the browser either way: GitHub has no API to install
an App.

**Gap:** when an organisation's registry predates the current terms, `describe` adds "The registry keeps working,
reads and publishing included". In paid mode that is not so for an organisation over the free limit: it has stopped
until the terms are accepted (`billing::terms_not_accepted`; `keep_billing_in_step` in `lib.rs`), as the website's
`TermsBanner.svelte` says.

### Could go, and what the buyer still does

- **Could go:** the separate storage-repository step, if the storage App's install page created the repository; it
  cannot, by design: creating repositories needs administration rights, which could also turn immutable releases off
  (`storage_repo_step`'s comment, SPEC §6.1). The plan step for an organisation of 5 or fewer members asks nothing
  of the person and is already done by itself, so neither the checklist nor `cargo privatecrates setup` lists it (the
  onboarding document keeps it).
- **The buyer must still:** have an organisation owner install two Apps; keep the storage App on that one
  repository; turn on immutable releases; accept the terms; over 5 members, give a billing email and later a card;
  read the billing inbox (trial reminders, failed payments); and change settings and owners files by pull request.
  Recommended, not required: the verifier workflow (`RegistryNextSteps.svelte`), whose failures someone must watch.

## 3. A developer: first `cargo add` and `cargo build`

From `/docs/joining` and the account page's guide (`GettingStarted.svelte`):

1. **Install the credential provider:** `cargo binstall cargo-credential-privatecrates`, or
   `cargo install cargo-credential-privatecrates --locked`, which compiles it (minutes). cargo-binstall is a separate
   install the page assumes. It lands in Cargo's bin directory, which must be on `PATH` for Cargo to find the provider
   named in `credential-provider` (`cargo privatecrates doctor` checks this: `doctor.rs` `provider`).
2. **Config:** the project's `.cargo/config.toml` names the registry (`cargoConfig` in `snippets.ts`); someone commits
   it once per repository, or each developer puts it in `~/.cargo/config.toml` (`/docs/setup`).
3. **`cargo add story_engine --registry acme`**, or the dependency line by hand, then **`cargo build`**. The first
   request for the registry needs a token: the provider prints "To use https://acme.privatecrates.dev, sign in with
   GitHub: open https://github.com/login/device and enter the code …" (`device.rs` `sign_in`). The developer opens
   the link, types the 8-character code, and approves. "Signed in." and the build goes on. `cargo login --registry
   acme` does the same ahead of time; `cargo privatecrates login` signs in to every registry on the domain at once
   (test `credential_e2e::a_domain_wide_sign_in_serves_every_registry`).
4. Later builds are silent: the 8-hour token is refreshed from the stored refresh token (test
   `credential_e2e::a_developer_signs_in_once`).

**Waits:** the device flow waits for the approval until GitHub's code expires (the message says how many minutes),
polling every few seconds (`device.rs` `finish`); every request to PrivateCrates has a 30-second timeout
(`http()` in the provider). A build started by an editor has no terminal, so rather than wait it stops at once with
"not signed in … Run `cargo login --registry acme` in a terminal" (test
`credential_e2e::without_a_terminal_it_asks_for_cargo_login_instead_of_waiting`).

**What differs per OS** (`crates/privatecrates-auth/src/store.rs`, `.github/workflows/release.yml`):

| | Linux | macOS | Windows |
|---|---|---|---|
| Prebuilt for `cargo binstall` | x86_64 and aarch64, glibc | x86_64 and aarch64 | x86_64 only |
| Otherwise | musl (Alpine) and other targets compile with `cargo install` | — | ARM64 compiles with `cargo install` |
| Token kept in | the Secret Service over D-Bus (GNOME Keyring, KWallet) | the login Keychain | Credential Manager |
| Without a keyring | a file, `$XDG_CONFIG_HOME/privatecrates/credentials.json` or `~/.config/privatecrates/credentials.json`, readable only by the user, with a note on stderr: the usual case over SSH, in containers and in WSL | `credentials.json` in the config directory, readable only by the user | `credentials.json` in the config directory, in the user's own profile |
| Config directory (pending sign-ins, the file store) | `$XDG_CONFIG_HOME/privatecrates` or `~/.config/privatecrates` | `~/.config/privatecrates`, or `$XDG_CONFIG_HOME/privatecrates` when set | `%APPDATA%\privatecrates`, or `$XDG_CONFIG_HOME/privatecrates` when set |

`PRIVATECRATES_CONFIG_DIR` overrides every config directory above. `PRIVATECRATES_CREDENTIAL_STORE=file` forces the
file store, `keyring` forces the keyring and any other value is an error; every keyring failure names the `file`
setting. `/docs/setup#per-os` holds this table.

**`cargo privatecrates doctor`** (`doctor.rs` `run`) checks the registries in Cargo's configuration files, read as
Cargo reads them (the project's `.cargo/config.toml`, its ancestors' and `$CARGO_HOME/config.toml`), the provider on
`PATH`, that the registry answers and the sign-in can read it, and, unless `--crate` is given, the publishing set-up
of each registry the project publishes to (a package lists it in `publish`, or a workflow publishes there): the
workflow, `package.repository`, `publish`, the lockfile and packaging. `doctor --crate <name>` looks one dependency
up as its user would (`/docs/joining`, "A crate is not found").

**Gaps found:** none open; reading only the project's configuration, and failing a project that only consumes
crates on its missing publish workflow, are resolved.

**Could go:** the `.cargo/config.toml` copy in every repository, for teams that put it in `~/.cargo/config.toml`;
the cargo-binstall prerequisite, if the page offered a direct download. The sign-in itself cannot: it is what makes
GitHub's permissions apply.

**The buyer must still:** have each developer install the provider once and approve one sign-in per machine; keep
the registry block committed in each repository.

## 4. A publisher: first release from GitHub Actions

1. In the crate's repository: `cargo privatecrates init --registry acme` (`init.rs` `run`). It shows the plan and
   asks; `--dry-run` shows it only, `--yes` skips the question. It writes the registry block into
   `.cargo/config.toml`, `package.repository` from the `origin` remote, `publish = ["acme"]` on each crate, versions
   and `registry` on path dependencies inside a workspace, and `.github/workflows/publish.yml` (`init.rs`
   `workflow`).
2. Commit, open a pull request, merge.
3. `cargo privatecrates doctor` (optional): suggests a free tag and catches a stale `Cargo.lock`.
4. `git tag v0.1.0 && git push origin v0.1.0` (in a workspace, `<crate>-v0.1.0` for one crate).

**The workflow `init` writes:** on `push` of tags `v*` (and `*-v*` in a workspace); `permissions: id-token: write,
contents: read`; `runs-on: ubuntu-24.04`; checkout; an install step that downloads the provider's release for the
runner, checks it against `SHA256SUMS` and with `gh attestation verify` (`privatecrates_common::install::ci_step`);
then `cargo publish --registry acme`. The workspace version skips crates already published, so a failed run can be
re-run. No secrets.

**What the registry checks on the first publish** (SPEC §3.4, §6.2, §6.4; `publish.rs`): the OIDC token's audience
names this crate, version and checksum; `package.repository` names a repository in the organisation and the token's
`repository_id` is that repository (`publish::first_publish_repository`); the run was triggered by `push`,
`release` or `workflow_dispatch`; the person who pushed the tag can create releases there
(`publish::actor_cannot_release`, answer cached up to 60 seconds); the name is not on crates.io
(`publish::name_on_crates_io`, unless `name_clash = "warn"`); dependencies are in this registry or crates.io; and
the storage repository has immutable releases on (`publish::immutable_releases_disabled`). It then creates
`owners/<name>.toml` with this repository and workflow. Tests: `credential_e2e::publish_and_read_in_github_actions`,
`credential_e2e::publish_a_workspace_in_github_actions`,
`registry::first_publish_must_come_from_the_declared_repository`,
`publishers::only_push_release_and_workflow_dispatch_may_publish`.

**Waits:** the runner's queue; the install step (seconds); `cargo publish` uploads, then waits until the new version
is in the index; a failing OIDC endpoint is retried after 1, 2, 4 and 8 seconds (`actions.rs` `retrying`; test
`credential_e2e::a_failing_oidc_endpoint_is_retried`). The account page's guide shows the crate once the index has it.

**Immutable releases off:** the publish is refused with the setting's location and "nothing was published"; an admin
turns them on and the same tag's run is re-run.

**Could go:** steps 2 and 3 are the publisher's own review; the tag push cannot go, it is the event that proves a
person with Write access asked for the release.

**The buyer must still:** keep `id-token: write` in the workflow, push tags to release, edit `owners/<name>.toml` by
pull request to change who may publish, and reserve names that matter on crates.io.

## 5. Joining, leaving, paying

### Someone joining

They accept the organisation's invitation on GitHub (a pending invitation gives no access and is not counted as a
member), or are given access to a repository directly. Then journey 3.

**How long until the registry agrees:** what a person can read is one list of repositories per token, cached for
`PERMISSION_TTL_SECS` (default 300; `config.rs`), and a refused lookup for 30 seconds (SPEC §8). Someone who never
used the registry before has nothing cached: their first request is answered from GitHub at once. For someone already
signed in, the reader App's `organization`, `membership`, `member` and `team` webhooks drop the cached list
(`webhooks.rs` `handle`), so the change applies on their next request; without the webhook, within 5 minutes. Cargo's
own index cache may still need `cargo update` for a new version (`/docs/joining`, "Troubleshooting"). The joining page
says "within a few minutes". An organisation with SAML SSO also needs an active SSO session (`auth::sso_required`).

### Someone losing access

They are removed from the organisation or a team. The `organization` `member_removed` (or `membership`, `team`)
webhook drops their cached list and their next request is a 404 for the crate, or 403 `auth::no_access` for the
registry (test `webhooks::removing_a_member_cuts_off_access_at_once`); without the webhook, within 5 minutes. Crates
already downloaded stay in their local Cargo cache. **Sign out everywhere** on the account page revokes the person's
own tokens on every machine (test `account::signing_out_everywhere_ends_every_device_and_nobody_elses`).

### Someone paying, cancelling, or with a failed card

**Now (`PREVIEW` on):** every organisation is free. The checklist lists no plan step (it is done, with nothing to
choose); the registry panel shows "Free during the preview" with a link to the planned pricing (`RegistryPanel.svelte`);
the organisation list has one "Free during the preview" line in place of plan badges (`OrgList.svelte`). There is no
trial, card, subscribe or billing button; the server refuses those calls with `409 billing::preview` and never calls
Stripe (test `billing::the_preview_is_free_and_never_calls_stripe`).

**Once `PREVIEW` is off** (`billing.rs`, `RegistryPanel.svelte`, `/pricing`):

| Event | What the person sees | Waits and what decides them |
|---|---|---|
| Over 5 members at set-up | the registry name's form: billing email, **Create registry and start 3-month free trial**, "No card needed. Afterwards $N a month" | none: the trial starts on the request that creates the registry |
| Growing past 5 later | the trial starts by itself (test `billing::growing_past_the_limit_starts_the_trial`); "Add a billing email" callout for admins | the `member_added` webhook, or the next periodic refresh (`billing::REFRESH`, 10 minutes); member counts are re-read from GitHub at least daily (`members.rs` `COUNT_TTL`). Needs the terms accepted first |
| During the trial, no card | "The free trial ends on …" callout with **Add a card** (warning tone in the last 14 days); every `cargo publish` warns (test `billing::every_publish_warns_while_a_trial_has_no_card`) | 90 days |
| Add a card | **Add a card** / **Manage billing** open Stripe's portal; back on the account page | Stripe |
| Trial ends without a card | "Your registry is paused", "Publishing is stopped", reads until a date; **Subscribe, $N a month** opens Stripe Checkout (test `billing::a_trial_that_ends_without_a_card_is_cancelled`) | publishing stops at once; reads stop 14 days later (`READ_GRACE`; test `billing::a_lapsed_subscription_stops_publishing_then_reads`) |
| After Checkout | "Checkout complete. Waiting for Stripe to confirm …", then "Your subscription has started" | the Stripe webhook; the page polls 10 times, 2 seconds apart |
| Failed card | "The last payment failed", the registry keeps working; plan reads "Payment overdue" | Stripe's retry schedule (set in the Stripe dashboard, not in code); when Stripe gives up, as for a lapsed trial |
| Cancel | **Manage billing** → Stripe's portal → cancel at the period's end | publishing stops at the period's end, reads 14 days later |
| Shrinking to 5 or fewer | "… is free again": the subscription stays at no cost; cancelling is optional | the `member_removed` webhook or the refresh |

Errors a builder meets: `billing::publishing_paused` on publish and `billing::subscription_inactive` after the 14
days, both naming the account page; `billing::terms_not_accepted` for an organisation over the limit whose admin has
not accepted the terms, and `billing::trial_not_started` for one whose terms are accepted but whose trial has not
started yet. Members who are not admins see the state and "Ask an admin …" in place of the buttons.

**Could go:** the billing email step, if Stripe's portal collected it with the card; it is asked first so that the
trial-ending reminder reaches someone (`account.rs` `trial`).

**The buyer must still:** watch the billing inbox, add a card before the trial ends, and keep it valid.

## 6. Errors

Whether each message a person can meet says **what happened**, **what decided it** and **what to do**. Every one
not listed below says all three, or all that applies.

### The server's error codes

`crates/privatecrates-server/src/error.rs`, published at `/docs/errors` from `GET /api/errors` (test
`account::the_error_catalog_is_published`). The `webhook::*` and `billing::webhook_invalid` codes answer GitHub's and
Stripe's deliveries, not a person.

Every other code's message now names what to do next, and the server's test
`error::tests::every_error_names_a_next_step` refuses a new code without a next step, by the rule the client tools'
tests also use (`privatecrates_testkit::next_step`). The walk found these missing one;
each has it now. `registry::internal` still lacks part of what it was missing, and `auth::no_access` and
`registry::not_found` still cannot say which cause applies, by design:

| Code | Message at the walk | Was missing |
|---|---|---|
| `auth::registry_token_invalid` | the registry token is invalid or has expired | what to do (re-run the job) |
| `auth::oidc_token_invalid` | the OIDC token is invalid: {reason} | what to do |
| `auth::oidc_repository_missing` | the OIDC token has no valid repository_id | why, and what to do |
| `auth::workflow_outside_organisation` | the workflow's repository is not in the GitHub organisation … | what to do |
| `auth::push_required` | {action} needs push access to {repository} | what to do (ask for Write) |
| `auth::no_access` | you do not have access to any repository …, or there is no registry by this name | which, and what to do; what to do is now given; which stays unsaid by design (SPEC §6.7); it could name `doctor` |
| `registry::not_found` | not found | the same: what to do is now given; which stays unsaid by design; `/docs/joining` explains it |
| `publish::body_truncated` | the publish request body is truncated | why, what to do |
| `publish::metadata_invalid`, `publish::name_invalid`, `publish::crate_file_invalid` | the reason only | what to do |
| `publish::crate_too_large` | the .crate file is {size} bytes; the limit is {limit} | what to do (`exclude` in `Cargo.toml`) |
| `publish::workflow_elsewhere` | the publishing workflow must be defined in the crate's own repository | what decided it, what to do |
| `publish::not_owning_repository` | {name} is owned by {owner}; it cannot be published from {repository} | what to do (an admin edits the owners file) |
| `publish::environment_required` | {name} can only be published from a job in the `{environment}` GitHub environment | what to do (`environment:` on the job) |
| `publish::first_publish_repository` | … must come from the repository in its `package.repository` … | what to do |
| `publish::published_concurrently` | {name} {version} was published concurrently | what to do |
| `publish::dependency_not_found` | the dependency {name} is not in this registry | what to do (publish it first) |
| `publish::dependency_registry` | the dependency … is from another registry | what to do |
| `billing::subscription_inactive` | the subscription … is not active. An organisation admin can renew it at … | when and why it ended; an organisation whose trial never started now gets `billing::trial_not_started` |
| `billing::not_configured` | billing is not set up on this server | what to do (an operator's problem) |
| `billing::stripe_failed`, `github::request_failed` | a request to Stripe / GitHub failed; please try again | where to look if it keeps failing (the status page) |
| `account::cross_site_request` | this request must come from the PrivateCrates website | what to do |
| `account::org_not_found` | you are not a member of a GitHub organisation called {org} | the other cause (the reader App not installed or not approved), what to do |
| `request::body_too_large` | the request body is larger than the limit of {limit} bytes | what to do |
| `registry::internal` | internal error; please try again | what happened, still open: it also covers a `privatecrates.toml` that does not parse (Found item 2); where to look if it keeps failing, now given |

### `cargo privatecrates` (`crates/cargo-privatecrates/src/error.rs`)

`TermsRequired`, `NotSignedIn`, `Conflict` (`--force`) and the `Invalid` messages for flags, names, a missing
`Cargo.toml` and `login --finish` said what to do at the walk. Every message now does, and the test
`error::tests::every_cli_error_names_a_next_step` refuses a new variant without a next step; `Auth`, `Api` and
`Invalid` are exempt, their text coming from `privatecrates-auth`, the server and each call site. The walk found
these missing one; each has it now:

| Message at the walk | Was missing |
|---|---|
| `Unreachable`: could not reach {url}: {source} | what to do |
| `Io`: cannot {action} {path}: {source} | what to do |
| `Command`: `cargo metadata` failed: {stderr} | what to do (the add-verifier case did say); now `CargoMetadata` and `Gh` |
| `Invalid`: the registry name `{slug}` from the server is not valid; the server named `{repository}` as the storage repository, which is not a repository of {org} | what to do (both mean the server answered wrongly); now `ServerAnswer`, which asks for a report |
| `Api`: {url} answered {status}: {detail} | only as good as the server's detail, which now names a next step (above) |

### The credential provider (`cargo-credential-privatecrates`, `privatecrates-auth`)

Good at the walk: no `id-token: write` (test
`credential_e2e::a_job_without_id_token_permission_is_told_what_to_add`), CI other than GitHub Actions, no terminal,
yank in Actions, the keyring failures, `PRIVATECRATES_CREDENTIAL_STORE`, an expired code. Every message they write
now says what to do, and the tests `every_failure_names_a_next_step` (`failure.rs`) and
`every_auth_error_names_a_next_step` (`privatecrates-auth`) refuse a new variant without a next step. The walk found
these missing one; each but the last has it now (a refused token with no detail is its own message, pointing at the
job's registry index URL):

| Message at the walk | Where |
|---|---|
| the GitHub sign-in was declined | `device.rs` `grant` |
| GitHub refused the sign-in: {error} | `device.rs` `grant` |
| could not start signing in with GitHub: {e}; could not sign in with GitHub: {e} | `device.rs` |
| could not reach {base}: {e} | `device.rs` `auth_info`, `actions.rs` `exchange` |
| could not get an OIDC token from GitHub Actions: {e} (after four retries); GitHub Actions returned an unexpected OIDC response | `actions.rs` |
| {base} refused the OIDC token ({status}): {detail}, with an empty detail when the answer is not the server's JSON | `actions.rs` `exchange` |
| cannot read / cannot write {path}: {e} | `store.rs` |
| Cargo's own "registry URL not supported" when `credential-provider` is set on an index that is not a PrivateCrates registry, still open: Cargo writes it | `Error::UrlNotSupported` in `main.rs` |

### In the browser

Every account-page error shows the server's message and a link to its code (`ErrorNotice.svelte`), and a network
failure says "Could not reach PrivateCrates. Check your connection and try again." (`api.ts`). One does not say what
to do: "Stripe has not confirmed yet … contact support", with no contact given.

## Accessibility, from the markup

Contrast and screen-reader checks need the captures and a person: pending. From the source:

- **Labels:** every form control seen has a label: the registry name, the billing email, the terms checkbox, the
  error search, the publishing radios in a fieldset with a legend. Links that open a new tab say so to screen
  readers. The checklist's step markers are hidden from screen readers and each step's title carries its status in
  hidden text (`Checklist.svelte`).
- **Keyboard:** no trap found. The registry tabs follow the tab pattern with arrow keys, Home and End
  (`Tabs.svelte`); FAQs are `<details>`; confirming **Sign out of every device** moves focus to that button,
  Cancel is the next control, and Escape on either cancels and returns focus to **Sign out everywhere…**.
- **Announcements:** when a form is refused for its registry name or billing email, the problem is shown under the
  field and focus moves to it, so a screen reader reads the field, its invalid state and the problem
  (`SlugForm.svelte`, `BillingEmailField.svelte`); the server's own errors are announced (`role="alert"`).
- **Colour alone:** none found; badges, callouts and step states all carry text.
- **Wide tables** scroll inside `TableScroll.svelte`, a region named after the table that takes keyboard focus, so
  every browser can scroll them from the keyboard; `pnpm lint` refuses a `table-scroll` used outside it.

## To check by hand

What the code cannot show, for a person with a browser and a throwaway organisation (with
[walkthrough.md](walkthrough.md)):

- GitHub's own pages in journey 2: whether installing the reader App returns to `/account`, the prompts GitHub adds
  before an install, where the immutable-releases setting is and whether it saves at once, and whether the storage
  App's install page pre-selects `crates-store`. Then the clicks and minutes against "about ten minutes".
- The sign-in on each OS: the macOS Keychain prompt after an upgrade of the provider, a locked desktop keyring on
  Linux, the Credential Manager entry on Windows, and the file fallback over SSH.
- What a developer sees after a pull request leaves `privatecrates.toml` unparseable.
- Stripe's pages, and its retry schedule for a failed card, once `PREVIEW` is off on dev.
- Contrast, and the pages with a screen reader.
- Against the [captures](#captures): what is above the fold on `/` at 390 and 1280 px (whether the price line is),
  and each page's layout at phone width.
- An organisation's detail panel on `/account` at phone width, which the captures do not cover.

## Captures

36 captures of `dev` at 4396a98, the commit before the one walked here, at phone (390 px) and desktop (1280 px)
width, each named `<width>_<path with / as _>.png` (`390_docs_setup.png`; `390_home.png` for `/`). They are kept
outside the repository. They cover `/`, `/pricing`, `/security`, `/trust`, `/account`, `/docs`, `/docs/setup`,
`/docs/joining`, `/docs/ci`, `/docs/publishing`, `/docs/verify`, `/docs/errors`, `/docs/deploy`, `/docs/agents` and
the four `/legal` pages. File names are relative to the captures' directory:

| Page | Phone | Desktop |
|---|---|---|
| `/` | `390_home.png` | `1280_home.png` |
| `/pricing` | `390_pricing.png` | `1280_pricing.png` |
| `/security` | `390_security.png` | `1280_security.png` |
| `/trust` | `390_trust.png` | `1280_trust.png` |
| `/account` | `390_account.png` | `1280_account.png` |
| `/docs` | `390_docs.png` | `1280_docs.png` |
| `/docs/setup` | `390_docs_setup.png` | `1280_docs_setup.png` |
| `/docs/joining` | `390_docs_joining.png` | `1280_docs_joining.png` |
| `/docs/ci` | `390_docs_ci.png` | `1280_docs_ci.png` |
| `/docs/publishing` | `390_docs_publishing.png` | `1280_docs_publishing.png` |
| `/docs/verify` | `390_docs_verify.png` | `1280_docs_verify.png` |
| `/docs/errors` | `390_docs_errors.png` | `1280_docs_errors.png` |
| `/docs/deploy` | `390_docs_deploy.png` | `1280_docs_deploy.png` |
| `/docs/agents` | `390_docs_agents.png` | `1280_docs_agents.png` |
| `/legal/terms` | `390_legal_terms.png` | `1280_legal_terms.png` |
| `/legal/privacy` | `390_legal_privacy.png` | `1280_legal_privacy.png` |
| `/legal/dpa` | `390_legal_dpa.png` | `1280_legal_dpa.png` |
| `/legal/refunds` | `390_legal_refunds.png` | `1280_legal_refunds.png` |

- The pages were captured from the website's dev server with its built-in mock API (`pnpm dev:mock`, which sets
  `VITE_MOCK_API=1`; `website/src/lib/mock/api.ts`), not against a server built from `dev`. So `/account` and
  `/docs/errors` show the mock's data, not `dev`'s server's.
- Every page answered 200, none was wider than its screen at either width, and none raised a script error.
- `/account` was taken with no organisation chosen, so an organisation's detail panel (the checklist, the registry
  panel, the billing states) is not covered, at phone width in particular.
- The images themselves were not viewed for this walk, which had no image viewer: what is above the fold on `/` at
  each width, the phone layout of each page, and contrast are a person's check against them, under
  [To check by hand](#to-check-by-hand). The first-screen answers in journey 1 and the accessibility notes above
  come from the source.
