// In-browser mock of the account API, for `pnpm dev:mock` only. Production builds never include this file
// (see __MOCK_API__ in vite.config.ts; scripts/externalise-inline.js fails the build if it leaks).
//
// Pick a scenario with a query parameter on /account; it is remembered for the browser tab:
//   ?mock=admin          signed in; organisations in every state, acme not set up (default)
//   ?mock=member         the same, as a member of every organisation
//   ?mock=no-orgs        signed in, in no organisations
//   ?mock=signed-out     not signed in
//   ?mock=down           the API cannot be reached
//   ?mock=broken         the API answers 502 (HTML) to everything
//   ?mock=reset          start over (admin)
// The preview (docs/preview.md) is on by default: every organisation is free, billing is off, and the registry name
// needs the terms accepted. Add &preview=0 to any scenario for billing as it will be after general availability
// (e.g. ?mock=trial&preview=0); &preview=1 turns the preview back on. Add &test_mode=1 as well for billing on
// Stripe's test mode, as on dev (the account page's test-mode notice); &test_mode=0 turns it off. All are remembered
// with the scenario.
//   ?mock=terms-pending         acme is over the limit and no admin has accepted the terms: stopped, and the banner
//                               starts the trial with them, as an admin
//   ?mock=terms-pending-member  the same, as a member (told an admin must accept)
//   ?mock=personal      the signed-in user's personal account, reader App installed
//   ?mock=long-name     a live registry with a long name (worldbuilding-dev), for checking wrapping
// In ?mock=admin, stark's verifier workflow is out of date: its next steps offer the current one.
// Billing scenarios, each with the single organisation acme (add &preview=0: in the preview they are all free):
//   ?mock=free           3 members: free, live
//   ?mock=free-again     4 members, with a paid subscription still running (the "you can cancel" note)
//   ?mock=over-limit     12 members, set up, before its trial (Stripe refused it as the registry was created): the
//                        plan step offers the trial again
//   ?mock=trial          mid-trial, no card
//   ?mock=trial-ending   9 days of trial left, no card: the banner
//   ?mock=auto-trial     the trial started by itself (grew past 5): asks an admin for a billing email
//   ?mock=paid           subscribed, card on file
//   ?mock=past-due       a payment failed; Stripe is retrying
//   ?mock=inactive       the trial ended 3 days ago without a card
//   ?mock=returning      subscribed once, setting up again: Subscribe (Checkout, no trial)
//   ?mock=no-billing     12 members, billing not configured on the server
//   ?mock=just-finished  3 members, only the registry name left: saving it makes the registry live
//   ?mock=paused         as just-finished, but new registries are paused on the server: no name can be saved
// Compliance dashboard (the Compliance tab of a live registry; add &tab=compliance to open it directly):
//   ?mock=compliance           142 versions, all verified with provenance, no risks
//   ?mock=compliance-problems  142 versions: problems, manual publishes and every kind of risk
//   ?mock=compliance-empty     a live registry with nothing published yet
// Every other live registry answers with the clean data. The audit log pages 25 entries at a time (?before=).
// Starting the trial asks for a billing email: an address without "@" and a dot after it gets billing::email_invalid.
// The "Set up with your AI agent" prompt: the set-up variant beside the checklist (?mock=admin, acme; or
// ?mock=just-finished), and the crate-repository variant in the ready guide (?mock=free, trial, paid).
// Onboarding: the action links for GitHub steps come back to /account with ?mock_done=<step>, which completes them
// (comma-separated for several, e.g. ?org=acme&mock_done=storage_repo,storage_app). The billing portal comes back
// with ?mock_done=card, which adds a card.

import { monthlyPriceUsd, TERMS_VERSION } from '$lib/site';
import { verifyWorkflow } from '$lib/snippets';
import { CONTACT_EMAIL } from '$lib/trust';
import type {
	AuditEntry,
	CatalogEntry,
	Compliance,
	Onboarding,
	Org,
	Plan,
	Publisher,
	Session,
	Step,
	Tenant
} from '../api';

const SIGNED_IN = ['admin', 'member', 'no-orgs', 'signed-out', 'down', 'broken'] as const;
const BILLING = [
	'free',
	'free-again',
	'over-limit',
	'trial',
	'trial-ending',
	'paid',
	'past-due',
	'inactive',
	'returning',
	'no-billing',
	'just-finished',
	'paused',
	'compliance',
	'compliance-problems',
	'compliance-empty',
	'auto-trial',
	'terms-pending',
	'terms-pending-member',
	'personal',
	'long-name'
] as const;
type Scenario = (typeof SIGNED_IN)[number] | (typeof BILLING)[number];

const GITHUB_STEPS = ['reader_app', 'storage_repo', 'storage_app'];
const LIMIT = 5;
const TRIAL_DAYS = 90;

