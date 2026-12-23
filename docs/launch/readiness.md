# Paid-launch readiness

Audit of 22 October 2026, ticket PC-27. On 22 October 2026 the founder decided to launch with billing on: `PREVIEW`
off, free up to 5 members, then USD 10 a member a month, at most USD 100. This audit was done from the code, the
tests and the docs on `dev` at 8362886. Nothing was checked against the live site from here, so what only the live
site can show is a step in [walkthrough.md](walkthrough.md). The founder's own steps are in
[founder-steps.md](founder-steps.md).

Brought up to date on 23 December 2026 against the code on `dev` at 78b5b57: the "Launch blockers" table, the
launch order and the rows of "Findings by area" whose status changed. The audit's own date and commit above are
unchanged.

Ticket numbers PC-10 to PC-51 in this document are from an earlier tracker. The current tracker starts again at PC-1,
so these numbers name different tickets there: don't look them up in it.

## Launch blockers

| Key | What | Kind | State |
|---|---|---|---|
| PC-29 | Paid legal pages: paid terms, a refunds and cancellation page, privacy naming Stripe, the DPA in force | code (text), then the founder's legal review in PC-32 | done: #34 (aa629f6); the legal review stays in PC-32 |
| PC-30 | Turn `PREVIEW` off: a paid terms version, a terms check on trial, checkout and portal, and paid copy everywhere the preview is still mentioned | code; needs PC-29 | done: #35 (c90696c), #43 (5df443d); production still sets `PREVIEW=false` in PC-32 |
| PC-32 | Founder pre-launch steps: Stripe live mode, production environment, legal review, ICO fee, notice to existing orgs | founder, outside the code | open: every step in founder-steps.md, including company details on Stripe invoices (§2.3), the legal review (§5) and the switch-over (§6) |
| PC-31 | Billing address, tax ID and optional Stripe automatic tax; prices shown "excl. tax" when taxed | code; **blocks only if** the founder decides to charge tax from day one (founder-steps.md §3) | open: `billing.rs` sends no tax fields yet; waits on the founder's decision in founder-steps.md §3 |

The code blockers PC-29 and PC-30 are merged. What is left, in order: PC-32's check that there are no existing
organisations to tell (founder-steps.md §4; the preview terms are gone, PC-33), the founder's legal review of the
terms, privacy notice, refunds page and DPA (§5), and PC-31 if the founder decides to charge tax from day one (§3);
then the switch-over (live Stripe keys and `PREVIEW=false` in production, §6), and then the live run in
[walkthrough.md](walkthrough.md).

## Findings by area

Status: **ready** (works as the paid launch needs), **blocker** (with its ticket), or **not blocking** (worth doing,
not needed for launch).

