# Paid-launch readiness

Audit of 22 October 2026, ticket PC-27. On 22 October 2026 the founder decided to launch with billing on: `PREVIEW`
off, free up to 5 members, then USD 10 a member a month, at most USD 100. This audit was done from the code, the
tests and the docs on `dev` at 8362886. Nothing was checked against the live site from here, so what only the live
site can show is a step in [walkthrough.md](walkthrough.md). The founder's own steps are in
[founder-steps.md](founder-steps.md). Each journey a person takes through the product, step by step with its waits and
errors, is in [journeys.md](journeys.md).

Brought up to date on 23 December 2026 against the code on `dev` at 5358855: the "Launch blockers" table, the
launch order, every row of "Findings by area" (each file, function and test it names exists on `dev` under that
name), and the old lane branches with commits not on `dev` ("Old branches" below). The audit's own date and commit
above are unchanged.

Launch proofs added on 24 December 2026 against `dev` at 46437c7.

Ticket numbers PC-10 to PC-51 in this document are from an earlier tracker. The current tracker starts again at PC-1,
so these numbers name different tickets there: don't look them up in it.

## Launch blockers

| Key | What | Kind | State |
|---|---|---|---|
| PC-29 | Paid legal pages: paid terms, a refunds and cancellation page, privacy naming Stripe, the DPA in force | code (text) | done: #34 (aa629f6); no solicitor's review, the founder's decision of 24 December 2026 (founder-steps.md §5) |
| PC-30 | Turn `PREVIEW` off: a paid terms version, a terms check on trial, checkout and portal, and paid copy everywhere the preview is still mentioned | code; needs PC-29 | done: #35 (c90696c), #43 (5df443d); production still sets `PREVIEW=false` in PC-32 |
| PC-32 | Founder pre-launch steps: Stripe live mode, production environment, ICO fee, notice to existing orgs | founder, outside the code | open: every step in founder-steps.md, including company details on Stripe invoices (§2.3) and the switch-over (§6) |
| PC-31 | Billing address, tax ID and optional Stripe automatic tax; prices shown "excl. tax" when taxed | code; **blocks only if** the founder decides to charge tax from day one (founder-steps.md §3) | open: `billing.rs` sends no tax fields yet; waits on the founder's decision in founder-steps.md §3 |

The code blockers PC-29 and PC-30 are merged. What is left, in order: PC-32's check that there are no existing
organisations to tell (founder-steps.md §4; the preview terms are gone, PC-33), and PC-31 if the founder decides to
charge tax from day one (§3); then the switch-over (live Stripe keys and `PREVIEW=false` in production, §6), and then
the live run in [walkthrough.md](walkthrough.md).

## Launch proofs

What has to be shown, not only written, before the public posts.