/** A Stripe subscription; dates are offsets in days from now. */
interface Sub {
	status: 'trialing' | 'active' | 'past_due' | 'canceled';
	trialEnd: number | null;
	periodEnd: number | null;
	card: boolean;
}

/** One organisation as the server would see it. */
interface OrgModel {
	id: number;
	login: string;
	role: 'admin' | 'member';
	members: number;
	done: string[];
	slug: string | null;
	sub: Sub | null;
	/** Had a trial (so POST /trial is refused). */
	trialUsed: boolean;
	/** Stripe configured on the server. */
	billing: boolean;
	/** Checkout finished but Stripe's webhook has not arrived: the subscription appears after a few session reads. */
	pendingCheckout: number | null;
	/** Set on the Stripe customer when the trial starts. */
	billingEmail?: string;
	/** A terms file for the current version exists. Absent in state saved before the terms: accepted. */
	termsAccepted?: boolean;
	/** The signed-in user's own account: always free, and they alone administer it. */
	personal?: boolean;
	/** The storage App is installed but can see this many repositories, not the storage repository alone. */
	storageRepos?: number;
	/** A live registry with nothing published yet. */
	empty?: boolean;
}

interface State {
	scenario: Scenario;
	orgs: OrgModel[];
	appliedSearch?: string;
	/** PREVIEW on the server: billing off, everyone free. Absent in state saved before the preview: on. */
	preview?: boolean;
	/** A Stripe test-mode key on the server, as on dev: shown only with the preview off. Absent: off. */
	stripeTestMode?: boolean;
}

const KEY = 'pc-mock';
const RESERVED = [
	'www',
	'dev',
	'api',
	'app',
	'docs',
	'status',
	'mail',
	'admin',
	'billing',
	'login',
	'static',
	'assets'
];
const INSTALL_URL = 'https://github.com/apps/privatecrates-reader/installations/new';

function model(id: number, login: string, over: Partial<OrgModel> = {}): OrgModel {
	return {
		id,
		login,
		role: 'admin',
		members: 3,
		done: [...GITHUB_STEPS],
		slug: login,
		sub: null,
		trialUsed: false,
		billing: true,
		pendingCheckout: null,
		...over
	};
}

const trialing = (days: number, card = false): Sub => ({
	status: 'trialing',
	trialEnd: days,
	periodEnd: null,
	card
});
const paid = (status: Sub['status'] = 'active'): Sub => ({
	status,
	trialEnd: -60,
	periodEnd: 21,
	card: true
});

function orgsFor(scenario: Scenario): OrgModel[] {
	const acme = (over: Partial<OrgModel>) => [model(100, 'acme', over)];
	switch (scenario) {
		case 'free':
			return acme({ members: 3 });
		case 'free-again':
			return acme({ members: 4, sub: paid(), trialUsed: true });
		case 'over-limit':
			return acme({ members: 12 });
		case 'trial':
			return acme({ members: 12, sub: trialing(52), trialUsed: true });
		case 'trial-ending':
			return acme({ members: 12, sub: trialing(9), trialUsed: true });
		case 'auto-trial':
			// Grew past the limit: the trial started by itself, so Stripe has no address yet.
			return acme({ members: 7, sub: trialing(88), trialUsed: true, billingEmail: '' });
		case 'paid':
			return acme({ members: 12, sub: paid(), trialUsed: true });
		case 'past-due':
			return acme({ members: 12, sub: paid('past_due'), trialUsed: true });
		case 'inactive':
			return acme({
				members: 12,
				sub: { status: 'canceled', trialEnd: -3, periodEnd: -3, card: false },
				trialUsed: true
			});
		case 'returning':
			// Subscribed once, cancelled long ago, and now setting the registry up again.
			return acme({
				members: 12,
				slug: null,
				sub: { status: 'canceled', trialEnd: -300, periodEnd: -200, card: false },
				trialUsed: true
			});
		case 'no-billing':
			return acme({ members: 12, billing: false });
		case 'just-finished':
		case 'paused':
			return acme({ members: 3, slug: null });
		case 'terms-pending':
			return acme({ members: 12, termsAccepted: false });
		case 'terms-pending-member':
			return acme({ members: 12, termsAccepted: false, role: 'member' });
		case 'long-name':
			// A live registry with a long name, for checking how URLs and headings wrap.
			return [model(100, 'worldbuilding-dev', { members: 3 })];
		case 'personal':
			return [model(99, 'alice', { members: 1, personal: true, done: ['reader_app'], slug: null })];
		case 'compliance':
		case 'compliance-problems':
			return acme({ members: 12, sub: paid(), trialUsed: true });
		case 'compliance-empty':
			return acme({ members: 12, sub: paid(), trialUsed: true, empty: true });
		default: {
			// acme is listed only because it has installed the reader App (GitHub user tokens see nothing else).
			const role = scenario === 'member' ? 'member' : 'admin';
			return [
				model(100, 'acme', { role, members: 12, done: ['reader_app'], slug: null }),
				model(101, 'globex', { role: 'member', members: 3 }),
				model(102, 'initech', { role, members: 40, sub: trialing(52), trialUsed: true }),
				model(103, 'hooli', { role, members: 9, sub: trialing(6), trialUsed: true }),
				model(104, 'stark', { role, members: 25, sub: paid(), trialUsed: true }),
				model(105, 'wayne', { role, members: 8, sub: paid('past_due'), trialUsed: true }),
				model(106, 'umbrella', {
					role,
					members: 30,
					sub: { status: 'canceled', trialEnd: -3, periodEnd: -3, card: false },
					trialUsed: true
				}),
				model(107, 'soylent', {
					role,
					members: 6,
					done: ['reader_app', 'storage_repo'],
					slug: null,
					storageRepos: 4
				})
			];
		}
	}
}

