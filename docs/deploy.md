# Deploying PrivateCrates

This guide sets up the two hosted environments from nothing: one Railway project with a `dev` and a `production`
environment, DNS on Cloudflare, two GitHub Apps per environment, and Stripe. Every command is meant to be copied
and pasted. Values in `<angle brackets>` are yours to fill in.

| | dev | production |
|---|---|---|
| Deploys from | the image CI builds from `dev`, by digest | the image CI built from `dev` for `main`'s commit, by digest |
| Apex (website, account API, webhooks) | `https://dev.privatecrates.dev` | `https://privatecrates.dev` (+ `www.` redirect) |
| Tenant registries | `https://{slug}.dev.privatecrates.dev` | `https://{slug}.privatecrates.dev` |
| GitHub Apps | PrivateCrates Dev Reader / Dev Storage | PrivateCrates Reader / Storage |
| Stripe | a sandbox | live mode |

Contents:

1. [Decisions](#1-decisions)
2. [Accounts you need](#2-accounts-you-need)
3. [Secrets you generate](#3-secrets-you-generate)
4. [GitHub Apps](#4-github-apps)
5. [Stripe](#5-stripe)
6. [Railway](#6-railway)
7. [Environment variables](#7-environment-variables)
8. [Custom domains and Cloudflare DNS](#8-custom-domains-and-cloudflare-dns)
9. [Verify a deployment](#9-verify-a-deployment)
10. [Promote to production](#10-promote-to-production)
11. [Roll back](#11-roll-back)
12. [Rotate secrets](#12-rotate-secrets)
13. [Release the client tools](#13-release-the-client-tools)
14. [Status page](#14-status-page)
15. [Sources](#15-sources)

---

## 1. Decisions

**Dev deploys from the `dev` branch and production from `main`, not from tags.** CI builds and attests the server
image once, from each push to `dev`, and deploys it to dev by digest (§6.1). Work lands on `dev` first; promoting is a
fast-forward of `main` to a commit on `dev` that already runs in dev (§10). Once `main`'s checks pass on that commit,
CI deploys the CI-built image by digest to production: the one built on `dev` from that same commit, once its
attestation says so. Nothing is rebuilt for production. Tags (`vX.Y.Z`) are used only to release the open-source client
tools (§13).

**Exactly one replica per environment.** The server keeps tenants, permission caches and subscription state in
memory and updates them from webhooks; a second replica would miss the webhooks the first received. Do not raise
the replica count or enable App Sleeping (serverless).

**One small Postgres database per environment, for the durable records listed in SPEC §10.1.** Everything else the
server knows comes from GitHub or Stripe and is rebuilt at start-up. The record that an organisation admin accepted the
terms (docs/preview.md §2) is our evidence, so it cannot live in the customer's storage repository, which they can
delete: it is kept in Railway Postgres, in the same project (§6.1, §6.3). The `terms_acceptances` table is
**append-only**: the server only inserts (the first acceptance of each version is kept, and a repeat is a no-op) and
never updates or deletes a row. Deployments refuse to start without `DATABASE_URL`, so that a registry is never
created without its acceptance recorded.

**Cloudflare DNS only ("grey cloud") for every record; Railway terminates TLS.** Railway supports custom domains and
wildcard custom domains at any single level, including nested ones such as `*.dev.privatecrates.dev`, and issues
their certificates itself; for a wildcard it needs an `_acme-challenge` CNAME delegated to `authorize.railwaydns.net`,
which must not be proxied [R1]. With Cloudflare proxying instead:

- Railway requires SSL/TLS mode **Full**, and says Full (Strict) "will not work as intended" [R1], so the hop
  from Cloudflare to Railway would not verify certificates.
- Cloudflare's free Universal SSL certificate covers only one subdomain level, so `*.dev.privatecrates.dev` would
  need Advanced Certificate Manager (a paid add-on) with Universal SSL disabled [R1][R6].
- Cloudflare's bot and WAF features can challenge `cargo`, CI and webhook traffic, which cannot solve challenges.

What DNS-only gives up: Cloudflare's caching and DDoS shielding in front of the origin, and hiding the origin. The
registry's responses are per-user and authenticated, so there is little to cache. If shielding is ever needed,
proxy only the apex and `www` (first-level names, covered by Universal SSL) and set SSL/TLS to Full.

**Railway plan.** Production needs three custom domains on one service (`privatecrates.dev`, `www.privatecrates.dev`,
`*.privatecrates.dev`). Railway allows two custom domains per service on Hobby and 20 on Pro [R1], so the project
must be on **Pro**.

## 2. Accounts you need

- **Railway**, Pro plan, with the Railway GitHub App installed on `instantstartup` with access to
  `instantstartup/privatecrates.dev` (Railway → Account → Integrations → GitHub).
- **Cloudflare**, with the `privatecrates.dev` zone active (nameservers moved to Cloudflare).
- **GitHub**: an owner of the `instantstartup` organisation (the Apps belong to it), plus a throwaway test
  organisation for onboarding tests, e.g. `privatecrates-test`.
- **Stripe**, one account; a general sandbox for dev (separate from live mode's settings; its keys still start
  `sk_test_` / `rk_test_`) [S8], live mode (account activated) for production.
- **crates.io**, for the client tools (§13).

**Who has access.** Two accounts can deploy or change the server, and each has two-factor sign-in on:

- **GitHub**: the organisation's owner, the `instantstartup` organisation's one member, is the one collaborator on
  `instantstartup/privatecrates.dev`, with role admin, and so the one account that can change the code that deploys.
  The repository has no outside collaborators, pending invitations or deploy keys. The `instantstartup` organisation
  requires two-factor sign-in for every member and outside collaborator, so GitHub refuses to add an account without
  it.
- **Railway**: the workspace's one admin is its one member, and the project has no members beyond the workspace, so
  that account alone can change the running service, its variables and its deployments.

On GitHub the organisation enforces this; anyone given Railway access later turns two-factor sign-in on before they
are added. The change that adds anyone updates this paragraph.

Local tools: `git`, `curl`, `jq`, `openssl`, `python3` (to serve the App manifest page), and the Railway CLI:

```sh
brew install railway        # or: npm install -g @railway/cli
railway login
```

## 3. Secrets you generate

Generate these once per environment; never reuse a dev secret in production. Keep a copy in the team's password
manager: Railway is where they live, but it is not a backup.

| Name | Generate with | Notes |
|---|---|---|
| `REGISTRY_TOKEN_PRIVATE_KEY` | `openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256` | For local development only: the EC P-256 key, PKCS #8 PEM, that signs read-only registry tokens (`pcr_…`, ES256). A deployment names a Cloud KMS key version in `REGISTRY_TOKEN_KMS_KEY` instead (§7). Each environment has its own key; never copy one environment's to another. |
| `SESSION_SECRET` | `openssl rand -base64 48` | For local development only: encrypts the `__Host-pc_session` cookie (AES-256-GCM). A deployment refuses it and takes the key from `SESSION_KEY_WRAPPED` instead (§7). Rotating it signs everyone out. |
| `WEBHOOK_SECRET` | `openssl rand -hex 32` | Verifies GitHub webhook deliveries. It takes one or more values separated by commas (no value may contain a comma) and accepts a delivery signed with any of them. Set **both** Apps of an environment to the same value (§4.3); §12 says how to rotate it using two values. |

For example:

```sh
umask 077; mkdir -p ~/privatecrates-secrets/dev ~/privatecrates-secrets/production
for env in dev production; do
  openssl rand -hex 32 | tr -d '\n' > ~/privatecrates-secrets/$env/WEBHOOK_SECRET
done
```

## 4. GitHub Apps

Each environment has a **reader** App and a **storage** App (SPEC §6.1), owned by `instantstartup` and
installable by any organisation. Their manifests are in [`deploy/github-apps/`](../deploy/github-apps):

| File | App | Permissions | Webhook events |
|---|---|---|---|
| `dev-reader.json`, `prod-reader.json` | reader | Metadata: read; Organisation members: read | `member`, `membership`, `organization`, `repository`, `team` |
| `dev-storage.json`, `prod-storage.json` | storage | Contents: read and write (Metadata: read is added by GitHub for every App) | `push` |

`installation`, `installation_repositories` and `github_app_authorization` (SPEC §7) are delivered to every App
automatically and cannot be subscribed to, so they are not listed [G3]. `marketplace_purchase` is not used (billing
is Stripe). Every event the reader subscribes to needs the *Members* organisation permission, except `repository`,
which needs *Metadata* [G3].

What each manifest sets [G1]: name, homepage (`url`), `hook_attributes.url` = `https://{apex}/webhooks/github`,
`callback_urls` = `https://{apex}/auth/github/callback` (reader only), `setup_url` = `https://{apex}/account` (where
GitHub sends an admin after installing), `request_oauth_on_install: false`, `public: true`, `default_permissions`,
`default_events`. What a manifest **cannot** set is done by hand in §4.3: device flow, the webhook secret, and the
expiry of user tokens (on by default for new Apps [G4]).

### 4.1 Create the Apps (manifest flow)

GitHub's manifest flow: POST the manifest to
`https://github.com/organizations/instantstartup/settings/apps/new`, confirm the name on GitHub, and GitHub
redirects to `redirect_url` with a one-time `code` valid for one hour [G1]. `create.html` does the POST and, as its
own `redirect_url`, shows the command to convert the code.

```sh
cd deploy/github-apps
python3 -m http.server 8765 --bind 127.0.0.1
# open http://127.0.0.1:8765/create.html in a browser signed in to GitHub as an instantstartup owner
```

For each of `dev-reader`, `dev-storage` (and later `prod-reader`, `prod-storage`): choose it, press **Create this
App on GitHub**, confirm on GitHub. Back on the page, run the command it shows. It is equivalent to:

```sh
umask 077 && mkdir -p ~/privatecrates-secrets && cd ~/privatecrates-secrets
curl -fsS -X POST \
  -H "Accept: application/vnd.github+json" \
  -H "X-GitHub-Api-Version: 2022-11-28" \
  https://api.github.com/app-manifests/<code>/conversions > dev-reader.json
jq -r .pem dev-reader.json > dev-reader.private-key.pem
jq '{id, slug, name, client_id, html_url}' dev-reader.json
```

The conversion needs no authentication (the code is the credential) and returns `id`, `slug`, `client_id`,
`client_secret`, `webhook_secret` and `pem` (the private key) [G2]. The key cannot be downloaded again; if it is lost,
generate a new one in the App's settings. The `pem` is imported into the environment's Cloud KMS key (§6.2), never
set on Railway: a deployment refuses `READER_APP_PRIVATE_KEY` and `STORAGE_APP_PRIVATE_KEY`.

If GitHub gives an App a different slug than expected (for example because the name is taken), use the name it
accepted everywhere below: the slug goes into `READER_APP_SLUG` / `STORAGE_APP_SLUG`, and the storage App's bot login
(`<slug>[bot]`) is what `privatecrates-verify --storage-app` must be given.

### 4.2 Without the helper page

The same form works from any page: an HTML form with `method="post"`,
`action="https://github.com/organizations/instantstartup/settings/apps/new?state=<random>"` and one field named
`manifest` holding the JSON [G1]. Or create the App by hand under *Organisation settings → Developer settings →
GitHub Apps → New GitHub App* with the values from the JSON file.

### 4.3 Settings a manifest cannot express

Open each App at `https://github.com/organizations/instantstartup/settings/apps/<slug>`.

Reader App, *General*:
- Tick **Enable Device Flow** (the credential provider signs developers in with it; GitHub requires it to be enabled
  in the App's settings [G4]).
- Check **Expire user authorization tokens** is ticked (the default; user tokens then last 8 hours with a refresh
  token [G4]).
- Check **Request user authorization (OAuth) during installation** is not ticked.
- Callback URL is `https://{apex}/auth/github/callback`.

Both Apps, *General → Webhook*:
- **Webhook secret**: replace the generated one with this environment's `WEBHOOK_SECRET` (§3), so that one value in
  Railway verifies both Apps' deliveries. Active, URL `https://{apex}/webhooks/github`.

Both Apps: *Where can this GitHub App be installed?* already shows **Any account** (`public: true`). Optionally
upload a logo under *Display information*.

## 5. Stripe

`scripts/stripe-setup.sh` creates, or updates if they exist: the product `privatecrates` ("PrivateCrates, in $10
units", its name and description listing the price steps), a USD 10.00 monthly price per unit with lookup key
`privatecrates_member_monthly` (the server sets each subscription's quantity to its monthly price in those units: 1
per member past `FREE_MEMBER_LIMIT` up to 10, then 25 above 50 members and 50 above 200, so at most USD 500 a month),
a webhook endpoint for
`https://{apex}/webhooks/stripe` with `checkout.session.completed` and `customer.subscription.created|updated|deleted`,
and the default customer portal configuration (cancel at period end, update payment method, invoice history). It
pins Stripe API version `2026-12-16.endive` for its calls and for the webhook payloads (override with
`STRIPE_API_VERSION`); keep that equal to the version the server's Stripe client sends (`Stripe-Version`, pinned in
`crates/privatecrates-server/src/billing.rs`).

Organisations with up to `FREE_MEMBER_LIMIT` members (default 5) never touch Stripe. Larger ones get a no-card trial
of `TRIAL_DAYS` (default 90), which the server creates directly through the API: a customer, then a subscription
with `trial_period_days`, `payment_settings[save_default_payment_method]=on_subscription` and
`trial_settings[end_behavior][missing_payment_method]=cancel`, so a trial that ends with no card is cancelled [S5].
The trial is set per subscription, not on the price. **Checkout is no longer used for new trials**: it is only for an
organisation that already had its trial, and then requires a card and has no trial. Cards are added in the customer
portal.

1. In the Stripe Dashboard, open dev's **sandbox** from the account picker (or
   <https://dashboard.stripe.com/sandboxes>) [S8], then *Settings → Billing → Customer portal* and click **Save**
   once. Stripe creates the default portal configuration then; the API can update it but cannot make one the
   default [S4].
2. Run the script with a sandbox secret key (Developers → API keys):

   ```sh
   read -rs STRIPE_SECRET_KEY && export STRIPE_SECRET_KEY   # paste sk_test_…
   scripts/stripe-setup.sh dev
   ```

   It prints `STRIPE_PRICE_ID`, `STRIPE_WEBHOOK_SECRET` and the `railway variable set` commands. The webhook signing
   secret is returned only when the endpoint is created [S3]; on a re-run it is left unchanged (reveal it in the
   Dashboard, or pass `--recreate-webhook` and update Railway).
3. For production, repeat in **live mode** with an `sk_live_…` key once the Stripe account is activated:
   `scripts/stripe-setup.sh production`.
4. At production launch, in **live mode** only, turn on Stripe's trial-ending reminder email: *Settings → Billing →
   Subscriptions and emails* (`https://dashboard.stripe.com/settings/billing/automatic`), under **Email
   notifications and customer management**, turn on **Send a reminder email 7 days before a free trial ends**, and
   set the email's payment link to **Link to a Stripe-hosted page** so the customer can add a card from the email
   [S6][S7]. The API cannot change this setting. Dev's sandbox is left as it is: a sandbox sends no customer email
   except to addresses of your verified email domain or team members [S7], so the reminder can't be judged there.
   Stripe sends it only to customers with an email address: the server creates trial customers with the
   organisation's name and metadata but no email, so an admin receives the reminder only once an email is on the
   customer (for example entered in the customer portal). Publishes in the last 14 days of a trial with no card
   carry a Cargo warning either way.

For the server's key you may use a restricted key (`rk_…`) instead of the secret key, made under *Developers → API
keys → Create secret key* with chosen permissions: it needs write access to Customers, Subscriptions, Checkout
Sessions and Customer portal, and nothing else. Those are the endpoints `crates/privatecrates-server/src/billing.rs`
calls; the setup script, which also writes products, prices and webhook endpoints, runs with the secret key.

The server reads the key's mode from its prefix and refuses to start with a key of the wrong mode for its
`BASE_DOMAIN`: a live key (`sk_live_…`, `rk_live_…`) only on `privatecrates.dev`, a test key (`sk_test_…`,
`rk_test_…`) on every other domain. A deploy with the wrong key fails its health check, and the running deploy keeps
serving.

### 5.1 Dev runs on a Stripe sandbox

Dev runs billing all the time, on a Stripe sandbox: `PREVIEW=false`, with a restricted `rk_test_…` key holding the
rights above. Production stays on the preview (`PREVIEW=true`, no Stripe variables) until general availability. On
dev, `PREVIEW=false` means:

- Organisations above `FREE_MEMBER_LIMIT` members get the no-card trial, and the setup form asks for a billing email.
- The account page shows prices and subscription controls, under a notice that billing uses Stripe's test mode, no
  real money is taken, and which test card to pay with (`4242 4242 4242 4242`, any future date, any CVC).
- `/api/status` reports Stripe as configured, and the status page judges dev's Billing component from it.
- The static pages (home, pricing, legal) keep their preview wording: `PREVIEW` in `website/src/lib/site.ts` is a
  build constant, the same for both environments, and only production's switch-over changes it.

## 6. Railway

### 6.1 Project, service and environments

```sh
cd <your clone of instantstartup/privatecrates.dev>
railway init --name privatecrates                 # new project; its first environment is "production"
railway add --service privatecrates --repo instantstartup/privatecrates.dev
railway add --database postgres                   # the durable records (SPEC §10.1, §6.3); service "Postgres"
railway environment new dev --duplicate production
railway link                                      # choose privatecrates / dev / privatecrates
```

Then in the dashboard, for the `privatecrates` service, **in each environment** (the environment switcher is at the
top):

| Setting | dev | production |
|---|---|---|
| Settings → Source | the image, set by CI (below) | the image, set by CI (below) |
| Settings → Deploy → Replicas | 1 | 1 |
| Settings → Deploy → Serverless (App Sleeping) | off | off |
| Settings → Region | `us-east4` | `europe-west4` (Netherlands) |

Each deploy job runs only once the jobs `main` requires (§10) have passed in its run. GitHub keeps one waiting run per
concurrency group and cancels it when a newer run joins the group [G5]. So [`ci.yml`](../.github/workflows/ci.yml)
gives each push to `dev` and `main` a group of its own (the commit), and a newer push never cancels an older push's
run. Only pull-request, manual and scheduled runs share a group per ref, and a pending one of those is replaced when a
newer one overtakes it. The deploy jobs have a group per environment besides, so a deploy waiting behind another is
cancelled when a newer one joins; that is safe, as only the head of the branch is ever deployed (below). On `main`, the
repository's required status checks accept only a passing check (success, neutral, or a skipped job), so a cancelled or
missing check refuses the update.

Each push to `dev`, once every job of `ci.yml` that `main` requires has passed, builds the server image, pushes it
to `ghcr.io/instantstartup/privatecrates.dev` tagged with the commit's sha, and attests its build provenance in the
registry. It does not wait for `Repository rules (main requires every CI job)` (§10), so a ruleset edited by hand
does not hold the image back. The job's summary names the digest. Verify one as production's deploy job does:

```sh
gh attestation verify oci://ghcr.io/instantstartup/privatecrates.dev@<digest> \
  --repo instantstartup/privatecrates.dev \
  --signer-workflow instantstartup/privatecrates.dev/.github/workflows/ci.yml \
  --source-ref refs/heads/dev --source-digest <commit>
```

The job `Deploy dev (image by digest)` then deploys that image, by its digest, to dev: it runs
[`deploy/railway/deploy-image.sh`](../deploy/railway/deploy-image.sh), which calls Railway's public API [R9] to set
the service's source to the image, its registry credential and `railway.json`'s deploy settings in one update, starts
a deployment and fails unless it reaches `SUCCESS`. Deploys to an environment run one at a time, and a run whose
commit is no longer the head of its branch deploys nothing (its summary says so): the newer commit's run deploys that
one, so a run that finishes late never replaces a newer deployment. A failed deploy is not retried, and nothing falls
back to a build from the repository: the job is red, and Railway keeps running the previous deployment.

A push to `main` builds nothing. Once `main`'s required checks pass on the commit, the job `Deploy production (dev's
image by digest)` runs [`deploy/railway/attested-image.sh`](../deploy/railway/attested-image.sh): it finds the image
tagged with the commit's sha, resolves the tag to its digest, and checks with the command above that the image's
attestation names `ci.yml` on `refs/heads/dev` and exactly this commit. Then it deploys that digest to production with
`deploy-image.sh`, as dev's job does. A commit with no such image (one whose `Server image (build, push, attest)` job
did not pass on `dev`) fails the job, and production keeps running its previous deployment.

The image package is private. Railway pulls it with a classic GitHub token with `read:packages` alone, kept in each
of the GitHub environments `dev` and `production` (variable `GHCR_PULL_USER`, the token's account, and secret
`GHCR_PULL_TOKEN`), beside `RAILWAY_TOKEN` (a Railway project token for that environment) and the variables
`RAILWAY_SERVICE_ID` and `RAILWAY_ENVIRONMENT_ID`. Each deploy job sends the credential with every deploy, so nothing is
typed into Railway. When the token expires or is revoked, the next deploy fails red, with Railway's deploy log naming
the refused pull; the running container keeps running, but anything that must pull the image again (a restart onto a new
host, a redeploy) fails too. To replace the token, create a new classic token with `read:packages` alone on the same
account and set it as `GHCR_PULL_TOKEN` in both GitHub environments, `dev` and `production` (§12); each environment's
next deploy uses it.

Railway reads no file from the repository for an image, so both deploy jobs send the deploy settings in
[`railway.json`](../railway.json) [R2] with every deploy: health check `GET /healthz` (up to 120 s; it answers 200 `ok`
once the first tenant discovery has succeeded, and 503 before that; 120 s covers the start-up of about 1,500
organisations with 2x margin at 150 ms a GitHub call, computed in [scaling.md §3](scaling.md#3-what-is-met-first)),
restart on failure (up to 10 times) and 30 s draining. Its build settings (Dockerfile builder, watch patterns) apply
only to a build from the repository, which neither environment runs. Railway sets `PORT` and routes the domains to it;
the image defaults to 8080.

Duplicating production gives dev its own Postgres, with its own data. In a project whose environments already exist,
run `railway add --database postgres` in each (`railway link` to the environment first). Put each environment's
Postgres service in `europe-west4`. In production that is the server's region; dev's server runs in `us-east4`, so
dev's queries to its database cross the Atlantic. Then turn on its backups and read them back (§6.3).

Set production's variables (§6.2) before its first deploy job runs, or that deploy fails to start. Neither environment
needs a source connected by hand: each deploy job sets its environment's source to the image it deploys.

### 6.2 Set the variables

Set the variables in §7 for each environment. With the CLI, `--stdin` keeps values out of the process list and shell
history, and `--skip-deploys` avoids a deploy per variable [R4]. For dev:

```sh
E=dev S=privatecrates D=~/privatecrates-secrets
railway variable set -e $E -s $S --skip-deploys BASE_DOMAIN=dev.privatecrates.dev
# A reference to the environment's own Postgres service, resolved by Railway (single quotes: no shell expansion)
railway variable set -e $E -s $S --skip-deploys 'DATABASE_URL=${{Postgres.DATABASE_URL}}'
railway variable set -e $E -s $S --skip-deploys REGISTRY_TOKEN_KMS_KEY=<key version name>
railway variable set -e $E -s $S --skip-deploys READER_APP_KMS_KEY=<key version name> STORAGE_APP_KMS_KEY=<key version name>
railway variable set -e $E -s $S --skip-deploys SESSION_KEY_KMS=<key name>
railway variable set -e $E -s $S --skip-deploys SESSION_KEY_WRAPPED   --stdin < $D/$E/SESSION_KEY_WRAPPED
railway variable set -e $E -s $S --skip-deploys KMS_CREDENTIALS       --stdin < $D/$E/kms-credentials.json
railway variable set -e $E -s $S --skip-deploys WEBHOOK_SECRET        --stdin < $D/$E/WEBHOOK_SECRET

# From the manifest conversions (§4.1)
R=$D/dev-reader.json T=$D/dev-storage.json
railway variable set -e $E -s $S --skip-deploys READER_APP_ID="$(jq -r .id $R)" READER_APP_SLUG="$(jq -r .slug $R)" READER_APP_CLIENT_ID="$(jq -r .client_id $R)"
jq -r .client_secret $R | tr -d '\n' | railway variable set -e $E -s $S --skip-deploys READER_APP_CLIENT_SECRET --stdin
railway variable set -e $E -s $S --skip-deploys STORAGE_APP_ID="$(jq -r .id $T)" STORAGE_APP_SLUG="$(jq -r .slug $T)"

# From scripts/stripe-setup.sh (§5)
railway variable set -e $E -s $S --skip-deploys STRIPE_PRICE_ID=<price_…>
printf '%s' '<whsec_…>'        | railway variable set -e $E -s $S --skip-deploys STRIPE_WEBHOOK_SECRET --stdin
printf '%s' "$STRIPE_SECRET_KEY" | railway variable set -e $E -s $S STRIPE_SECRET_KEY --stdin   # this one deploys
```

Each environment has its own Cloud KMS key ring, `privatecrates-<env>`, holding four keys: `reader-app` and
`storage-app` (`RSA_SIGN_PKCS1_2048_SHA256`, each the App's conversion `pem` imported), `registry-token`
(`EC_SIGN_P256_SHA256`) and `session-key` (symmetric, which encrypts the 32-byte key in `SESSION_KEY_WRAPPED`).
`KMS_CREDENTIALS` is the JSON key of the environment's service account, granted `roles/cloudkms.signer` on the three
signing keys, `roles/cloudkms.publicKeyViewer` on `registry-token` and `roles/cloudkms.cryptoKeyDecrypter` on
`session-key`, and nothing else.

For production, repeat with `E=production`, `BASE_DOMAIN=privatecrates.dev`, the `prod-*.json` conversions, its own
key ring and the live-mode Stripe values. Check with `railway variable list -e $E -s $S` (it prints values: mind your
screen).

Once the variables are in, delete the local copies of the private keys and client secrets, or move them into the
password manager.

### 6.3 The database and its backups

The server runs its migrations (embedded in the binary, `crates/privatecrates-server/migrations`) at start-up, so
there is nothing to run by hand. `DATABASE_URL` is the private-network URL, so the server's queries never leave
Railway. Its tables are the durable records of SPEC §10.1. `terms_acceptances` is append-only (§1): nobody should
update or delete its rows, not even by hand, except to honour a legal obligation, and then with a note of why. The
server deletes a holder's `slug_holders` rows itself 6 years after it stops using PrivateCrates (has installed neither
App), which frees every registry name it held; support deletes them sooner on its holder's request (§6.4).

Backups, in each environment's Postgres service → **Backups** [R7][R8]:

- The **Daily** (kept 6 days), **Weekly** (kept 27 days) and **Monthly** (kept 89 days) schedules are on in dev and
  in production since 2026-12-24. Several can run at once, and a backup can also be taken by hand, for instance
  before a migration [R7]. They are incremental, copy-on-write snapshots, billed like volume storage for the data
  they alone hold [R7]. To read them back, open the environment's Postgres service, then **Backups**: it lists each
  schedule with its retention, and each backup with its date and when it expires. Setting up a new environment
  includes turning the three schedules on and reading them back there.
- A backup restores only into the same project and environment, restoring removes the backups newer than it, and
  **wiping the volume deletes every backup** [R7][R8]. So in production, also keep an offsite logical dump from time
  to time (the only copy that survives deleting the project [R8]), in the password manager's secure file storage.

  Neither database has a public address: each is reached only inside Railway or through Railway's SSH. Run
  `pg_dump`, `pg_restore` and `psql` inside the Postgres service's own container, whose tools match the server's
  version, and bring the dump out through the SSH session:

  1. Make a key for the job and add its public half to the Railway account. Adding or removing a key asks for the
     account's second factor if it is on.

     ```sh
     ssh-keygen -t ed25519 -f <job key>          # add <job key>.pub to the Railway account
     ```

  2. SSH to the Postgres service, offering only that key, at the address Railway gives for the service's SSH:

     ```sh
     ssh -o IdentitiesOnly=yes -i <job key> <the address Railway gives for the service's SSH>
     ```

  3. Inside the container, dump the database to a file:

     ```sh
     pg_dump --format=custom --no-owner --dbname="$DATABASE_URL" --file=/tmp/terms.dump
     ```

  4. On your machine, bring the file out through Railway's SSH:

     ```sh
     ssh -o IdentitiesOnly=yes -i <job key> <the address Railway gives for the service's SSH> \
       cat /tmp/terms.dump > terms-$(date +%F).dump
     ```

     Then delete it from the container, in step 2's open session:

     ```sh
     rm /tmp/terms.dump
     ```

  5. Remove the key from the Railway account and delete both halves from the machine.

  `railway connect postgres --tunnel-only` failed every time it was tried for this, so the SSH route is the one to
  use.

- Try a restore into a scratch database, so that it is known to work before it is needed [R8]. Do steps 1 to 3 of
  the dump above (key, SSH, `pg_dump`), then, inside the container:

  1. Create the scratch database: `psql "$DATABASE_URL" -c 'create database restore_trial'`.
  2. Restore into it: `pg_restore --no-owner --dbname="${DATABASE_URL%/*}/restore_trial" /tmp/terms.dump`.
  3. For each table, run on the original and on the copy, and compare:

     ```sql
     select count(*) from <table>;
     select md5(coalesce(string_agg(t::text, '' order by t::text), '')) from <table> t;
     ```

  4. Drop the copy with `psql "$DATABASE_URL" -c 'drop database restore_trial'`. The drop must name
     `restore_trial`, never `railway`, which is the live database. Then do steps 4 and 5 of
     the dump to keep it offsite, or delete it with `rm /tmp/terms.dump` and do step 5.

  Run on dev on 2026-12-24 ([readiness.md](launch/readiness.md#launch-proofs)): every table then standing
  (`_sqlx_migrations` and the durable tables of SPEC §10.1 at that date) had the same row count and checksum in
  the copy as in the original.
  The database was about 7.8 MB; the dump took about 1.4 s and the restore about 1.6 s.

### 6.4 Deleting a registry name's holder on request

An organisation (or a personal account) may ask support to delete the records of the registry names it holds before
the 6 years after it stopped using PrivateCrates end (SPEC §10.1). Deleting them frees every name it held for any
other organisation to take.

1. Email the requester a random code, for instance from `openssl rand -hex 8`.
2. They prove they control the GitHub account by putting the code in its public profile: for an organisation, in
   its profile description, which only its owners can edit; for a personal account, in a public gist it owns. Check
   it is there, then tell them they may remove it.
3. Read the account's ID:

   ```sh
   gh api users/<login> --jq .id
   ```

4. Check whether either of our Apps is still installed on the account (the App's settings on GitHub →
   **Install App** lists every installation). If one is, stop here: the account still uses PrivateCrates, and the
   records are what keep its names its own. Deleting them would free each name to whichever organisation naming it
   installed the storage App first, which may be another. Tell them to uninstall both Apps first, then ask again.
5. Delete the rows in production: do steps 1 and 2 of §6.3's dump (key, SSH to the Postgres service), then inside
   the container run

   ```sh
   psql "$DATABASE_URL" -1 -c 'delete from slug_holders where org_id = <id> returning slug;' \
     -c 'delete from index_heads where org_id = <id>;' \
     -c 'delete from storage_repositories where org_id = <id>;'
   ```

   It answers the names freed, or no row when the account held none, then how many of its index files' records and
   storage repository records it deleted; all go in one transaction. Then do step 5 of the dump (remove the key).
6. Reply within one month of the request, saying the records are deleted and the names are free. Railway's backups
   keep the rows until they expire, at most 89 days later (§6.3), and an offsite dump taken earlier keeps them until
   that dump is deleted.

An admin of an organisation still using PrivateCrates may instead ask to change its storage repository once it holds
crates (SPEC §5). Check they are an admin and that they have stopped using the old repository (it is the one their
checklist names), then delete that row alone, after steps 1 to 3 and step 5's way in:
`psql "$DATABASE_URL" -c 'delete from storage_repositories where org_id = <id>;'`. The next discovery checks the
repository the storage App selects as at first setup.

## 7. Environment variables

`dev` / `production` values; *secret* means treat as a credential (Railway stores all variables encrypted, but
secrets must never be logged, committed or shared).

| Variable | Secret | dev | production | Purpose, source |
|---|---|---|---|---|
| `BASE_DOMAIN` | no | `dev.privatecrates.dev` | `privatecrates.dev` | Apex host; tenants are `{slug}.BASE_DOMAIN`. |
| `DATABASE_URL` | **yes** | `${{Postgres.DATABASE_URL}}` | `${{Postgres.DATABASE_URL}}` | §6.3. A Railway reference to the environment's Postgres; the durable records (SPEC §10.1). Required: the server refuses to start without it (except for local development over `http`). |
| `REGISTRY_TOKEN_PRIVATE_KEY` | **yes** | unset (refused) | unset (refused) | PEM, multi-line; the EC P-256 key that signs `pcr_` tokens (ES256). For local development only (§3); a deployment refuses to start with it. |
| `REGISTRY_TOKEN_KMS_KEY` | no | key version name | key version name | In place of `REGISTRY_TOKEN_PRIVATE_KEY`: the Cloud KMS key version, of algorithm `EC_SIGN_P256_SHA256`, that signs `pcr_` tokens, `projects/…/locations/…/keyRings/…/cryptoKeys/…/cryptoKeyVersions/N`. Its public half is fetched once at start and verifies every token; a key of another algorithm, or a failed fetch, stops the start. The server never holds the private key. |
| `SESSION_SECRET` | **yes** | unset (refused) | unset (refused) | §3. Encrypts the `__Host-pc_session` cookie. For local development only; a deployment refuses to start with it. |
| `SESSION_KEY_WRAPPED` | **yes** | wrapped key | wrapped key | In place of `SESSION_SECRET`: the base64 of a 32-byte key encrypted by `SESSION_KEY_KMS`; decrypted once at start, so a page view never calls KMS. A failed decrypt stops the start. |
| `SESSION_KEY_KMS` | no | key name | key name | Required with `SESSION_KEY_WRAPPED`: the Cloud KMS symmetric key that decrypts it, `projects/…/locations/…/keyRings/…/cryptoKeys/…`. |
| `WEBHOOK_SECRET` | **yes** | generated | generated | §3. GitHub webhook signatures; set on both Apps. |
| `READER_APP_ID` | no | conversion `id` | conversion `id` | Reader App ID. |
| `READER_APP_SLUG` | no | `privatecrates-dev-reader` | `privatecrates-reader` | Conversion `slug`; builds `https://github.com/apps/{slug}/installations/new`. |
| `READER_APP_CLIENT_ID` | no | conversion `client_id` | conversion `client_id` | Web sign-in and the credential provider's device flow. |
| `READER_APP_CLIENT_SECRET` | **yes** | conversion `client_secret` | conversion `client_secret` | Web sign-in code exchange. |
| `READER_APP_PRIVATE_KEY` | **yes** | unset (refused) | unset (refused) | PEM, multi-line; signs the App's JWTs. For local development only; a deployment refuses to start with it. |
| `READER_APP_KMS_KEY` | no | key version name | key version name | In place of `READER_APP_PRIVATE_KEY`: the Cloud KMS key version that signs the App's JWTs, `projects/…/locations/…/keyRings/…/cryptoKeys/…/cryptoKeyVersions/N`. The server never holds the private key. |
| `STORAGE_APP_ID` | no | conversion `id` | conversion `id` | Storage App ID. |
| `STORAGE_APP_SLUG` | no | `privatecrates-dev-storage` | `privatecrates-storage` | Conversion `slug`; install link in onboarding. |
| `STORAGE_APP_PRIVATE_KEY` | **yes** | unset (refused) | unset (refused) | PEM, multi-line; signs the App's JWTs. For local development only; a deployment refuses to start with it. |
| `STORAGE_APP_KMS_KEY` | no | key version name | key version name | In place of `STORAGE_APP_PRIVATE_KEY`, as `READER_APP_KMS_KEY`. |
| `KMS_CREDENTIALS` | **yes** | service account JSON key | service account JSON key | Required when any `*_KMS_KEY` or `SESSION_KEY_KMS` is set. The key of a service account granted only `roles/cloudkms.signer` on the Apps' keys and the registry-token key, `roles/cloudkms.publicKeyViewer` on the registry-token key, and `roles/cloudkms.cryptoKeyDecrypter` on the session key: it can ask KMS to sign or decrypt with them, never read them. |
| `STRIPE_SECRET_KEY` | **yes** | `sk_test_…` / `rk_test_…` | `sk_live_…` / `rk_live_…` | Stripe API key (§5). |
| `STRIPE_WEBHOOK_SECRET` | **yes** | `whsec_…` (test endpoint) | `whsec_…` (live endpoint) | From `stripe-setup.sh`. |
| `STRIPE_PRICE_ID` | no | `price_…` (test) | `price_…` (live) | From `stripe-setup.sh`. |

Leave these unset (the defaults are right for both environments):

| Variable | Default | Notes |
|---|---|---|
| `PORT` | set by Railway (image default 8080) | The server binds `0.0.0.0:$PORT`. |
| `WEBSITE_DIR` | `/app/website` (set in the image) | The static website build. |
| `PRIVATECRATES_COMMIT` | the commit CI built the image from (set in the image) | Reported as `commit` by `/api/status`; a 40-character lowercase hex commit id, or unset. |
| `PUBLIC_SCHEME` | `https` | `http` only for local testing. |
| `GITHUB_API_URL`, `GITHUB_WEB_URL` | `https://api.github.com`, `https://github.com` | Tests point these at a fake. |
| `STRIPE_API_URL` | Stripe's API | Tests point this at a fake. |
| `KMS_API_URL` | `https://cloudkms.googleapis.com` | Tests point this at a fake. |
| `PREVIEW` | `true` | The preview (docs/preview.md): free for everyone, billing off whatever Stripe configuration is set. Dev sets `false`, billing on a Stripe sandbox (§5.1); production keeps `true` until general availability. |
| `NEW_REGISTRIES_PAUSED` | `false` | `true` stops new registries being set up: the settings step (the account page and `cargo privatecrates setup --slug`) answers `account::new_registries_paused`, and the setup page says new registries are paused. Existing registries are unaffected: they keep serving, publishing, and their admins keep the account page. Turn it on with `railway variable set -e $E -s $S NEW_REGISTRIES_PAUSED=true`, which redeploys; `false` turns it off the same way. |
| `TELEMETRY_CONFIG` | built in | A YAML file for apollo-opentelemetry that replaces the built-in configuration (`crates/privatecrates-server/src/telemetry.yaml`: JSON logs to standard output, at most 20 a second). Use it to export logs, spans and metrics over OTLP. |
| `GRAFANA_CLOUD_INSTANCE_ID`, `GRAFANA_CLOUD_API_KEY`, `GRAFANA_CLOUD_OTLP_ENDPOINT` | none | With the API key set (a sealed variable), logs, request spans and metrics also go to Grafana Cloud (`telemetry-grafana-cloud.yaml`). The endpoint is the stack's OTLP gateway, e.g. `https://otlp-gateway-prod-eu-west-2.grafana.net/otlp`. Neither environment sets them today. Setting them sends logs, which hold personal data (GitHub ids), to Grafana Labs, a new subprocessor: name it in `website/src/lib/trust.ts`, /trust, /legal/privacy and /legal/dpa first, before the variables are set. |
| `RUST_LOG` | `info` | Which logs are kept, by level and module, e.g. `info,privatecrates_server=debug`. |
| `FREE_MEMBER_LIMIT` | 5 | Organisations with at most this many members (active members, from the reader App; not outside collaborators or pending invitations) are free. |
| `TRIAL_DAYS` | 90 | Length of the no-card trial larger organisations get once. |
| `OIDC_ISSUER`, `OIDC_JWKS_URL` | GitHub Actions' | |
| `CRATES_IO_API_URL` | `https://crates.io` | |
| `MAX_CRATE_BYTES` | 20 MiB | |
| `PUBLISH_RATE_PER_MINUTE` | 30 | Per token. |
| `PERMISSION_TTL_SECS`, `TENANT_REFRESH_SECS`, `STORAGE_REFRESH_SECS` | 300, 600, 60 | Cache lifetimes (SPEC §8). |
| `RUST_LOG` | `info,tower_http=info` (set in the image) | e.g. `debug` while investigating. |

## 8. Custom domains and Cloudflare DNS

### 8.1 Add the domains in Railway

```sh
railway domain dev.privatecrates.dev   -e dev        -s privatecrates
railway domain '*.dev.privatecrates.dev' -e dev      -s privatecrates

railway domain privatecrates.dev       -e production -s privatecrates
railway domain www.privatecrates.dev   -e production -s privatecrates
railway domain '*.privatecrates.dev'   -e production -s privatecrates
```

(Or *Settings → Networking → Custom Domain* in the dashboard.) Each command prints the records to create: a CNAME to
a Railway target such as `<random>.up.railway.app`, a TXT verification record, and for wildcards a second CNAME for
`_acme-challenge` [R1][R5]. Both the CNAME and the TXT record are required; the domain does not verify with the CNAME
alone [R1].

### 8.2 Create the records in Cloudflare

In Cloudflare → `privatecrates.dev` → *DNS → Records*. **Every record: Proxy status = DNS only (grey cloud).** Names
are relative to the zone; the targets are what Railway printed.

| Type | Name | Target | For |
|---|---|---|---|
| CNAME | `@` | `<prod-apex>.up.railway.app` | `privatecrates.dev` (Cloudflare flattens a CNAME at the apex [R1]) |
| CNAME | `www` | `<prod-www>.up.railway.app` | `www.privatecrates.dev` |
| CNAME | `*` | `<prod-wildcard>.up.railway.app` | `*.privatecrates.dev` |
| CNAME | `_acme-challenge` | `authorize.railwaydns.net` (as printed) | certificate for `*.privatecrates.dev` |
| TXT | as printed by Railway | as printed | production domain verification (one per domain) |
| CNAME | `dev` | `<dev-apex>.up.railway.app` | `dev.privatecrates.dev` |
| CNAME | `*.dev` | `<dev-wildcard>.up.railway.app` | `*.dev.privatecrates.dev` |
| CNAME | `_acme-challenge.dev` | `authorize.railwaydns.net` (as printed) | certificate for `*.dev.privatecrates.dev` |
| TXT | as printed by Railway | as printed | dev domain verification (one per domain) |

Notes:
- The explicit `dev` records take precedence over the `*` wildcard in DNS, and `*.privatecrates.dev` does not match
  `x.dev.privatecrates.dev`, so the two environments never overlap. `dev` and `www` are reserved slugs, so no tenant
  can claim them.
- SSL/TLS settings in Cloudflare do not apply to DNS-only records; nothing to change there.
- If you add CAA records to the zone, they must allow the CA Railway uses for both `issue` and `issuewild`
  (Let's Encrypt at the time of writing [R5]), or wildcard issuance fails.

Railway shows each domain as verified, then issues its certificate; wildcard certificates can take a few minutes
after the `_acme-challenge` record resolves. Until then Railway serves its own `*.up.railway.app` certificate and
every registry host fails TLS. If the domain shows "Failed to issue TLS certificate" (seen on production's first
deploy, 28 September 2026), press **Try Again** in *Settings → Networking*; the new certificate reaches all of
Railway's edge servers within a minute or two. Check:

```sh
dig +short CNAME _acme-challenge.dev.privatecrates.dev
dig +short CNAME anything.dev.privatecrates.dev
echo | openssl s_client -connect dev.privatecrates.dev:443 -servername probe.dev.privatecrates.dev 2>/dev/null \
  | openssl x509 -noout -subject -ext subjectAltName
```

## 9. Verify a deployment

Run for `A=https://dev.privatecrates.dev` (then `A=https://privatecrates.dev`):

```sh
A=https://dev.privatecrates.dev
curl -fsS $A/healthz; echo                                   # "ok" once tenants are discovered; no GitHub calls
curl -fsS $A/api/session                                     # {"user":null,"orgs":[]}
curl -sS -o /dev/null -w '%{http_code}\n' $A/                # 200, the website
curl -sS -o /dev/null -w '%{http_code}\n' -X POST $A/webhooks/github -d '{}'   # 4xx: unsigned delivery refused
curl -sS -o /dev/null -w '%{http_code}\n' -X POST $A/webhooks/stripe -d '{}'   # 4xx: unsigned delivery refused
curl -fsS $A/api/status | jq .webhooks                       # refused_since_start: 1 after a restart, the unsigned delivery above
curl -fsS $A/api/status | jq .sign_in.state                  # "ok"; "refused": READER_APP_CLIENT_SECRET is refused (§12)
J=$(mktemp)                                                  # cookie jar for a sign-in with a made-up code
S=$(curl -sS -c $J -o /dev/null -w '%{redirect_url}' $A/auth/github/login | sed -n 's/.*[?&]state=\([^&]*\).*/\1/p')
curl -sS -b $J -o /dev/null -w '%{http_code}\n' "$A/auth/github/callback?code=madeup&state=$S"  # 400; the log says why
curl -sS -o /dev/null -w '%{http_code}\n' https://nosuchtenant.dev.privatecrates.dev/index/config.json  # 401, as for a real registry (SPEC §6.7)
echo | openssl s_client -connect dev.privatecrates.dev:443 -servername probe.dev.privatecrates.dev 2>/dev/null \
  | openssl x509 -noout -subject                             # CN=*.dev.privatecrates.dev, not *.up.railway.app
curl -sSI https://www.privatecrates.dev | grep -i '^location'  # production only: redirect to the apex
railway logs -e dev -s privatecrates                         # JSON logs; "tenants discovered", no errors
```

The sign-in with a made-up code works whatever `/api/status` says, and needs no account: the server exchanges the
code with GitHub, which rejects the code when it accepts the client secret. In the service log:

- secret accepted: a warning `sign-in code exchange failed` with `error` `GitHub rejected the sign-in code` (GitHub's
  `bad_verification_code`), and `sign_in.state` is then `"ok"`;
- secret refused: an error `GitHub refused the Reader App's client secret: sign-in fails until a valid one is set in
  this environment` with `check` `READER_APP_CLIENT_SECRET`, and `sign_in.state` is `"refused"`. Set a valid secret
  (§12) and run the check again.

No `sign-in code exchange failed` line and no refusal means the callback refused the state or cookie before asking
GitHub: run the three lines from `J=$(mktemp)` again.

Webhooks are accepted when GitHub's deliveries since the deploy each log an info line `accepted a GitHub webhook
delivery` with GitHub's `event`, and `refused_since_start` grows by no more than the unsigned deliveries this block
sends, whose refusals log `event` `unrecognised`. A refusal of GitHub's own delivery logs a warning `refused a GitHub
webhook delivery: its signature matches none of WEBHOOK_SECRET's values` (or `WEBHOOK_SECRET is not set`) with
`check` `WEBHOOK_SECRET`: see §12.

Webhooks:
- GitHub: each App's *Advanced → Recent Deliveries* shows the `ping` sent at creation (it failed if the service was
  not up yet: press **Redeliver**; expect 2xx).
- Stripe: Dashboard → *Developers → Webhooks* → the endpoint → **Send test event**
  (`customer.subscription.updated`); expect 2xx.

Sign-in and onboarding, with the test organisation (dev first; in production use a real card and cancel afterwards,
or a 100% coupon):

1. Open `$A/account`, **Sign in with GitHub**; authorise the reader App. The account page lists your organisations.
2. Choose the test organisation. Follow the checklist:
   1. install the reader App on all repositories;
   2. create a private storage repository (e.g. `privatecrates-test/crates-store`) and enable **immutable
      releases** in its *Settings → General → Releases*;
   3. install the storage App on **only** that repository;
   4. choose the registry name (slug); this creates `privatecrates.toml` in the storage repository (check the
      commit is by the storage App and verified). Over `FREE_MEMBER_LIMIT` members (to test billing on dev, set
      `FREE_MEMBER_LIMIT=0` for the dev service first), the same form asks for a **Billing email** and its button
      reads **Create registry and start 3-month free trial**: no card is asked for;
   5. the plan: with at most `FREE_MEMBER_LIMIT` members the step is already done ("Free: 3 of 5 members"); over
      it, the trial started with the registry, so the status is *trialing* at once and the checklist lists no plan
      step. Add the test card `4242 4242 4242 4242` (any future expiry and CVC) in the billing portal.
3. The registry answers:

   ```sh
   curl -fsS -H "Authorization: $(gh auth token)" https://<slug>.dev.privatecrates.dev/index/config.json
   ```

4. With the credential provider (built from this repository: `cargo install --path crates/cargo-credential-privatecrates`),
   in a scratch project:

   ```toml
   # .cargo/config.toml
   [registries.test]
   index = "sparse+https://<slug>.dev.privatecrates.dev/index/"
   credential-provider = ["cargo-credential-privatecrates"]
   ```

   `cargo login --registry test` runs the device flow; `cargo search --registry test hello` then succeeds.
   Publishing uses a GitHub Actions workflow in a repository of the test organisation (SPEC §3.4).
   `.github/workflows/publish-probe.yml` publishes to and reads from dev's `instantstartup` registry (§14.8).
5. Billing: *Manage billing* opens the Stripe portal; cancel the subscription and check the account page shows it
   ending at the period end.
6. Remove a member from the test organisation and check they lose access at once (the `organization` webhook).

## 10. Promote to production

After a commit has run in dev and CI is green on it:

**Releasing to production.** When a release is ready (a pinned dev commit with every check green), the Director sends
the founder one card for that release: what is in it in plain words, what could go wrong, and that it can be undone at
Railway → production → privatecrates → Deployments → Rollback on the deployment before. The founder's yes on that card
is the only permission the release needs. The host task that promotes dev to main names the pinned commit and that
card's number; nothing else asks again. The fast-forward below is what that host task runs:

```sh
git fetch origin
git push origin origin/dev:main      # fast-forward only; fails if main has diverged
```

To promote an older commit: `git push origin <sha>:main` (must still be a fast-forward).

The branches are protected by rulesets in *GitHub → Settings → Rules*, none of which anyone bypasses except where
named:

- **`dev`** (ruleset "dev", id 30434967): no deletion, no force push, and changes only through a pull request,
  merged by squash or by merge commit. The pull request needs no approving review on GitHub: lane pull requests are
  opened, reviewed and merged under one GitHub account, which cannot approve its own, and keel's review rounds and the
  final review are the review. So every commit `dev` holds came through a pull request, which matters as releases are
  tagged on it (§13). keel merges on its own gate before GitHub's checks finish, so `dev` requires no checks yet; that
  comes once keel waits for GitHub's checks.
- **`main`** (ruleset "main", id 30435067): no deletion, no force push, and these GitHub Actions checks green on
  the commit pushed:
  - `Rust, open-source crates (fmt, clippy, test)`
  - `Rust, server (fmt, clippy, test)`
  - `Client tools on their minimum Rust (rust-version)`
  - `Rust, server (Postgres records)`
  - `Website (check, lint, build)`
  - `Status page (test, type-check, dry-run deploy)`
  - `Docker image builds`
  - `Workflow files (actionlint)`
  - `Dependencies (RustSec advisories, licences, sources, notices)`

  The dependency check is required too, so a commit is promoted only if no advisory was known against its
  dependencies when its checks ran. An advisory with no fixed release is handled by a reviewed change to `deny.toml`
  naming it and why. The CI job `Repository rules (main requires every CI job)` fails when `main` does not require
  one of `ci.yml`'s jobs that runs on every event (one with no job-level `if`); it is not itself required. A second
  ruleset, "main updaters" (id 30435068), lets only maintainers and admins update `main`. The promotion above passes
  both: it is a fast-forward to a `dev` commit whose checks already passed on `dev`.

Once `main`'s required checks pass on the commit, the job `Deploy production (dev's image by digest)` deploys the
image CI built from `dev` for that commit, by digest (§6.1). A commit with no attested image from `dev` fails that job,
and production keeps what it runs. Then run §9 against `https://privatecrates.dev`.

To merge `main` into `dev` by hand, open a pull request from `main` into `dev` and merge it with a merge commit once
its checks pass.

Dependabot security updates are on. `dev` is the repository's default branch, so their pull requests, like version
updates, open against `dev` and land there through keel; `main` only moves by the promotion above. The scheduled run of
`ci.yml`, the daily dependency check, runs on the default branch, `dev`, so a new advisory shows there first.

In an emergency, a repository admin turns a ruleset off, makes the fix, and turns it back on:

```sh
gh api -X PUT repos/instantstartup/privatecrates.dev/rulesets/<id> -f enforcement=disabled
# … the fix …
gh api -X PUT repos/instantstartup/privatecrates.dev/rulesets/<id> -f enforcement=active
```

`gh api repos/instantstartup/privatecrates.dev/rulesets` lists the ids. The change shows in the ruleset's history
(*Settings → Rules →* the ruleset *→ History*) and in the organisation's audit log.

## 11. Roll back

Registry data is on GitHub and billing on Stripe; the server's own durable records (SPEC §10.1) are in Postgres,
which a rollback leaves as it is. An older build starts on it, ignoring the migrations it does not know
(`records::migrate`). That holds because every migration only adds (a new table, or a column an older build need
not set); a table or column is dropped only once no rollback target still reads it.

- **Fastest:** Railway dashboard → the service → *Deployments* → the last good deployment → **⋮ → Rollback** (the
  rollback the release card names). This restores that deployment's image **and its variables** [R3]; deployments older
  than the plan's retention window cannot be rolled back.
- **Then make git agree**, or the next push redeploys the bad commit: revert the bad commit on `dev` through a pull
  request, as every change to `dev` goes, then promote that commit with §10's fast-forward once its checks pass on
  `dev`. A revert made on `main` itself is refused: it has not run the checks `main` requires, and `main` only ever
  fast-forwards to a `dev` commit. Avoid force-pushing `production`.
- **Then deploy again once git agrees:** a later push to `main` runs `Deploy production (dev's image by digest)` for
  its commit. To deploy `main`'s head again, re-run that job in its run; a run whose commit is no longer the head of
  `main` deploys nothing.
- A bad variable: fix it with `railway variable set …`; Railway redeploys.
- To close sign-ups without a rollback, set `NEW_REGISTRIES_PAUSED=true` (§7): no new registry can be set up, and
  existing ones are unaffected. It can be set together with a rollback.
- A deploy that fails its health check never receives traffic; the previous one keeps serving.

A deploy keeps the previous deployment serving until the new one passes `/healthz`, so a failed deploy needs no
action beyond fixing it. A rollback does not wait for `/healthz`: Railway moves traffic to the restored deployment as
soon as it listens, while its first tenant discovery is still running, and stops the old one once it has drained
(`drainingSeconds` in `railway.json`). Until that discovery ends, `/healthz` answers 503 `discovering tenants`, and
registry hosts and the account API wait for it, up to 3 s, then answer 503 `server::starting` with `Retry-After: 1`.
On dev the discovery took about a second each way, so a switch is seen as a slower answer. At scale it lasts as long
as start-up ([scaling.md §2](scaling.md#2-limits), *Registries unavailable while starting*), and a request past the
3 s meets the 503, which Cargo's own retries of a 503 (`net.retry`, 3 by default) may absorb.

The server starts and serves the website and docs without GitHub, then discovers tenants in the background,
retrying after 5 s, 10 s, 20 s and so on, up to `TENANT_REFRESH_SECS`, or after as long as GitHub asks when it limits
our rate. The same backoff follows a failure after the first success; a success of every organisation goes back to
one discovery every `TENANT_REFRESH_SECS`. A webhook, onboarding read or registry setup that needs a discovery asks for
one of its organisation and waits up to 15 s for it; however many ask, discoveries start at most every 10 s, never
before a failure's backoff ends, and each loads only the organisations asked for and those whose installations
changed. While the first discovery runs, registry hosts and
the account API wait up to 3 s for it, then answer 503 with `Retry-After: 1`; once a discovery has failed with none
succeeded, they answer 503 at once. Until the first discovery succeeds, `/healthz` answers 503 with one line saying why:

| `/healthz` body | Meaning | What to do |
| --- | --- | --- |
| `ok` (200) | Tenants discovered | Nothing |
| `discovering tenants` | The first discovery has not finished | Wait |
| `GitHub refused the Reader App` | GitHub answered 401 to the Reader App's JWT | Check `READER_APP_ID` and `READER_APP_KMS_KEY` (`READER_APP_PRIVATE_KEY` in local development) |
| `GitHub refused the Storage App` | GitHub answered 401 to the Storage App's JWT | Check `STORAGE_APP_ID` and `STORAGE_APP_KMS_KEY` (`STORAGE_APP_PRIVATE_KEY` in local development) |
| `tenant discovery failed; see the log` | GitHub did not answer in time, limited our rate, or answered with an error | Read the `tenant discovery failed; retrying` line in the log for which; once GitHub answers, it recovers by itself |

The log says the same at `error` level, with the App's id and the variables to check, never their values. A deploy
whose App is refused therefore never passes its health check and never replaces the working one. Once a discovery
has succeeded, a later failure leaves `/healthz` at `ok` and the last known tenants keep serving.

## 12. Rotate secrets

| Secret | How | Effect |
|---|---|---|
| `REGISTRY_TOKEN_KMS_KEY` | create a new key version (`EC_SIGN_P256_SHA256`), set its name, deploy | outstanding `pcr_` tokens stop working once the deploy is live; CI jobs re-exchange |
| `SESSION_KEY_WRAPPED` | encrypt a new 32-byte key with `SESSION_KEY_KMS`, set its base64, deploy | everyone is signed out of the website |
| `WEBHOOK_SECRET` | it takes several values separated by commas: add the new value beside the old (`old,new`), deploy; set the new value on both Apps; then remove the old value and deploy again | none |
| App private key | App settings → *Generate a private key*; import it as a new key version of the App's Cloud KMS key; set `*_APP_KMS_KEY` to that version; deploy; then delete the old key in the App settings | none |
| `READER_APP_CLIENT_SECRET` | App settings → *Generate a new client secret*; set; deploy; delete the old one | none if the new secret is set and deployed before the old one is deleted; deleting or revoking the one in use at GitHub breaks sign-in at once (registries, discovery and `/healthz` carry on) |
| `STRIPE_WEBHOOK_SECRET` | Dashboard → webhook → *Roll secret* (Stripe keeps the old one valid for a period you choose) | none |
| `STRIPE_SECRET_KEY` | Dashboard → API keys → *Roll key* | none if set before the old key expires |
| `DEV_STORE_READ_TOKEN` (repository Actions secret on `instantstartup/privatecrates.dev`) | new fine-grained token, resource owner `instantstartup`, repository `instantstartup/privatecrates-dev-store` alone, permission Contents read-only; set the secret; run the publish probe by hand (§14.8); then delete the old token | none if set before the old token expires; once it expires the publish probe's verify fails red until it is replaced |
| `GHCR_PULL_TOKEN` (GitHub environments `dev` and `production`) | new classic token with `read:packages` alone, on `GHCR_PULL_USER`'s account; set it in both environments; push to `dev`, or re-run the last deploy job in each environment; then delete the old token | none if set before the old token expires (§6.1) |

After any rotation, run §9's sign-in and webhook checks on each site.

## 13. Release the client tools

`cargo-credential-privatecrates`, `cargo-privatecrates` and `privatecrates-verify` (with `privatecrates-common` and
`privatecrates-auth`) are released by
[`.github/workflows/release.yml`](../.github/workflows/release.yml) when a tag `vX.Y.Z` is pushed: binaries for Linux
(x86_64, aarch64), macOS (aarch64, x86_64) and Windows (x86_64) with GitHub build-provenance attestations, a GitHub
release with the archives and `SHA256SUMS` (where `cargo binstall` finds them), then crates.io. The build jobs hold
a read-only token; a separate job, which builds and runs nothing, holds the attestation token and attests the archives
and bare binaries they upload.

The `sign` job, which also checks out and runs nothing of the project's, generates a minisign key pair for this run
alone, signs every archive (`<archive>.sig`, a release asset beside it, where `cargo binstall` looks), deletes the
private key and hands the public key on as its output. No signing key is stored anywhere. Before anything reaches
crates.io, the `signed` job checks every archive the release serves against that public key with minisign, writes it
into the three binary crates' manifests with `deploy/release/binstall-signing.sh` and checks that `cargo binstall
--only-signed` installs each binary from the release, then that the same command fails with another key. `publish`
writes the same `[package.metadata.binstall.signing]` table and publishes with `--allow-dirty`: that table is
the one difference between the published crates and the tagged commit, so each version on crates.io carries its own
release's key. To retry a failed release, use *Re-run failed jobs*, which keeps the first run's `sign` output: a
whole-workflow re-run generates a new key that the release's signatures don't match, so `signed` fails and nothing is
published.

One-time setup:

1. **crates.io requires the first version of each crate to be published by hand**; trusted publishing can only be
   configured for a crate that exists [C1][C2]. From a clean checkout of the release commit, with a crates.io API
   token that has the `publish-new` scope (crates.io → Account Settings → API Tokens; expire it after a day):

   ```sh
   cargo login                     # paste the token
   cargo publish --locked -p privatecrates-common -p privatecrates-auth -p cargo-credential-privatecrates \
     -p cargo-privatecrates -p privatecrates-verify
   cargo logout
   ```

   Then push the tag `v0.1.0`; the workflow builds the binaries and release and skips the crates already on crates.io.
2. On crates.io, for **each** of the five crates, *Settings → Trusted Publishing → Add*: GitHub, repository owner
   `instantstartup`, repository `privatecrates.dev`, workflow `release.yml`, environment `crates-io` [C1].
3. In GitHub → repository *Settings → Environments*, create `crates-io` with the repository owner's account as its
   required reviewer, so every publish waits for that approval, and restrict it to tags `v*`.
4. In *GitHub → Settings → Rules*, add a **tag** ruleset ("release tags", id 30435071) targeting `v*`: restrict
   creations, updates and deletions, with maintainers and admins allowed to bypass. Pushing a tag publishes to
   crates.io, so tagging is the step that needs a maintainer, and with `dev`'s ruleset (§10) only a commit that came
   through a pull request can be tagged.
5. Revoke the API token; from now on no crates.io secret exists anywhere.

The workflows the server and website hand out (publish, CI, verifier) install the release named by
`RELEASE_VERSION` in `crates/privatecrates-common/src/install.rs`, mirrored in `website/src/lib/snippets.ts`. A
workflow pinned to a release that is not published yet fails at its install step, so the pin moves only after the
release exists: the crates' version goes up first, the release is tagged on `dev`, and the pin follows. Every page,
on dev and in production, names a published release throughout.

Each release:

1. **Bump the crates, not the pin.** On a pull request into `dev`, set `version = "X.Y.Z"` in
   `crates/privatecrates-common`, `privatecrates-auth`, `cargo-credential-privatecrates`, `cargo-privatecrates` and
   `privatecrates-verify`, the shared crates' `version =` in the others' `[dependencies]` and in
   `crates/privatecrates-server/Cargo.toml`, and their entries in both `Cargo.lock` files. `RELEASE_VERSION` stays.
   Merge it; CI green on `dev`.
2. **Tag the merged commit on `dev`.** The workflow refuses a commit `dev` does not hold, and a tag that does not
   match the five crate versions:

   ```sh
   git fetch origin
   git tag -a vX.Y.Z <sha> -m vX.Y.Z && git push origin vX.Y.Z
   gh run watch $(gh run list --workflow release.yml --branch vX.Y.Z --limit 1 --json databaseId --jq '.[0].databaseId')
   gh release view vX.Y.Z                     # the archives, their .sig files and SHA256SUMS
   cargo search cargo-privatecrates --limit 1  # crates.io serves X.Y.Z (each of the five: crates.io/crates/<name>)
   ```

   Production is untouched: it still runs `main` and names the previous release.
3. **Move the pin.** On a pull request into `dev`, set `RELEASE_VERSION` to `X.Y.Z` in both files above. Merge it;
   the dev site now hands out workflows that install X.Y.Z.
4. **Promote** `dev` to `main` (§10). Production gets the pages and the pin together, both naming a published release.

Verify an artefact with the command below, which accepts only an attestation made by the release workflow at that
version's tag:

```sh
gh attestation verify <file> --repo instantstartup/privatecrates.dev \
  --signer-workflow instantstartup/privatecrates.dev/.github/workflows/release.yml --source-ref refs/tags/vX.Y.Z
```

The tag is annotated, not signed. What protects a release is the `v*` tag ruleset of setup step 4, under which only
maintainers and admins create, change or delete a `v*` tag, together with GitHub's build-provenance attestations on
the binaries, checked by the command above. Signing tags would need a key held by the repository's owner; whether to
sign is left to a later security review.

Checks afterwards, once step 4 is live:

- §9 against `https://privatecrates.dev`.
- A workflow generated from the live setup or publish page names X.Y.Z, and its install step succeeds on a runner.
- `cargo binstall --only-signed --dry-run cargo-privatecrates` resolves X.Y.Z.
- With the released CLI, the setup page's commands run as shown, and `cargo privatecrates --help` (and each
  subcommand's `--help`) lists the flags the pages use.

Going back:

- **The site:** §11: Railway's rollback, then the revert on `dev`, promoted by §10.
- **The pin:** revert the pull request of step 3 (then §10). Generated workflows go back to the previous release, which
  stays published.
- **crates.io:** `cargo yank --version X.Y.Z -p <crate>` for each crate, with a crates.io token of an owner: trusted
  publishing gives none outside the release workflow. A yank keeps lockfiles that already name X.Y.Z working.
- **The GitHub release:** with immutable releases it cannot be altered or its archives replaced; a new patch release
  replaces it, through the same four steps.

## 14. Status page

`https://status.privatecrates.dev` is a Cloudflare Worker in `status/` (docs/trust-and-status.md §1), deliberately
not on Railway so it stays up when we are down. Every minute a Cron Trigger probes both environments (`/healthz`,
`/api/status`, and the canary registry's `/index/config.json`, which must answer `401` with `WWW-Authenticate`) and
reads GitHub's and Stripe's status pages [W6]; it keeps 90 days of per-minute results and per-day summaries in D1. `/` is
production, `/dev` is dev; each has `/feed.xml` (incidents, Atom) and `/api/summary.json`. It also pages the owner
when something of ours breaks (§14.5). It is deployed by hand, not by Railway or CI.

You need a Cloudflare account with the `privatecrates.dev` zone (already there for DNS), Node 24 and pnpm (via
corepack). Wrangler is a dev dependency; log in once with `pnpm exec wrangler login` (or set `CLOUDFLARE_API_TOKEN`
to a token with *Workers Scripts: Edit*, *D1: Edit*, *Workers Routes: Edit* and, for the zone, *DNS: Edit*).

### 14.1 The canary registry

Each environment's canary is a registry slug on that apex (`canary` in `status/wrangler.jsonc` under `vars`,
`ENVIRONMENTS[].canary`). Since every name answers like a registry without access (SPEC §6.7), any slug answers 401,
so the probe proves the server, DNS, TLS and tenant routing, not that a particular registry works; a broken App key
shows instead as GitHub errors in `/api/status`, which the page reads. Prefer a real registry we own (dev uses
`uxlint-net`), so that the probe will catch more if it ever authenticates. Check:

```sh
curl -si https://canary.dev.privatecrates.dev/index/config.json | grep -Ei '^(HTTP|www-authenticate)'
curl -si https://canary.privatecrates.dev/index/config.json     | grep -Ei '^(HTTP|www-authenticate)'
# HTTP/2 401 and a www-authenticate header, for each
```

### 14.2 First deploy

```sh
cd status
pnpm install --frozen-lockfile

# 1. The database. Prints a database_id: paste it into wrangler.jsonc (d1_databases[0].database_id) and commit it
#    (it is an identifier, not a secret).
pnpm exec wrangler d1 create privatecrates-status        # [W1][W5]

# 2. Its tables (every file in migrations/: the probe history, and the alerting state).
pnpm exec wrangler d1 migrations apply privatecrates-status --remote

# 3. Test, then deploy. `deploy` runs the build (incidents, fonts), uploads the Worker and its static assets, sets
#    the every-minute Cron Trigger, and creates the status.privatecrates.dev Custom Domain with its DNS record and
#    certificate.
pnpm test
pnpm exec wrangler deploy
```

**DNS.** Do not create a record for `status` yourself: the Custom Domain (`routes` with `custom_domain: true` in
`wrangler.jsonc`) makes it, and refuses if a CNAME for `status` already exists, so delete any such record first
[W3]. The record it creates is **proxied** (orange cloud), which Workers Custom Domains require; that is fine for
this host, unlike the Railway hosts in §8, because no tokens or customer data ever reach it. The explicit `status`
record takes precedence over the `*` wildcard to Railway, and `status` is a reserved slug, so no tenant can claim
it. A Custom Domain matches the whole host (every path), so it is the equivalent of the route
`status.privatecrates.dev/*`; it takes no path pattern [W3].

The first check runs within a minute (new Cron Triggers can take up to 15 minutes to reach the whole network [W4]).
Check:

```sh
curl -s https://status.privatecrates.dev/api/summary.json | jq '{checked_at, state}'
curl -s https://status.privatecrates.dev/dev/api/summary.json | jq '.components[] | {id, state, cause}'
pnpm exec wrangler tail privatecrates-status        # live logs, including the scheduled runs
```

To try it locally first: `pnpm exec wrangler d1 migrations apply privatecrates-status --local`, then `pnpm dev`, and
trigger a run with `curl 'http://localhost:8787/__scheduled?cron=*+*+*+*+*'` (it probes the real environments).

### 14.3 Post or update an incident

Incidents are Markdown files in `status/incidents/`, deployed with the Worker; `status/incidents/README.md` has the
format and `_example.md` every field.

```sh
cd status
cp incidents/_example.md incidents/2026-10-02-publish-errors.md   # then edit: remove `example: true`
pnpm build && pnpm test                                             # a mistake in the file fails here
pnpm exec wrangler deploy
git add incidents/2026-10-02-publish-errors.md && git commit -m "Status: publish errors" && git push
```

For each update, add an entry under `updates` (and `end` once it is over) and deploy again. While an incident has no
`end`, its components are shown as at least its `impact`, whatever the probes say.

### 14.4 Changes and rollback

Change the probed environments, the canary slug or the upstream URLs in `vars` in `wrangler.jsonc` and deploy.
Schema changes go in a new `migrations/000N_*.sql`, applied with the `migrations apply --remote` command above
before deploying. `pnpm exec wrangler rollback` returns to the previous version; `pnpm exec wrangler deployments
list` shows them. CI runs the tests and `wrangler deploy --dry-run` on every change under `status/`.

Storage is D1, not KV: every minute the Worker adds a row per environment and updates that day's summary, and prunes
rows older than 90 days by range; D1 does that with one SQL statement each and is strongly consistent, while KV
allows one write per second per key, is eventually consistent (a read-modify-write of a day's summary could lose
minutes) and cannot delete by range [W2][W5]. At about 8,600 rows written a day, it is well inside D1's free
allowance of 100,000 a day [W5]; KV's free plan allows 1,000 writes a day [W2].

**Stripe's status.** `STRIPE_STATUS_URL` is Statuspage's `/api/v2/summary.json` as planned, but
`status.stripe.com` is not a Statuspage site and answers 404 there (September 2026); its older `/current` JSON has
not changed since February 2024. The page therefore shows Stripe's status as "could not be read automatically"
with a link, and Billing is judged from the server's own Stripe error rate in `/api/status`. If Stripe publishes a
Statuspage-compatible API, point the var at it.

### 14.5 Alerts: ntfy and email

The status Worker pages the owner (the only responder). Urgent pages go to the **ntfy** phone app; **email** gets
every page and notification as a second channel, with the same text. The logic is `status/src/alerting.ts`; the
channels are `status/src/notify.ts`.

**What pages, and what doesn't.** After each minute's checks, for each environment and component:

| Situation | Message | ntfy priority |
|---|---|---|
| One of *ours* degraded or down for **2 consecutive runs** (our probes fail, or errors calling GitHub or Stripe that they have not reported) | Page: what, whose fault, since when, why | production **5** (urgent); dev 3 |
| It gets worse (degraded to down) | Page | production 5; dev 3 |
| It gets better (down to degraded) | Update | 3 |
| Still ours and still broken, in production | Reminder, every **30 minutes** | 5 |
| It recovers (the first good run) | Resolved, with how long it lasted | 3 |
| A problem attributed to **GitHub or Stripe** (e.g. a GitHub Actions incident), for 2 runs | Notice: "Publishing degraded: GitHub Actions is having an incident: … (link). Nothing to fix on our side." | 2 (no sound) |
| That upstream problem ends | Notice | 2 |

It does **not** page for a problem seen in only one run; for GitHub trouble that is not reaching us (the page's
"GitHub degraded but we're fine" note); for a component raised only by an incident we wrote ourselves
(`status/incidents/`); or more than once per component in **10 minutes** (flap protection: a change held back is sent
on the first run after the window if it still holds; recoveries are never held back). Dev is never urgent and has
no reminders. Everything that changes in one environment in one run is **one** message ("Production: Registry reads,
Downloads and Publishing down"), with a link to that environment's status page. What was last said, per environment
and component, is kept in D1 (`migrations/0002_alerts.sql`) and saved before sending, so a restart, a retried cron run
or two overlapping runs never page twice. If ntfy or email fails, the Worker logs it (`wrangler tail`) and carries
on; the probes and the page never depend on it. With neither channel configured, alerting is silently off (as in
`wrangler dev`).

**1. ntfy (the phone app)** [N1][N2]. Install ntfy from Google Play, F-Droid or the App Store. Make up a long random
topic name: on ntfy.sh anyone who knows it can read and post to it, so it is the credential.

```sh
openssl rand -hex 16 | sed 's/^/privatecrates-/'     # e.g. privatecrates-3f9c…; keep it in the password manager
```

In the app, tap **+**, enter the topic (server `https://ntfy.sh`), and subscribe. On **Android**, turn on *Instant
delivery* for the subscription, then in the app's notification settings open the *Max priority* channel and allow
it to **override Do Not Disturb** [N2]. On **iOS**, the app does not yet mark urgent messages as critical or time
sensitive (ntfy issue #1235) [N4], so allow the ntfy app in the Do Not Disturb Focus (*Settings → Focus → Do Not
Disturb → Apps → Add ntfy*); that lets every ntfy message through, including the priority 2 notices. Then:

```sh
cd status
pnpm exec wrangler secret put NTFY_TOPIC     # paste the topic name
```

`NTFY_URL` (a var in `wrangler.jsonc`, default `https://ntfy.sh`) points at another server; for a self-hosted server
or a reserved topic on a paid ntfy.sh account, also `pnpm exec wrangler secret put NTFY_TOKEN` with an access token
(`tk_…`), sent as `Authorization: Bearer` [N1].

**2. Email (Cloudflare Email Routing)** [W7][W8][W9]. In the Cloudflare dashboard, for the `privatecrates.dev` zone:
*Email → Email Routing*, enable it (it adds its MX and SPF records), then under *Destination addresses* add the
owner's address and click the link in the verification email. The Worker sends as `alerts@privatecrates.dev`
(`ALERT_EMAIL_FROM`) through the `send_email` binding `ALERT_EMAIL` in `wrangler.jsonc`, which may only send from
that address; with Email Routing alone it can only send to verified destination addresses, and those sends are free
[W8]. Put the verified address in `wrangler.jsonc`:

```jsonc
"ALERT_EMAIL_TO": "owner@example.com"
```

and deploy (`pnpm exec wrangler deploy`). Subjects read `[PrivateCrates production] Publishing down`, and
`[resolved] [PrivateCrates production] Publishing recovered after 12 min`. The message is a small hand-built RFC 5322
plain-text email with a `Message-ID`, `Date` and `Auto-Submitted: auto-generated` header, passed to `EmailMessage`
from `cloudflare:email` [W7].

**3. Test it.** After deploying:

```sh
cd status
pnpm alert:test                                   # sets the ALERT_TEST secret to a fresh value
pnpm exec wrangler tail privatecrates-status      # "alert test: ntfy sent, email sent" within a minute or so
```

The next cron run sees an `ALERT_TEST` value it has not sent before, records it in D1 and sends one **urgent test
page** (priority 5, like a production outage) and one email, through the real bindings. Try it with the phone on
Do Not Disturb. It cannot be triggered over HTTP; only someone who can deploy the Worker can set a secret. Each value
is sent once; remove it afterwards with `pnpm exec wrangler secret delete ALERT_TEST`.

**Limits.** ntfy.sh limits publishing per client IP [N3]; Workers share outgoing IPs, so an unlucky 429 is possible.
It is logged, and the email still goes. A reserved topic with a token, or a self-hosted server, avoids it. Alerting
adds one D1 row written per environment per minute, plus a few when something changes (about 2,900 a day).

### 14.6 Railway notifications

The status page sees outages from outside; Railway knows about failed builds and crashes first. There is no
per-project email toggle to switch on (September 2026): Railway emails the project's members, at their account
address, when a deployment **crashes** after reaching its restart limit [R3], and reports a **failed** build or deploy
(and crashes) through project webhooks [R7]. So:

- make sure the owner is a member of the Railway project and that mail from Railway is not filtered
  away;
- for failed deploys, add a webhook under *Project → Settings → Webhooks* for *Failed* and *Crashed* deployments
  [R7], pointing at something that emails or pushes (a Slack or Discord channel, or a small receiver);
- a process that dies after a successful deploy and is restarted sends nothing [R8]; the status page pages for that
  if it lasts two minutes.

### 14.7 Scheduled health check

`.github/workflows/health.yml` asks both environments' `/healthz` every 15 minutes (at minutes 7, 22, 37 and 52) from
GitHub's runners, independently of the status Worker: each fails when `/healthz` does not answer 200 within 10 s,
three tries 20 s apart. A failed run is red in the repository's Actions tab, and GitHub e-mails a failed scheduled run
to the account that last changed the workflow's `cron` line on `dev`; that e-mail has not yet been seen to arrive. It
runs from `dev`, the default branch, as GitHub runs schedules from the default branch. GitHub turns a public
repository's schedules off after 60 days with no activity in it; the Actions tab then offers to turn the workflow back
on.

### 14.8 Publish probe

`.github/workflows/publish-probe.yml` checks publishing and reading on dev's `instantstartup` registry
(`https://instantstartup.dev.privatecrates.dev`), with the credential provider built from the checkout and the
job's OIDC token. Run by hand (*Actions → Publish probe → Run workflow*), it publishes `ci/publish-probe` as version
`0.0.<run number>`, then resolves exactly that version from the index and downloads it. A push to `dev` that changes
`ci/publish-probe/**`, `crates/privatecrates-verify/**`, `crates/privatecrates-common/**` or the workflow file runs the
same publish and read. A push or hand run first waits, up to 60 minutes, until dev's `/api/status` reports the run's
commit or a newer one containing it, and fails red if it never does. Once a day it resolves and downloads the newest
`0.0.x`, publishing nothing. A failed run is red in the Actions tab, and GitHub e-mails a failed scheduled run to the
account that last changed the workflow's `cron` line on `dev`. The schedule runs from `dev`, the default branch, and
GitHub turns it off after 60 days with no activity in the repository, as for §14.7. The daily reads fail until one run
has published a release. Releases are immutable, so each publishing run keeps one for good, and re-running a run whose
publish step passed fails on the version it already published: start a new run instead.

Every run, the daily one too, then clones `instantstartup/privatecrates-dev-store`, the registry's storage repository,
with the repository secret `DEV_STORE_READ_TOKEN` (§12), and runs `privatecrates-verify`, built from the run's commit,
over its whole history as `privatecrates-dev-storage[bot]`, the dev storage App. A finding, a failure to read GitHub or
the store, or an unset or expired secret turns the run red. A run whose publish or read failed stops before it.

## 15. Sources

Consulted in September 2026, except [S8], consulted in December 2026.

- [R1] Railway, *Working with Domains* (custom domains, wildcard domains, Cloudflare, plan limits):
  <https://docs.railway.com/networking/domains/working-with-domains>
- [R2] Railway, *Config as Code*: <https://docs.railway.com/reference/config-as-code>
- [R3] Railway, *GitHub Autodeploys* (trigger branch, Wait for CI) and *Deployment actions* (rollback):
  <https://docs.railway.com/deployments/github-autodeploys>, <https://docs.railway.com/deployments/deployment-actions>
- [R4] Railway CLI: <https://docs.railway.com/cli/variable>, <https://docs.railway.com/cli/domain>,
  <https://docs.railway.com/cli/environment>, <https://docs.railway.com/cli/add>
- [R5] Railway Help Station, wildcard certificates with Cloudflare (`_acme-challenge` DNS only, CAA for Let's Encrypt):
  <https://station.railway.com/questions/wildcard-domain-ratioiq-app-525-ssl-ha-951f62cd>,
  <https://station.railway.com/questions/wildcard-custom-domain-brimwise-com-fa-4721f68b>,
  and *Troubleshooting SSL*: <https://docs.railway.com/networking/troubleshooting/ssl>
- [R6] Cloudflare, Universal SSL covers the apex and one level of subdomain; Advanced Certificate Manager for deeper
  names: <https://developers.cloudflare.com/ssl/edge-certificates/universal-ssl/limitations/>
- [R7] Railway, *Backups* (schedules and retention, restore, same project and environment, wiping deletes backups,
  incremental billing): <https://docs.railway.com/volumes/backups>
- [R8] Railway, *Back Up and Restore Postgres* (volume backups, point-in-time recovery, `pg_dump`, restore drills):
  <https://docs.railway.com/guides/postgres-backups-restores>
- [R9] Railway, *Public API* (project tokens, errors) and *Manage Services* (`serviceInstanceUpdate`,
  `serviceInstanceDeployV2`): <https://docs.railway.com/integrations/api>,
  <https://docs.railway.com/integrations/api/manage-services>
- [G1] GitHub, *Registering a GitHub App from a manifest*:
  <https://docs.github.com/en/apps/sharing-github-apps/registering-a-github-app-from-a-manifest>
- [G2] GitHub REST, *Create a GitHub App from a manifest*:
  <https://docs.github.com/en/rest/apps/apps#create-a-github-app-from-a-manifest>
- [G3] GitHub, *Webhook events and payloads* (availability and required permissions per event):
  <https://docs.github.com/en/webhooks/webhook-events-and-payloads>
- [G4] GitHub, *Generating a user access token for a GitHub App* (device flow must be enabled in settings; expiring
  tokens): <https://docs.github.com/en/apps/creating-github-apps/authenticating-with-a-github-app/generating-a-user-access-token-for-a-github-app>
- [G5] GitHub Actions, *Control the concurrency of workflows and jobs* (one running and one pending run per group; a
  newer pending run cancels the older):
  <https://docs.github.com/en/actions/writing-workflows/choosing-what-your-workflow-does/control-the-concurrency-of-workflows-and-jobs>
- [S1] Stripe API: products <https://docs.stripe.com/api/products/create>, prices
  <https://docs.stripe.com/api/prices/create>
- [S2] Stripe, API versions: <https://docs.stripe.com/upgrades>
- [S3] Stripe API, *Create a webhook endpoint* (secret returned on creation, `api_version`):
  <https://docs.stripe.com/api/webhook_endpoints/create>
- [S4] Stripe API, customer portal configurations and sessions (default configuration):
  <https://docs.stripe.com/api/customer_portal/configurations/create>,
  <https://docs.stripe.com/api/customer_portal/sessions/create>
- [S5] Stripe, *Use free trial periods on subscriptions* (trials without a payment method,
  `missing_payment_method=cancel`, which defaults Stripe checks): <https://docs.stripe.com/billing/subscriptions/trials/free-trials>
- [S6] Stripe, *Manage compliance requirements for trials and promotions* (trial-end reminder emails, 7 days before):
  <https://docs.stripe.com/billing/subscriptions/trials/manage-trial-compliance>
- [S7] Stripe, *Automate customer emails* (Trial ending reminders; Link to a Stripe-hosted page; emails in a sandbox):
  <https://docs.stripe.com/billing/revenue-recovery/customer-emails>
- [S8] Stripe, *Sandboxes* (isolated test environments, each with its own settings and test keys):
  <https://docs.stripe.com/sandboxes>
- [C1] crates.io, *Trusted Publishing*: <https://crates.io/docs/trusted-publishing>, and
  `rust-lang/crates-io-auth-action`: <https://github.com/rust-lang/crates-io-auth-action>
- [C2] RFC 3691, *Trusted Publishing for crates.io*:
  <https://rust-lang.github.io/rfcs/3691-trusted-publishing-cratesio.html>
- [W1] Cloudflare, *Wrangler configuration* (`wrangler.jsonc` recommended for new projects; `triggers.crons`,
  `d1_databases`, `routes` with `custom_domain`, `vars`, `assets`, `build`):
  <https://developers.cloudflare.com/workers/wrangler/configuration/>
- [W2] Cloudflare, *Workers KV limits* (1 write per second per key; 1,000 writes a day on the Free plan):
  <https://developers.cloudflare.com/kv/platform/limits/>
- [W3] Cloudflare, *Custom Domains* (DNS records and certificate created for you; no wildcard or path; not on a host
  with an existing CNAME): <https://developers.cloudflare.com/workers/configuration/routing/custom-domains/>
- [W4] Cloudflare, *Cron Triggers* (UTC; up to 15 minutes to propagate; local testing):
  <https://developers.cloudflare.com/workers/configuration/cron-triggers/>
- [W5] Cloudflare, *D1 limits* and *D1 pricing* (rows written: 100,000 a day Free, 50 million a month Paid):
  <https://developers.cloudflare.com/d1/platform/limits/>, <https://developers.cloudflare.com/d1/platform/pricing/>
- [W6] Statuspage public API used by GitHub (`/api/v2/summary.json`): <https://www.githubstatus.com/api>
- [W7] Cloudflare, *Send emails from Workers* (the `send_email` binding; `EmailMessage` from `cloudflare:email` with a
  raw MIME message; also a newer structured `send({ to, from, subject, text })`):
  <https://developers.cloudflare.com/email-routing/email-workers/send-email-workers/>
- [W8] Cloudflare, *Configure send bindings* (`allowed_sender_addresses`, `destination_address`,
  `allowed_destination_addresses`; without a sending domain, only verified destination addresses, and those sends
  are free): <https://developers.cloudflare.com/email-service/configuration/send-bindings/>
- [W9] Cloudflare, *Email routing rules and addresses* (verifying a destination address):
  <https://developers.cloudflare.com/email-service/configuration/email-routing-addresses/>
- [N1] ntfy, *Publishing* (`POST /<topic>`, `Title`, `Priority` 1–5, `Tags`, `Click`, `Authorization: Bearer`,
  RFC 2047 for non-ASCII headers, 4,096-byte message limit): <https://docs.ntfy.sh/publish/>
- [N2] ntfy, *From your phone* (per-priority notification channels on Android, overriding Do Not Disturb):
  <https://docs.ntfy.sh/subscribe/phone/>
- [N3] ntfy, *Configuration: rate limiting* (per-visitor request bucket and daily message limits):
  <https://docs.ntfy.sh/config/#rate-limiting>
- [N4] ntfy issue #1235, *iOS: Enable critical alerts* (open): <https://github.com/binwiederhier/ntfy/issues/1235>
- [R7] Railway, *Set Up Alerts for Crashes, Restarts, and Failed Deploys* (project webhooks: Failed, Crashed):
  <https://docs.railway.com/guides/alerts-crashes-failed-deploys>
- [R8] Railway Help Station, *No email notification on server crash* (June 2025):
  <https://station.railway.com/questions/no-email-notification-on-server-crash-f352a21b>
- RFC 5322 (message format), RFC 2045 (MIME), RFC 2047 (encoded words), RFC 3834 (`Auto-Submitted`):
  <https://www.rfc-editor.org/rfc/rfc5322>, <https://www.rfc-editor.org/rfc/rfc2045>,
  <https://www.rfc-editor.org/rfc/rfc2047>, <https://www.rfc-editor.org/rfc/rfc3834>