| Area | Status | Evidence | Ticket |
|---|---|---|---|
| Sign-in with GitHub (reader App, device flow for cargo) | ready | tests `cli_setup::an_admin_sets_up_a_registry`, `credential_e2e::a_developer_signs_in_once`, `credential_e2e::a_domain_wide_sign_in_serves_every_registry` | — |
| Org setup checklist (reader App → storage repo → storage App → registry name → plan) | ready | `crates/privatecrates-server/src/account.rs` onboarding steps; tests `account::onboarding_checklist`, `account::settings_create_the_registry`, `cli_setup::members_see_the_checklist_but_cannot_act` | — |
| Storage-App wizard (PC-13): App installed on more than the storage repository | ready | account.rs storage_app step: Done only on exactly one repository, otherwise "The storage App is installed on {n} repositories. Install it on the storage repository only." | PC-13 (existing) |
| Storage-App wizard (PC-13): immutable releases | not blocking | the storage-repo step advises turning on immutable releases, but they are only checked at the first publish (`publish.rs`, `ImmutableReleasesDisabled`), which then fails with a message that says what to do. Checking them during setup is PC-13's remaining scope | PC-13 (existing) |
| Phone width (PC-10) | unverified; blocks only if the walkthrough shows sideways scrolling | can't be checked from a lane (no browser); walkthrough.md step 2.6 checks the account page at 390 px | PC-10 (existing) |
| Cargo: credential provider, sparse index, search | ready | tests `cargo::cargo_consumes_publishes_and_yanks`, `cargo::cargo_search_shows_private_crates_first`; client 0.2.10 (`website/src/lib/snippets.ts`) released to crates.io by `.github/workflows/release.yml` | — |
| Cargo publish from GitHub Actions (OIDC, no secrets) | ready | tests `credential_e2e::publish_and_read_in_github_actions`, `credential_e2e::publish_a_workspace_in_github_actions`, `credential_e2e::a_job_without_id_token_permission_is_told_what_to_add` | — |
| Cargo publish from a laptop | ready (refused by design, explained) | test `cargo::cargo_publish_of_a_ci_only_crate_explains_what_to_do` | — |
| Billing in paid mode: no-card trial, member pricing, cap | ready | `billing.rs` (`billed`, `monthly_price_usd`); tests `the_price_follows_the_members_and_stops_at_100`, `cli_setup::an_admin_starts_the_trial_with_a_billing_email` | — |
| Billing: checkout after the trial, portal (cards, invoices, cancel at period end) | ready | `scripts/stripe-setup.sh` portal configuration; `docs/deploy.md` §5 | — |
| Billing: lapsed or failed payment | ready | test `billing::a_lapsed_subscription_stops_publishing_then_reads`: publishing stops first, then reads, after the grace period | — |
| Billing: webhooks | ready | test `billing::webhooks_must_be_signed_and_fresh`; endpoint created by `stripe-setup.sh` | — |
| Billing: the preview never calls Stripe | ready (preview mode) | test `billing::the_preview_is_free_and_never_calls_stripe` | — |
| Billing: trial, checkout and portal check the terms | ready (PC-33) | `account.rs` `require_terms` on `/trial`, `/checkout` and `/portal`; `lib.rs` `keep_billing_in_step` starts no automatic trial until an admin accepts; config.json and publish answer `402 billing::terms_not_accepted`; tests in `tests/billing.rs` | PC-30 |
| `PREVIEW` default and terms version | ready (PC-33) | one terms version, `2026-11-01`, in `privatecrates-common` `TERMS_VERSION` and `website/src/lib/site.ts` (a test keeps them equal); `PREVIEW` no longer switches the terms. `PREVIEW` still defaults to true (`config.rs`): production sets `PREVIEW=false` (PC-32) | PC-30 |
| Copy that isn't gated on `PREVIEW` and still says "preview" | ready (PC-34) | every page, component and module under `website/src` and `website/static` is checked by `website/scripts/check-paid-copy.js` in `pnpm lint`: a preview-only phrase outside a `PREVIEW` branch fails the build (docs/preview.md §3) | PC-30 |
| Terms of service for a paid service | ready | `legal/terms` is the terms of service, the only terms (PC-29, PC-33) | PC-29 |
| Refund and cancellation page | ready | `website/src/routes/legal/refunds/+page.svelte` (`/legal/refunds`, `REFUNDS_DOC` in `website/src/lib/legal/docs.ts`): billed monthly in advance, no refund for part of a month, member changes billed from the next invoice without proration, billing errors refunded. `website/src/lib/legal/PaidTerms.svelte` §7 "Cancelling and refunds" and the pricing FAQ "Do you refund part of a month?" say the same. The trust page and the DPA no longer promise a prorated refund. This matches the portal's cancel at period end (`stripe-setup.sh`) and `sync_quantity`'s `proration_behavior=none` (`billing.rs`; test `billing::growing_past_the_limit_starts_the_trial`) | PC-29 |
| Privacy notice | ready | `website/src/routes/legal/privacy/+page.svelte` names Stripe as processor of billing data (the billing email, card details entered on Stripe's pages, billing address and tax ID), keeps billing records at Stripe for as long as tax law requires, and covers Stripe's transfers by the EU SCCs and the UK Addendum or the Data Privacy Framework | PC-29 |
| DPA | ready (text); in force once production sets `PREVIEW=false` after the founder's legal review (founder-steps.md §5) | `website/src/routes/legal/dpa/+page.svelte`: the draft wording and `DraftBanner` (`website/src/lib/components/DraftBanner.svelte`) show only `{#if PREVIEW}`; with `PREVIEW` false, §8 "International transfers" incorporates the EU SCCs (Decision 2021/914, Module 2) and the UK International Data Transfer Addendum | PC-29, PC-32 |
| Pricing page | ready (copy) | `website/src/routes/pricing/+page.svelte` has a paid branch with an FAQ on growth, trial end, cancelling, failed payment and who manages billing. Its "unlimited users" means there is no cap on users (the price stops at USD 100: 10 billed members, reached at 15 members), which is consistent with per-member pricing | — |
| Tax: prices, invoices, VAT/sales tax | **blocker if taxed** | `billing.rs` sends no `automatic_tax`, `billing_address_collection` or `tax_id_collection`; the pricing page says nothing about tax | PC-31 |
| Failed-payment and trial-ending emails | not blocking | `invoice.*` webhooks are ignored; the emails are Stripe's, turned on by hand (founder-steps.md §2.4). Automatic-trial customers have no email until an admin enters one, so the cargo publish warning in the last 14 days is their only reminder | — |
| USD 0 invoices | ready | `sync_quantity` pauses a subscription's invoice collection (`pause_collection[behavior]=void`) in the update that takes it down to quantity 0, and resumes it in the update that raises it, so a free organisation gets no USD 0 invoices; a subscription left at 0 is paused at its next sync. Rule `billing::subscription_change`; tests `billing::the_price_follows_the_members_and_stops_at_100`, `billing::growing_again_resumes_invoice_collection`, `billing::an_old_zero_subscription_is_paused_at_its_next_sync` | — |
| Company details on the site (UK trading disclosures) | ready | `website/src/lib/site.ts` `COMPANY`: INSTANTSTARTUP LTD, 17505349, England and Wales, registered office | — |
| Company details on Stripe invoices | **blocker (founder)** | set in the Stripe dashboard, not in code (founder-steps.md §2.3) | PC-32 |
| Status page | unverified | `status/` Worker, docs/deploy.md §14; test `status::the_status_shows_counts_and_nothing_about_customers`. Live check in walkthrough.md step 1.3 | — |
| Trust and security pages, security.txt | ready | `website/static/.well-known/security.txt` (expires 2027-09-27, security@privatecrates.dev); tests `website::serves_security_txt_from_the_build`, `website::apex_responses_carry_security_headers`; the trust page's preview copy is behind `PREVIEW` and checked by `website/scripts/check-paid-copy.js` (#43) | PC-30 (copy) |
| Docs (setup, CI, deploy) | ready | `website/src/routes/docs/*`; in `docs/setup/+page.svelte`, step 4 (registry name) accepts the one set of terms, and step 5's plan has a paid branch (free up to the member limit, then a trial with no card) behind `PREVIEW` | PC-30 |
| docs/preview.md said free "until the entity exists" | fixed here | commit f41806a | — |
| `stripe-setup.sh` product description said "unlimited users" | fixed here | commit 21c5338 | — |
| docs/deploy.md §5 described a USD 100 flat price | fixed here | commit 291d5e4 | — |
| `/docs/security` listed preview invitation requests as stored, though the table was dropped (migration 0004) | fixed here | commit 9ca29e0 | — |
| Home FAQ said only GitHub Actions can read the registry, contradicting `/docs/deploy` | fixed here | commit 237f741 | — |

## Existing organisations

`terms_acceptances` holds every org that accepted the terms (`org_login`, `user_login`, `version`, `accepted_at`),
and no email addresses. The only org that accepted the earlier preview terms is the founder's own; it sees the terms
banner until an admin accepts version `2026-11-01` (`records.rs` `accepted`), and billing waits for that acceptance
(PC-33). founder-steps.md §4 checks that no one else is there.