function fresh(scenario: Scenario = 'admin'): State {
	return { scenario, orgs: orgsFor(scenario) };
}

function load(): State {
	try {
		const raw = sessionStorage.getItem(KEY);
		if (raw) {
			const state = JSON.parse(raw) as State;
			if (Array.isArray(state.orgs)) return state;
		}
	} catch {
		// Fall through to a fresh state.
	}
	return fresh();
}

function save(state: State) {
	try {
		sessionStorage.setItem(KEY, JSON.stringify(state));
	} catch {
		// Mock state then lasts for this page only.
	}
}

/** Applies ?mock= and ?mock_done= from the current URL. */
function sync(): State {
	let state = load();
	// Apply the query once per URL, so later requests from the same page do not reset what happened since.
	if (state.appliedSearch === location.search) return state;
	const params = new URLSearchParams(location.search);
	const mock = params.get('mock');
	if (mock === 'reset') state = fresh();
	else if (mock && (BILLING as readonly string[]).includes(mock)) state = fresh(mock as Scenario);
	else if (mock && (SIGNED_IN as readonly string[]).includes(mock)) {
		// Switching between the multi-organisation scenarios keeps onboarding progress.
		const multi = state.orgs.length > 1;
		state = multi ? { ...state, scenario: mock as Scenario } : fresh(mock as Scenario);
		const role = mock === 'member' ? 'member' : 'admin';
		for (const o of state.orgs) if (o.login !== 'globex') o.role = role;
	}
	const preview = params.get('preview');
	if (preview !== null) state.preview = preview !== '0' && preview !== 'false';
	const testMode = params.get('test_mode');
	if (testMode !== null) state.stripeTestMode = testMode !== '0' && testMode !== 'false';
	const login = params.get('org') ?? params.get('state') ?? 'acme';
	const target = state.orgs.find((o) => o.login === login) ?? state.orgs[0];
	// Comma-separated, e.g. mock_done=storage_repo,storage_app
	for (const done of (params.get('mock_done') ?? '').split(',').filter(Boolean)) {
		if (!target) break;
		if (done === 'card') {
			if (target.sub) target.sub.card = true;
		} else if (!target.done.includes(done)) target.done.push(done);
	}
	state.appliedSearch = location.search;
	save(state);
	return state;
}

const day = 86_400_000;
const iso = (offsetDays: number | null) =>
	offsetDays === null ? null : new Date(Date.now() + offsetDays * day).toISOString();
const base = 'privatecrates.dev';

const isActive = (sub: Sub | null) =>
	!!sub && (sub.status === 'trialing' || sub.status === 'active' || sub.status === 'past_due');

/** The preview is on unless a scenario turned it off with ?preview=0. */
let previewOn = true;
/** NEW_REGISTRIES_PAUSED on the server: on in the paused scenario alone. */
let pausedOn = false;

function planOf(o: OrgModel): Plan {
	if (previewOn || o.members <= LIMIT) return 'free';
	switch (o.sub?.status) {
		case 'trialing':
			return 'trial';
		case 'active':
			return 'paid';
		case 'past_due':
			return 'past_due';
		default:
			return 'inactive';
	}
}

/** Only the obvious, like the server's check. */
const EMAIL = /^[^\s@]+@[^\s@]+\.[^\s@]+$/;

function trialAvailable(o: OrgModel): boolean {
	return !previewOn && o.billing && o.members > LIMIT && !o.trialUsed && !isActive(o.sub);
}

function tenantOf(o: OrgModel): Tenant | null {
	if (!o.slug) return null;
	return {
		slug: o.slug,
		registry_url: `https://${o.slug}.${base}`,
		// No subscriptions are loaded during the preview.
		status: previewOn ? null : (o.sub?.status ?? null),
		trial_ends_at: iso(o.sub?.trialEnd ?? null),
		current_period_end: iso(o.sub?.periodEnd ?? null)
	};
}