| Proof | What closes it | State |
|---|---|---|
| Restoring a backup | The dev database restored into a scratch database and read back ([deploy.md §6.3](../deploy.md#63-the-database-and-its-backups)) | done on dev, 2026-12-24: the restored copy matched the original, every table's row count and checksum |
| Going back a version | A rollback and roll-forward done on dev, timed, with what a sign-in, a publish and a build do during it ([deploy.md §11](../deploy.md#11-roll-back)) | partly done on dev, 2026-12-24: a rollback and a roll-forward each served the other version about 7 s after it was asked for, with no build, and the restored server answered 503 `discovering tenants` for about a second each way, because a rollback moves traffic before /healthz passes. Registry and account requests now wait for that discovery, up to 3 s, rather than answer 503 at once, so such a switch is seen as a slower answer (not yet tried on dev); a sign-in, a publish and a build during a switch are not yet tried |
| Deploying only after the checks are green | In each environment, one deployment seen to wait for green CI and one seen refused on red ([deploy.md §10](../deploy.md#10-promote-to-production)) | dev: done (89fd7e7 waited for green; 051d0ec and cf529bf were refused). production: waited, 2026-12-24: deployment 3b6ee63c waited from 22:48:48Z until CI on main ended green at 22:57:32Z and went live at 23:00:25Z; /healthz answered 200 on all 656 looks during the switch. Not yet seen in production: a deploy held back by red CI |
| Promoting dev to main under main's rules | The fast-forward of main to a green dev commit is accepted ([deploy.md §10](../deploy.md#10-promote-to-production)) | done, 2026-12-24 22:48:35Z: 3b4b95f..5c718bd accepted, with every required check green |
| The release checked signed in | After a release: an existing registry's index read with a sign-in, signing in on /account, the generated publishing workflow there, a real publish, and the pages looked at in a browser | open: the founder's step (the checks without a sign-in passed on 2026-12-24) |
| An alert that arrives | The status Worker's test alert ([deploy.md §14.5](../deploy.md#145-alerts-ntfy-and-email)) seen on the founder's phone | open: the founder's step |
| A spending limit | The limit each provider that bills by use offers, set | open: kept outside this repository |
| A second way in | For each account the service depends on, who can get in if the founder's sign-in is lost | open: kept outside this repository |
| Mail that arrives | contact@ and security@ receive mail from outside, and an answer gets back | open: the founder's step |
| When to turn back | The signs, the action for each and who decides | written: [launch-day-checklist.md §When to close sign-ups or go back](launch-day-checklist.md#when-to-close-sign-ups-or-go-back); the pause switch is `NEW_REGISTRIES_PAUSED` ([deploy.md §7](../deploy.md#7-environment-variables)); the thresholds are the founder's and stay outside this repository |
| The first days | Who watches days 1 to 7, how often, and what they look at | written: [launch-day-checklist.md §The first days](launch-day-checklist.md#the-first-days) |
| A few organisations first | A handful of invited organisations reach their first publish before any public post | written: [launch-day-checklist.md §A few organisations first](launch-day-checklist.md#a-few-organisations-first) |

The restore and rollback trials and the live site's release of 2026-12-24 are recorded above, with their dates.

## Findings by area

Status: **ready** (works as the paid launch needs), **blocker** (with its ticket), or **not blocking** (worth doing,
not needed for launch).

| Area | Status | Evidence | Ticket |
|---|---|---|---|
| Sign-in with GitHub (reader App, device flow for cargo) | ready | tests `cli_setup::an_admin_sets_up_a_registry`, `credential_e2e::a_developer_signs_in_once`, `credential_e2e::a_domain_wide_sign_in_serves_every_registry` | — |
| Org setup checklist (reader App → storage repo → storage App → who can read the storage repo → registry name → plan) | ready | `crates/privatecrates-server/src/account.rs` onboarding steps; tests `account::onboarding_checklist`, `account::settings_create_the_registry`, `cli_setup::members_see_the_checklist_but_cannot_act` | — |
| Storage-App wizard (PC-13): App installed on no repository or on more than the storage repository | ready | `crates/privatecrates-server/src/account/storage_step.rs` `storage_app_step`: Done only on exactly one repository, and only with Only select repositories; otherwise the step says what the App sees, names the one repository that looks like the storage repository when there is one, and links to the installation's settings with the fix (Repository access → Only select repositories). Unit test `the_step_names_what_the_app_sees_and_the_fix` | PC-13 (existing) |
| Who can read the storage repository | ready | `crates/privatecrates-server/src/account/storage_access_step.rs` `storage_access_step`: done when only admins can read the storage repository; otherwise unchecked, with a warning naming how many accounts that are not admins can read it and the fix (no access there, base permission No permission). Listed with the storage App's token on each admin view, at most 1000 accounts. Unit tests `the_step_is_done_only_when_admins_alone_can_read`; test `account::onboarding_checklist` | — |
| Storage-App wizard (PC-13): immutable releases | not blocking | the checklist's last step and the registry view ask for immutable releases before the first publish, but they are only checked at the first publish (`publish.rs`, `ImmutableReleasesDisabled`), which then fails with a message that says what to do. Setup will turn them on (in progress); the first publish's check stays as the backstop | PC-13 (existing) |
| Phone width (PC-10) | unverified; blocks only if the walkthrough shows sideways scrolling | can't be checked from a lane (no browser); walkthrough.md step 2.6 checks the account page at 390 px | PC-10 (existing) |
| Cargo: credential provider, sparse index, search | ready | tests `cargo::cargo_consumes_publishes_and_yanks`, `cargo::cargo_search_shows_private_crates_first`; client 0.3.0 (`website/src/lib/snippets.ts`) released to crates.io by `.github/workflows/release.yml` | — |
| Cargo publish from GitHub Actions (OIDC, no secrets) | ready | tests `credential_e2e::publish_and_read_in_github_actions`, `credential_e2e::publish_a_workspace_in_github_actions`, `credential_e2e::a_job_without_id_token_permission_is_told_what_to_add` | — |
| Cargo publish from a laptop | ready (refused by design, explained) | test `cargo::cargo_publish_of_a_ci_only_crate_explains_what_to_do` | — |
| Billing in paid mode: no-card trial, member pricing, cap | ready | `billing.rs` (`billed`, `monthly_price_usd`); tests `the_price_follows_the_members_and_stops_at_100`, `cli_setup::an_admin_starts_the_trial_with_a_billing_email` | — |
| Billing: checkout after the trial, portal (cards, invoices, cancel at period end) | ready | `scripts/stripe-setup.sh` portal configuration; `docs/deploy.md` §5 | — |
| Billing: lapsed or failed payment | ready | test `billing::a_lapsed_subscription_stops_publishing_then_reads`: publishing stops first, then reads, after the grace period | — |
| Billing: webhooks | ready | test `billing::webhooks_must_be_signed_and_fresh`; endpoint created by `stripe-setup.sh` | — |
| Billing: the preview never calls Stripe | ready (preview mode) | test `billing::the_preview_is_free_and_never_calls_stripe` | — |
| Billing: trial, checkout and portal check the terms | ready (PC-33) | `account.rs` `require_terms` on `/trial`, `/checkout` and `/portal`; `lib.rs` `keep_billing_in_step` starts no automatic trial until an admin accepts; config.json and publish answer `402 billing::terms_not_accepted`; tests in `tests/it/billing.rs` | PC-30 |
| `PREVIEW` default and terms version | ready (PC-33) | one terms version, `2026-12-24`, in `privatecrates-common` `TERMS_VERSION` and `website/src/lib/site.ts` (a test keeps them equal); `PREVIEW` no longer switches the terms. `PREVIEW` still defaults to true (`config.rs`): production sets `PREVIEW=false` (PC-32) | PC-30 |
| Copy that isn't gated on `PREVIEW` and still says "preview" | ready (PC-34) | every page, component and module under `website/src` and `website/static` is checked by `website/scripts/check-paid-copy.js` in `pnpm lint`: a preview-only phrase outside a `PREVIEW` branch fails the build (docs/preview.md §3) | PC-30 |
| Terms of service for a paid service | ready | `legal/terms` is the terms of service, the only terms (PC-29, PC-33) | PC-29 |
| Refund and cancellation page | ready | `website/src/routes/legal/refunds/+page.svelte` (`/legal/refunds`, `REFUNDS_DOC` in `website/src/lib/legal/docs.ts`): billed monthly in advance, no refund for part of a month, member changes billed from the next invoice without proration, billing errors refunded. `website/src/lib/legal/PaidTerms.svelte` §7 "Cancelling and refunds" and the pricing FAQ "Do you refund part of a month?" say the same. The trust page and the DPA no longer promise a prorated refund. This matches the portal's cancel at period end (`stripe-setup.sh`) and `sync_quantity`'s `proration_behavior=none` (`billing.rs`; test `billing::growing_past_the_limit_starts_the_trial`) | PC-29 |
| Privacy notice | ready | `website/src/routes/legal/privacy/+page.svelte` names Stripe as processor of billing data (the billing email, card details entered on Stripe's pages, billing address and tax ID), keeps billing records at Stripe for as long as tax law requires, and covers Stripe's transfers by the EU SCCs and the UK Addendum or the Data Privacy Framework | PC-29 |
| DPA | ready (text); in force once production sets `PREVIEW=false` | `website/src/routes/legal/dpa/+page.svelte`: the draft wording and `DraftBanner` (`website/src/lib/components/DraftBanner.svelte`) show only `{#if PREVIEW}`; with `PREVIEW` false, §8 "International transfers" incorporates the EU SCCs (Decision 2021/914, Module 2) and the UK International Data Transfer Addendum | PC-29, PC-32 |
| Pricing page | ready (copy) | `website/src/routes/pricing/+page.svelte` has a paid branch with an FAQ on growth, trial end, cancelling, failed payment and who manages billing. Its "unlimited users" means there is no cap on users (the price is in steps and stops at USD 500, above 200 members), which is consistent with pricing by organisation size | — |
| Tax: prices, invoices, VAT/sales tax | **blocker if taxed** | `billing.rs` sends no `automatic_tax`, `billing_address_collection` or `tax_id_collection`; the pricing page says nothing about tax | PC-31 |
| Failed-payment and trial-ending emails | not blocking | `invoice.*` webhooks are ignored; the emails are Stripe's, turned on by hand (founder-steps.md §2.4). Automatic-trial customers have no email until an admin enters one, so the cargo publish warning is their only reminder: `publish.rs` `trial_reminder` warns on every publish while a trial or grace period has no card (test `billing::every_publish_warns_while_a_trial_has_no_card`) | — |
| USD 0 invoices | fixed | While an organisation is back within the free limit (quantity 0), `sync_quantity` (`billing.rs`) pauses the subscription's invoice collection, so Stripe sends no USD 0 invoices, and resumes it when the quantity rises. Pinned by `subscription_change_pauses_exactly_at_zero` (`billing.rs`), `growing_again_resumes_invoice_collection` and `an_old_zero_subscription_is_paused_at_its_next_sync` (`tests/it/billing.rs`) | — |
| Company details on the site (UK trading disclosures) | ready | `website/src/lib/site.ts` `COMPANY`: INSTANTSTARTUP LTD, 17505349, England and Wales, registered office | — |
| Company details on Stripe invoices | **blocker (founder)** | set in the Stripe dashboard, not in code (founder-steps.md §2.3) | PC-32 |
| Status page | unverified | `status/` Worker, docs/deploy.md §14; test `status::the_status_shows_counts_and_nothing_about_customers`. The Worker tells apart the reasons a `/healthz` 503 gives (`status/src/healthz.ts`; tests in `status/test/healthz.test.ts`). Live check in walkthrough.md step 1.3. `.github/workflows/health.yml` also asks both environments' `/healthz` every 15 minutes from GitHub's runners (docs/deploy.md §14.7); it runs from `dev`, the default branch, and has not yet been seen to run on a schedule | — |
| Scaling: limits, what is met first, cost per customer | unverified | [docs/scaling.md](../scaling.md) from the load test (docs/load-test.md): start-up time against the health check's 120 s is the first limit, at about 1,500 organisations with a 2x margin. Its ["Before launch" list](../scaling.md#4-before-launch-and-what-can-wait) has one check still to make: read the deployed server's open-files limit from its start-up log line, `open files limit` (the server raises its soft limit to the hard limit at start-up and logs both; the values stay out of this repository). An organisation of 1,000 developers and 5,000 crates is measured (`load_one_large_org` at `dev` 59a22f1: the organisation loaded and nothing was refused; [docs/scaling.md §1](../scaling.md#one-large-organisation-measured)) | — |
| Trust and security pages, security.txt | ready | `website/static/.well-known/security.txt` (expires 2027-09-27, security@privatecrates.dev); tests `website::serves_security_txt_from_the_build`, `website::apex_responses_carry_security_headers`; the trust page's preview copy is behind `PREVIEW` and checked by `website/scripts/check-paid-copy.js` (#43) | PC-30 (copy) |
| Docs (setup, CI, deploy) | ready | `website/src/routes/docs/*`; in `docs/setup/+page.svelte`, step 4 (registry name) accepts the one set of terms, and step 5's plan has a paid branch (free up to the member limit, then a trial with no card) behind `PREVIEW` | PC-30 |
| docs/preview.md said free "until the entity exists" | fixed here | #32 (9f7bc16) | — |
| `stripe-setup.sh` product description said "unlimited users" | fixed here | #32 (9f7bc16) | — |
| docs/deploy.md §5 described a USD 100 flat price | fixed here | #32 (9f7bc16) | — |
| `/docs/security` listed preview invitation requests as stored, though the table was dropped (migration 0004) | fixed here | #32 (9f7bc16) | — |
| Home FAQ said only GitHub Actions can read the registry, contradicting `/docs/deploy` | fixed here | #32 (9f7bc16) | — |

Founder steps among the open items: tax (PC-31) waits on the founder's decision in founder-steps.md §3; company
details on Stripe invoices are founder-steps.md §2.3; the failed-payment and trial-ending emails are Stripe's, turned
on in founder-steps.md §2.4. Confirm neither environment sets the `GRAFANA_CLOUD_*` variables (deploy.md §7), so
logs stay at Railway for 30 days at most, as /legal/privacy, /trust and the DPA say. Phone width and the status page are
checked live in walkthrough.md steps 2.6 and 1.3.

## Existing organisations

`terms_acceptances` holds every org that accepted the terms (`org_login`, `user_login`, `version`, `accepted_at`),
and no email addresses. The only org that accepted the earlier preview terms is the founder's own; it sees the terms
banner until an admin accepts version `2026-12-24` (`records.rs` `accepted`), and billing waits for that acceptance
(PC-33). founder-steps.md §4 checks that no one else is there.

## Old branches

Lane branches from October 2026 with commits not on `dev`, compared with `dev` by content (most were squash-merged).
None holds work still worth keeping.

| Branch | Verdict |
|---|---|
| `lane/ivory-island-river` | already on `dev`: #35 (one terms version; billing requires the terms) |
| `lane/early-island-ember` | already on `dev`: #33 (`--space-price-note`); its `pnpm install` gate line is replaced by `scripts/pnpm.sh` |
| `lane/hollow-oak-river` | already on `dev`: #34 (paid legal pages) |
| `lane/bold-cedar-willow` | already on `dev`: #32 (the audit, its founder steps and copy fixes) |
| `lane/vivid-lagoon-falcon` | already on `dev`: #31 (launch kit) |
| `lane/amber-heron-badger` | already on `dev`: #30 (dependency updates) |
| `lane/tidy-juniper-copper` | already on `dev`: #15 (account-area length tokens) |
| `lane/noble-summit-falcon` | already on `dev`: #29 (configurable new-token limit) |
| `lane/proud-pine-lagoon` | already on `dev`: #28 (local server-workspace gate) |
| `lane/copper-quarry-badger` | already on `dev`: #25 (`deny.toml`, later changed by #65) |
| `lane/lunar-glade-cedar` | already on `dev`: #16 (marketing-page length tokens) |

All eleven branches are kept until the founder gives one yes to delete them together; nothing is deleted before
that.