function toOrg(o: OrgModel): Org {
	return {
		id: o.id,
		login: o.login,
		avatar_url: `https://avatars.example.invalid/${o.login}`,
		role: o.role,
		members: o.members,
		free_member_limit: LIMIT,
		plan: planOf(o),
		monthly_price_usd: o.personal ? 0 : monthlyPriceUsd(o.members),
		trial_ends_at: iso(o.sub?.trialEnd ?? null),
		has_payment_method: o.sub?.card ?? false,
		billing_email_missing: !previewOn && !!o.sub && o.billingEmail === '',
		terms_accepted: o.termsAccepted ?? true,
		personal: o.personal ?? false,
		current_period_end: iso(o.sub?.periodEnd ?? null),
		trial_available: trialAvailable(o),
		tenant: tenantOf(o)
	};
}

function termsOf() {
	return { version: TERMS_VERSION, url: `${location.origin}/legal/terms` };
}

function session(state: State): Session {
	const preview = {
		preview: previewOn,
		// Without Stripe (no-billing) or in the preview, the server has no Stripe to be in test mode.
		stripe_test_mode: !previewOn && state.scenario !== 'no-billing' && (state.stripeTestMode ?? false),
		terms: termsOf()
	};
	if (state.scenario === 'signed-out') return { user: null, orgs: [], ...preview };
	const user = { login: 'alice', avatar_url: 'https://avatars.example.invalid/alice', name: 'Alice Moreau' };
	if (state.scenario === 'no-orgs') return { user, orgs: [], install_url: INSTALL_URL, ...preview };
	// Pretend Stripe's webhook takes a moment: the subscription appears on the second session read after checkout.
	for (const o of state.orgs) {
		if (o.pendingCheckout === null) continue;
		o.pendingCheckout += 1;
		if (o.pendingCheckout >= 2) {
			o.sub = { status: 'active', trialEnd: o.sub?.trialEnd ?? null, periodEnd: 30, card: true };
			o.pendingCheckout = null;
		}
	}
	save(state);
	return { user, orgs: state.orgs.map(toOrg), install_url: INSTALL_URL, ...preview };
}

function planStep(o: OrgModel, status: (done: boolean) => Step['status']): Step {
	if (o.personal) return { id: 'plan', status: 'done', detail: 'Personal accounts are always free.' };
	if (previewOn) return { id: 'plan', status: 'done', detail: 'Free during the preview.' };
	const plan = planOf(o);
	if (plan === 'free') return { id: 'plan', status: 'done' };
	if (!o.billing)
		return {
			id: 'plan',
			status: 'done',
			detail: 'Billing is not configured on this server, so the registry works without a plan.'
		};
	if (isActive(o.sub)) return { id: 'plan', status: 'done' };
	if (trialAvailable(o))
		return {
			id: 'plan',
			status: status(false),
			detail: `${o.members} members: start your 3-month free trial, no card needed.`
		};
	return {
		id: 'plan',
		status: status(false),
		detail: `${o.login} has had its free trial. Subscribe to use the registry: $${monthlyPriceUsd(o.members ?? 0)} a month, card required.`
	};
}

function onboarding(o: OrgModel): Onboarding {
	const member = o.role !== 'admin';
	const appsInstalled = o.done.includes('reader_app') && o.done.includes('storage_app');
	const ask = member ? { detail: `Ask an admin of ${o.login} to complete this step.` } : {};
	const status = (done: boolean, needsApps = false): Step['status'] =>
		done ? 'done' : member || (needsApps && !appsInstalled) ? 'blocked' : 'todo';
	// As GitHub sends an admin back from an App install: the organisation as `state`, and `setup_action`.
	const back = (id: string) =>
		`/account?${new URLSearchParams({ state: o.login, setup_action: 'install', mock_done: id })}`;
	const gh = (id: string, extra: Partial<Step> = {}): Step => ({
		id,
		status: status(o.done.includes(id)),
		action_url: back(id),
		...extra,
		...ask
	});
	const plan = planStep(o, (d) => status(d));
	const published = o.slug !== null && !o.empty;
	return {
		org: { id: o.id, login: o.login },
		new_registries_paused: pausedOn && o.slug === null,
		personal: o.personal ?? false,
		steps: [
			gh('reader_app'),
			gh('storage_repo', {
				detail: `Create a private repository, e.g. ${o.login}/crates-store.`
			}),
			gh(
				'storage_app',
				o.storageRepos === undefined
					? {}
					: {
							warning: `The storage App can see ${o.storageRepos} repositories. It has write access, so it must see the storage repository alone.`,
							// As the server sends it: the installation's settings, not the mock's way back.
							action_url: `https://github.com/organizations/${o.login}/settings/installations/${o.id}`,
							detail: `Open the installation's settings, choose Repository access → Only select repositories, and select only ${o.login}/crates-store.`
						}
			),
			{
				id: 'settings',
				status: status(o.slug !== null, true),
				detail: member
					? ask.detail
					: appsInstalled
						? 'Choose your registry name.'
						: 'Install both Apps first: the storage App writes privatecrates.toml.'
			},
			member && plan.status !== 'done' ? { ...plan, ...ask } : plan,
			// As the server sends it, last, as it is asked before the first publish: unchecked until the registry has
			// crates, which the mock's has once configured unless `empty`. It asks nothing of a member, so it is never
			// blocked.
			{
				id: 'immutable_releases',
				status: published ? 'done' : 'unchecked',
				...(published
					? {}
					: {
							detail: `Before your first publish, turn on immutable releases in ${o.login}/crates-store's Settings → General → Releases, so published versions can never change. PrivateCrates can't read this setting, so this step is ticked after your first successful publish; until then, a publish with it off is refused and no version is published.`
						}),
				action_url: `https://github.com/${o.login}/crates-store/settings`
			}
		],
		suggested_slug: o.login,
		installations: member
			? null
			: {
					reader: o.done.includes('reader_app')
						? {
								selection: 'all',
								repositories: [],
								total: 12,
								configure_url: `https://github.com/organizations/${o.login}/settings/installations/${o.id + 1}`,
								flag: null
							}
						: null,
					storage: o.done.includes('storage_app')
						? {
								selection: 'selected',
								repositories: [`${o.login}/crates-store`],
								total: o.storageRepos ?? 1,
								configure_url: `https://github.com/organizations/${o.login}/settings/installations/${o.id}`,
								flag: o.storageRepos === undefined ? null : 'several_repositories'
							}
						: null
				},
		storage_repository:
			member || !o.done.includes('storage_app')
				? null
				: {
						full_name: `${o.login}/crates-store`,
						holds_crates: published,
						settings_url: `https://github.com/${o.login}/crates-store/settings`
					},
		verifier: o.slug
			? {
					installed: o.login !== 'acme',
					// stark's workflow installs a different verifier than the current one.
					outdated:
						o.login === 'stark'
							? {
									path: '.github/workflows/verify.yml',
									edit_url: `https://github.com/${o.login}/crates-store/edit/main/.github/workflows/verify.yml`
								}
							: null,
					published,
					repository: `${o.login}/crates-store`,
					path: '.github/workflows/privatecrates-verify.yml',
					add_url: `https://github.com/${o.login}/crates-store/new/main?filename=.github/workflows/privatecrates-verify.yml&value=${encodeURIComponent(verifyWorkflow(`https://${o.slug}.privatecrates.dev`))}`,
					workflow: verifyWorkflow(`https://${o.slug}.privatecrates.dev`)
				}
			: null
	};
}

function json(body: unknown, status = 200): Response {
	return new Response(JSON.stringify(body), { status, headers: { 'Content-Type': 'application/json' } });
}

function error(status: number, detail: string, code: string): Response {
	return json({ errors: [{ detail, code }] }, status);
}

const catalog: CatalogEntry[] = [
	['auth::token_required', 'this registry needs a token; see {login_url}', 401],
	[
		'auth::token_rejected',
		'GitHub rejected the token; it may have expired. Run `cargo login` for this registry',
		401
	],
	[
		'auth::registry_token_invalid',
		'the registry token is invalid or has expired; exchange a new GitHub Actions OIDC token for one at /api/v1/oidc/exchange',
		401
	],
	[
		'auth::oidc_token_invalid',
		'the OIDC token is invalid: {reason}; request a new token in the job, with the registry’s URL as its audience',
		401
	],
	['auth::sso_required', 'the token is not authorised for SAML single sign-on; authorise it at {url}', 403],
	[
		'auth::no_access',
		'you do not have access to any repository in the GitHub organisation that uses this registry, or there is no registry by this name; check the registry’s name, and ask an administrator of the organisation for access to a repository in it',
		403
	],
	[
		'auth::push_required',
		'{action} needs push access to {repository}; ask an administrator of {repository} for Write access',
		403
	],
	[
		'billing::subscription_inactive',
		'the {org} registry has stopped: the organisation has more members than PrivateCrates’ free limit, and its trial or subscription has ended, was cancelled or went unpaid. An organisation admin can subscribe at {account_url}',
		402
	],
	[
		'billing::trial_not_started',
		'the {org} registry has stopped: the organisation has more members than PrivateCrates’ free limit, and its free trial has not started. An organisation admin can start it, with no card, at {account_url}',
		402
	],
	['publish::ci_only', '{name} is published from CI only, so every version has verifiable provenance', 403],
	[
		'publish::workflow_not_allowed',
		'the workflow {workflow} is not allowed to publish {name}; allowed: {allowed}. Publish from one of those, or ask an administrator to add it in {owners_file} in the storage repository',
		403
	],
	[
		'publish::environment_required',
		'{name} can only be published from a job in the `{environment}` GitHub environment; add `environment: {environment}` to the publishing job',
		403
	],
	[
		'publish::ref_not_allowed',
		'{name} cannot be published from {git_ref}: {owners_file} allows only {allowed}; publish from one of those refs, or ask an administrator to change publish_refs',
		403
	],
	['publish::version_exists', '{name} {version} already exists; versions are immutable', 409],
	['publish::name_on_crates_io', '{name} also exists on crates.io', 409],
	[
		'publish::crate_too_large',
		'the .crate file is {size} bytes; the limit is {limit}. Trim the package with `package.include` or `package.exclude` in Cargo.toml; `cargo package --list` shows what goes in',
		413
	],
	[
		'publish::immutable_releases_disabled',
		'immutable releases are not enabled on {repository}, so published crates could be altered. An organisation administrator must enable them (repository Settings → General → Releases), then publish again; no version was published',
		424
	],
	[
		'billing::email_invalid',
		'starting the trial needs a valid billing email, so that the reminder before the trial ends reaches someone; send one as `billing_email`, such as billing@example.com',
		400
	],
	['registry::not_found', 'not found; check the name, and that you have access to it', 404],
	[
		'account::terms_not_accepted',
		'creating a registry needs an organisation admin to accept the PrivateCrates terms; read them at {terms_url}, then send `accept_terms` with the current version, {version}',
		400
	],
	['billing::preview', 'PrivateCrates is free during the preview', 409],
	['github::rate_limited', 'GitHub’s rate limit was reached; please try again in a few minutes', 503]
].map(([code, message, http_status]) => ({ code, message, http_status }) as CatalogEntry);

// ---------------------------------------------------------------------------------------------------------------
// Compliance

const AUDIT_PAGE = 25;
const HOUR = 3_600_000;

function publishersFor(org: string, problems: boolean): Publisher[] {
	const p = (
		crate: string,
		repo: string,
		workflows: string[],
		environment: string | null,
		manual = false
	): Publisher => ({ crate, repository: `${org}/${repo}`, workflows, environment, manual_publish: manual });
	return [
		p('story_engine', 'story-engine', ['release.yml'], 'crates'),
		p('story_macros', 'story-engine', ['release.yml'], 'crates'),
		p('ledger_core', 'ledger', ['publish.yml'], 'crates'),
		p('http_retry', 'platform', ['publish.yml', 'hotfix.yml'], null),
		p('serde_utils', 'platform', ['publish.yml'], null),
		p('tools', 'dev-tools', ['publish.yml'], null, problems)
	];
}

/** The whole audit log, newest first: one publish per version, plus the odd yank and owners change. */
function auditFor(org: string, publishers: Publisher[], versions: number, problems: boolean): AuditEntry[] {
	// A fixed clock, so pages stay stable while the mock is open.
	const start = Date.UTC(2026, 8, 27, 14, 20, 1);
	const entries: AuditEntry[] = [];
	const counters: Record<string, number> = {};
	let t = start;
	for (let i = 0; i < versions; i++) {
		const pub = publishers[i % publishers.length];
		const n = (counters[pub.crate] = (counters[pub.crate] ?? 0) + 1);
		const version = `0.${Math.floor((200 - n) / 10)}.${(200 - n) % 10}`;
		const manual = problems && pub.manual_publish && n <= 3;
		const workflow = pub.workflows[0];
		entries.push({
			at: new Date(t).toISOString(),
			action: 'publish',
			crate: pub.crate,
			version,
			by: manual
				? 'alice (manual publish)'
				: `workflow ${pub.repository}/.github/workflows/${workflow}@refs/tags/v${version} (run ${900 - i})`,
			provenance: !manual && !(problems && pub.crate === 'http_retry' && n === 1),
			commit: ((i * 2654435761) >>> 0).toString(16).padStart(8, '0').slice(0, 7)
		});
		t -= 7 * HOUR + (i % 5) * 1_380_000;
		if (i % 23 === 11) {
			entries.push({
				at: new Date(t).toISOString(),
				action: 'yank',
				crate: pub.crate,
				version,
				by: 'alice',
				commit: ((i * 40503) >>> 0).toString(16).padStart(7, '0').slice(0, 7)
			});
			t -= 3 * HOUR;
		}
		if (i % 31 === 30) {
			entries.push({
				at: new Date(t).toISOString(),
				action: 'owners',
				crate: pub.crate,
				by: 'bob (commit to owners/)',
				commit: ((i * 69069) >>> 0).toString(16).padStart(7, '0').slice(0, 7)
			});
			t -= 5 * HOUR;
		}
	}
	if (versions > 0)
		entries.push({
			at: new Date(t - 24 * HOUR).toISOString(),
			action: 'settings',
			by: `privatecrates-storage[bot], set up by alice (registry ${org})`,
			commit: 'a1b2c3d'
		});
	return entries;
}

function compliance(o: OrgModel, scenario: Scenario, before: string | null): Compliance {
	const kind =
		scenario === 'compliance-problems' ? 'problems' : scenario === 'compliance-empty' ? 'empty' : 'clean';
	const problems = kind === 'problems';
	const versions = kind === 'empty' ? 0 : 142;
	const publishers = kind === 'empty' ? [] : publishersFor(o.login, problems);
	const all = auditFor(o.login, publishers, versions, problems);
	const older = before ? all.filter((e) => e.at < before) : all;
	return {
		org: { id: o.id, login: o.login },
		generated_at: new Date(Date.now() - 4 * 60_000).toISOString(),
		integrity: problems
			? {
					versions,
					immutable: 141,
					digest_matches: 142,
					provenance: 138,
					manual: 3,
					problems: [
						{
							severity: 'error',
							subject: 'ledger_core@0.18.4',
							message:
								'the release is not immutable: immutable releases were off in the storage repository when it was published'
						},
						{
							severity: 'warning',
							subject: 'http_retry@0.19.9',
							message:
								'no provenance, and http_retry does not allow manual publishing: the provenance file is missing from the release'
						}
					]
				}
			: {
					versions,
					immutable: versions,
					digest_matches: versions,
					provenance: versions,
					manual: 0,
					problems: []
				},
		publishers,
		risks: problems
			? [
					{ code: 'name_clash', crate: 'serde_utils', detail: 'a crate with this name exists on crates.io' },
					{ code: 'manual_publish_allowed', crate: 'tools' },
					{ code: 'missing_provenance', crate: 'http_retry', detail: '1 version without provenance' },
					{ code: 'no_verify_workflow' }
				]
			: kind === 'empty'
				? [{ code: 'no_verify_workflow' }]
				: [],
		audit: older.slice(0, AUDIT_PAGE)
	};
}

function delay<T>(value: T, ms = 350): Promise<T> {
	return new Promise((resolve) => setTimeout(() => resolve(value), ms));
}

export const mockFetch: typeof fetch = async (input, init) => {
	const state = sync();
	previewOn = state.preview ?? true;
	pausedOn = state.scenario === 'paused';
	const url = new URL(
		typeof input === 'string' ? input : input instanceof URL ? input.href : input.url,
		location.href
	);
	const method = (init?.method ?? 'GET').toUpperCase();
	const path = url.pathname;

	if (state.scenario === 'down') {
		await delay(null, 600);
		throw new TypeError('Failed to fetch');
	}
	if (state.scenario === 'broken' && path !== '/api/errors') {
		return delay(
			new Response('<h1>Bad gateway</h1>', { status: 502, headers: { 'Content-Type': 'text/html' } })
		);
	}
	if (method === 'POST' && init?.headers && !JSON.stringify(init.headers).includes('application/json')) {
		return delay(error(403, 'POST requests must send Content-Type: application/json.', 'session::csrf'));
	}

	if (path === '/api/errors') return delay(json(catalog));
	if ((path === '/auth/logout' || path === '/auth/logout-everywhere') && method === 'POST') {
		state.scenario = 'signed-out';
		save(state);
		return delay(new Response(null, { status: 204 }));
	}
	if (path === '/api/session') return delay(json(session(state)));

	const m = path.match(
		/^\/api\/orgs\/([^/]+)\/(onboarding|settings|terms|trial|checkout|portal|compliance|billing-email)$/
	);
	if (!m) return delay(error(404, 'not found', 'registry::not_found'));
	if (state.scenario === 'signed-out') return delay(error(401, 'Sign in to continue.', 'session::required'));
	const [, login, action] = m;
	if (state.scenario === 'no-orgs') return delay(error(401, 'Sign in to continue.', 'session::required'));
	const o = state.orgs.find((x) => x.login === login);
	if (!o) return delay(error(404, `You are not a member of ${login}.`, 'account::org_not_found'));

	if (action === 'onboarding' && method === 'GET') return delay(json(onboarding(o)));
	if (action === 'compliance' && method === 'GET') {
		if (!o.slug) return delay(error(404, `${login} has no registry yet.`, 'registry::not_found'));
		return delay(json(compliance(o, state.scenario, url.searchParams.get('before'))), 500);
	}
	if (method !== 'POST') return delay(error(405, 'method not allowed', 'registry::method'));
	if (o.role !== 'admin')
		return delay(error(403, `Only admins of ${login} can do this.`, 'account::admin_required'));

	const emailRefused = (email: string) =>
		delay(
			error(
				400,
				email
					? `${email} is not a valid email address. Stripe sends the trial reminder and invoices there.`
					: 'Enter a billing email address: Stripe sends the trial reminder and invoices there.',
				'billing::email_invalid'
			)
		);
	const termsRefused = () =>
		delay(
			error(
				400,
				`An admin must accept the PrivateCrates terms (${TERMS_VERSION}) on behalf of ${login}: ${termsOf().url}`,
				'account::terms_not_accepted'
			)
		);
	if (action === 'terms') {
		const body = JSON.parse(String(init?.body ?? '{}')) as { accept_terms?: string; billing_email?: string };
		if (body.accept_terms !== TERMS_VERSION) return termsRefused();
		const email = body.billing_email?.trim();
		if (email !== undefined && !EMAIL.test(email)) return emailRefused(email);
		if (!o.slug) return delay(error(404, `${login} has no registry yet.`, 'registry::not_found'));
		o.termsAccepted = true;
		// Billing waits for the terms, so accepting them starts the trial, as the server does.
		if (trialAvailable(o)) {
			o.sub = trialing(TRIAL_DAYS);
			o.trialUsed = true;
			o.billingEmail = email ?? '';
		}
		save(state);
		return delay(json(onboarding(o)), 600);
	}
	if (previewOn && ['trial', 'checkout', 'portal', 'billing-email'].includes(action))
		return delay(error(409, 'PrivateCrates is free during the preview.', 'billing::preview'));
	if (o.termsAccepted === false && ['trial', 'checkout', 'portal'].includes(action))
		return delay(
			error(
				409,
				`An admin must accept the PrivateCrates terms, version ${TERMS_VERSION}, at ${termsOf().url}, before billing: accept them at ${location.origin}/account?org=${login}`,
				'billing::terms_required'
			)
		);

	if (action === 'settings') {
		const body = JSON.parse(String(init?.body ?? '{}')) as {
			slug?: string;
			accept_terms?: string;
			billing_email?: string;
		};
		const slug = (body.slug ?? '').trim();
		if (pausedOn && o.slug === null)
			return delay(
				error(
					403,
					`new registries are paused for now; existing registries are unaffected. Write to ${CONTACT_EMAIL} to be told when they open`,
					'account::new_registries_paused'
				)
			);
		if (!o.done.includes('storage_app'))
			return delay(
				error(
					409,
					'Install the storage App on your storage repository first.',
					'account::storage_app_missing'
				)
			);
		if (!/^[a-z0-9](?:[a-z0-9-]{1,30}[a-z0-9])$/.test(slug))
			return delay(
				error(
					422,
					'Use 3 to 32 lowercase letters, digits or hyphens, starting and ending with a letter or digit.',
					'account::slug_invalid'
				)
			);
		if (RESERVED.includes(slug))
			return delay(error(422, `${slug} is reserved. Choose another name.`, 'account::slug_reserved'));
		if (body.accept_terms !== TERMS_VERSION) return termsRefused();
		const email = body.billing_email?.trim();
		if (email !== undefined && !EMAIL.test(email)) return emailRefused(email);
		o.slug = slug;
		o.termsAccepted = true;
		// A billing email starts the trial with the registry, as the server does.
		if (email !== undefined && trialAvailable(o)) {
			o.sub = trialing(TRIAL_DAYS);
			o.trialUsed = true;
			o.billingEmail = email;
		}
		save(state);
		return delay(json(onboarding(o)), 700);
	}
	if (action === 'billing-email') {
		const body = JSON.parse(String(init?.body ?? '{}')) as { billing_email?: string };
		const email = (body.billing_email ?? '').trim();
		if (!EMAIL.test(email)) return emailRefused(email);
		if (!o.sub) return delay(error(409, `${login} has no subscription yet.`, 'billing::no_subscription'));
		o.billingEmail = email;
		save(state);
		return delay(json(onboarding(o)), 500);
	}
	if (action === 'trial') {
		const body = JSON.parse(String(init?.body ?? '{}')) as { billing_email?: string };
		const email = (body.billing_email ?? '').trim();
		if (!EMAIL.test(email)) return emailRefused(email);
		if (o.members <= LIMIT)
			return delay(
				error(409, `${login} has ${o.members} members, so it is on the free plan.`, 'billing::free_plan')
			);
		if (isActive(o.sub))
			return delay(error(409, `${login} already has a subscription.`, 'billing::already_subscribed'));
		if (o.trialUsed)
			return delay(error(409, `${login} has already had its free trial.`, 'billing::trial_used'));
		if (!o.billing)
			return delay(error(503, 'Billing is not configured on this server.', 'billing::not_configured'));
		o.sub = trialing(TRIAL_DAYS);
		o.trialUsed = true;
		o.billingEmail = email;
		save(state);
		return delay(json(onboarding(o)), 700);
	}
	if (action === 'checkout') {
		if (isActive(o.sub))
			return delay(error(409, `${login} already has a subscription.`, 'billing::already_subscribed'));
		o.pendingCheckout = 0;
		save(state);
		return delay(json({ url: `/account?org=${login}&checkout=success` }), 700);
	}
	if (action === 'portal') {
		if (!o.sub && !o.trialUsed)
			return delay(error(409, `${login} has no billing account.`, 'billing::no_customer'));
		return delay(json({ url: `/account?org=${login}&mock_done=card` }), 500);
	}
	return delay(error(404, 'not found', 'registry::not_found'));
};
