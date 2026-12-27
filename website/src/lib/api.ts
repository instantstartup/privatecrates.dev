// Client for the account API described in docs/website-api.md. Same origin, cookie session.

import { monthlyPriceUsd } from './site';

export type TenantStatus = 'trialing' | 'active' | 'past_due' | 'canceled' | 'unpaid' | 'incomplete' | string;

export interface Tenant {
	slug: string;
	registry_url: string;
	/** null when the registry is configured but has no subscription (yet, or any more). */
	status: TenantStatus | null;
	trial_ends_at: string | null;
	current_period_end: string | null;
	/** The tighter of the organisation's two GitHub App allowances, as of our latest call; null before one. */
	github_allowance?: GitHubAllowance | null;
}

/** An hourly GitHub API allowance: each organisation has its own, and builds and publishes use it. */
export interface GitHubAllowance {
	remaining: number;
	limit: number;
	resets_at: string;
	/** Under a fifth left: the account page and `cargo publish` warn. */
	running_low: boolean;
}

/**
 * The organisation's plan (docs/website-api.md, billing model): `free` at or under the member limit; `inactive` when
 * over it with a subscription that ended or never started.
 */
export type Plan = 'free' | 'trial' | 'paid' | 'past_due' | 'inactive';

export interface Org {
	id: number;
	login: string;
	avatar_url: string;
	role: 'admin' | 'member';
	/** Active members, not counting outside collaborators; null when not known yet. */
	members?: number | null;
	free_member_limit?: number;
	/** Absent only from servers older than the free plan; see planOf(). */
	plan?: Plan;
	trial_ends_at?: string | null;
	has_payment_method?: boolean;
	current_period_end?: string | null;
	/** What the organisation pays, or would pay, per month at its member count: 0 when free. See priceOf(). */
	monthly_price_usd?: number;
	/** The trial is a 14-day grace period: the organisation grew past the free limit again after an earlier one ended. */
	grace_period?: boolean;
	/**
	 * Whether the organisation can start its trial (over the limit, never had a trial, billing configured). POST
	 * /trial also needs the terms (`terms_accepted`); while they wait, accepting them with POST /terms starts it.
	 */
	trial_available?: boolean;
	/** A trial started by itself (the organisation grew past the free limit) and Stripe has no address to remind. */
	billing_email_missing?: boolean;
	/**
	 * Whether the organisation has accepted the current terms (recorded in PrivateCrates' own database, not the storage
	 * repository, so the evidence survives the customer revoking access).
	 * Absent from servers older than the terms: then nothing is asked.
	 */
	terms_accepted?: boolean;
	/** The user's own GitHub account rather than an organisation: they alone administer it, and it is always free. */
	personal?: boolean;
	tenant: Tenant | null;
}

/** The terms an admin accepts before a registry is created (docs/preview.md §2). */
export interface Terms {
	/** e.g. `2026-12-24`: sent back as `accept_terms`. */
	version: string;
	url: string;
}

export interface User {
	login: string;
	avatar_url: string;
	name: string | null;
}

export interface Session {
	user: User | null;
	/**
	 * Organisations the user belongs to that have installed the reader App (a GitHub App user token sees
	 * only those).
	 */
	orgs: Org[];
	/** Installs the reader App on another organisation; GitHub then returns the user to /account. */
	install_url?: string;
	/** The preview: billing is off and every organisation is free. Absent (false) once billing is on. */
	preview?: boolean;
	/** Billing is on with a Stripe test-mode key: no real money is taken. Absent (false) from older servers. */
	stripe_test_mode?: boolean;
	/** The current terms; absent from servers older than the terms. */
	terms?: Terms;
}

/** `unchecked`: PrivateCrates cannot check the step, so the admin does it without being told; it holds nothing back. */
export type StepStatus = 'done' | 'todo' | 'blocked' | 'unchecked';

export interface Step {
	id: 'reader_app' | 'storage_repo' | 'immutable_releases' | 'storage_app' | 'settings' | 'plan' | string;
	status: StepStatus;
	action_url?: string;
	/** Something set up wrongly that the admin must change, shown prominently above the detail. */
	warning?: string;
	detail?: string;
}

export interface Onboarding {
	org: { id: number; login: string };
	/** A personal account rather than an organisation. */
	personal?: boolean;
	steps: Step[];
	/** New registries are paused on the server, and this organisation has none: the settings step can't be done. */
	new_registries_paused: boolean;
	/** The current terms and whether this organisation has accepted them. */
	terms?: { version: string; url: string; accepted: boolean };
	suggested_slug?: string;
	/** Once the registry exists: the recommended verifier workflow, and where an admin adds it. */
	verifier?: Verifier | null;
	/** What each App's installation can reach, for admins; `null` for members. */
	installations?: Installations | null;
	/** The storage repository and whether it can still change, for admins; `null` for members or when none is known. */
	storage_repository?: StorageRepository | null;
}

export interface StorageRepository {
	/** owner/name */
	full_name: string;
	/** It holds the registry's crates, so it can't change; renaming it on GitHub keeps serving. */
	holds_crates: boolean;
	/** GitHub's settings page of the repository, where it is renamed. */
	settings_url: string;
}

/** Why the storage App's installation is not the storage repository alone. */
export type StorageFlag = 'all_repositories' | 'no_repository' | 'several_repositories' | 'code_repository';

export interface AppInstallation {
	selection: 'all' | 'selected';
	/** The first 100 selected repositories, owner/name; empty on all repositories. */
	repositories: string[];
	/** How many repositories it can reach in all. */
	total: number;
	/** GitHub's page for changing the installation. */
	configure_url: string;
	/** Always `null` for the reader App. */
	flag: StorageFlag | null;
}

/** An installation whose repositories GitHub could not list. */
export interface UnlistedInstallation {
	error: string;
	configure_url: string;
}

/** Each App's installation, `null` where it is not installed. */
export interface Installations {
	reader: AppInstallation | UnlistedInstallation | null;
	storage: AppInstallation | UnlistedInstallation | null;
}

export interface Verifier {
	installed: boolean;
	/** The registry holds at least one published crate: the website offers the verifier from then on. */
	published: boolean;
	/** The storage repository, owner/name. */
	repository: string;
	path: string;
	/** GitHub's new-file page in the storage repository, filled in with the workflow. */
	add_url: string;
	/**
	 * Installed, but no workflow installs the current verifier release: `workflow` should replace the file at
	 * `path`, which `edit_url` opens on GitHub. `null` otherwise.
	 */
	outdated: { path: string; edit_url: string } | null;
	workflow: string;
}

/**
 * One integrity failure the server's checks found (the verifier's checks, run server-side). The plan leaves its
 * shape open, so this accepts the verifier's finding (`severity`, `subject`, `message`) as well as a coded form.
 */
export interface ComplianceProblem {
	severity?: 'error' | 'warning' | 'info' | string;
	/** What it is about, e.g. `story_engine@0.2.0`. */
	subject?: string;
	message?: string;
	code?: string;
	crate?: string;
	version?: string;
	detail?: string;
}

export interface Integrity {
	versions: number;
	/** Versions whose release exists and is immutable. */
	immutable: number;
	/** Versions whose .crate digest on GitHub matches the index `cksum`. */
	digest_matches: number;
	/** Versions with valid GitHub-signed provenance. */
	provenance: number;
	/** Versions published manually (crates that allow it): no provenance, listed for review. */
	manual: number;
	problems: ComplianceProblem[];
}

/** Who may publish a crate, from its owners file. */
export interface Publisher {
	crate: string;
	/** `owner/name` on GitHub. */
	repository: string;
	workflows: string[];
	environment: string | null;
	manual_publish: boolean;
}

export type RiskCode =
	| 'name_clash'
	| 'name_clash_unchecked'
	| 'manual_publish_allowed'
	| 'missing_provenance'
	| 'no_verify_workflow'
	| 'verify_workflow_outdated';

export interface Risk {
	code: RiskCode | string;
	crate?: string;
	/** A repository's own setting in privatecrates.toml. */
	repository?: string;
	detail?: string;
}

export interface AuditEntry {
	at: string;
	/** publish, yank, unyank, owners, settings, … */
	action: string;
	crate?: string;
	version?: string;
	by: string;
	provenance?: boolean;
	commit?: string;
}

/** GET /api/orgs/{org}/compliance (docs/trust-and-status.md §4). */
export interface Compliance {
	org: { id: number; login: string };
	generated_at: string;
	integrity: Integrity;
	publishers: Publisher[];
	risks: Risk[];
	/** Newest first; one page. */
	audit: AuditEntry[];
	/**
	 * The `?before=` value for the next (older) page, when the server sends one; null when there are no older
	 * entries. Without it, the page passes the oldest entry's `at`.
	 */
	audit_next_before?: string | null;
}

export interface CatalogEntry {
	code: string;
	message: string;
	http_status: number;
}

export interface ApiErrorItem {
	detail: string;
	code?: string;
}

/** An error from the API (or from reaching it), with the server's messages when it sent any. */
export class ApiError extends Error {
	constructor(
		/** HTTP status, or 0 when the server could not be reached. */
		readonly status: number,
		readonly errors: ApiErrorItem[]
	) {
		super(errors.map((e) => e.detail).join(' '));
	}
}

/** What a failed call threw, as an ApiError: one already is, anything else becomes a status-0 error with its text. */
export function toApiError(e: unknown): ApiError {
	return e instanceof ApiError ? e : new ApiError(0, [{ detail: String(e) }]);
}

type Fetch = typeof fetch;

let transport: Promise<Fetch> | undefined;

function getTransport(): Promise<Fetch> {
	if (!transport) {
		transport = __MOCK_API__
			? import('./mock/api').then((m) => m.mockFetch)
			: Promise.resolve((input, init) => fetch(input, init));
	}
	return transport;
}

async function request<T>(method: 'GET' | 'POST', path: string, body?: unknown): Promise<T> {
	const doFetch = await getTransport();
	let res: Response;
	try {
		res = await doFetch(path, {
			method,
			credentials: 'include',
			headers:
				method === 'POST'
					? { 'Content-Type': 'application/json', Accept: 'application/json' }
					: { Accept: 'application/json' },
			body: method === 'POST' ? JSON.stringify(body ?? {}) : undefined
		});
	} catch {
		throw new ApiError(0, [
			{ detail: 'Could not reach PrivateCrates. Check your connection and try again.' }
		]);
	}
	if (res.status === 204) return undefined as T;
	let json: unknown = null;
	try {
		json = await res.json();
	} catch {
		// Not JSON: handled below.
	}
	if (!res.ok) {
		const errors = (json as { errors?: ApiErrorItem[] } | null)?.errors;
		throw new ApiError(
			res.status,
			Array.isArray(errors) && errors.length
				? errors
				: [
						{
							detail: `PrivateCrates answered with an unexpected error (HTTP ${res.status}). Try again in a moment.`
						}
					]
		);
	}
	if (json === null) {
		throw new ApiError(res.status, [
			{ detail: 'PrivateCrates sent a response this page could not read. Try again in a moment.' }
		]);
	}
	return json as T;
}

const org = (login: string) => `/api/orgs/${encodeURIComponent(login)}`;

export const api = {
	session: () => request<Session>('GET', '/api/session'),
	onboarding: (login: string) => request<Onboarding>('GET', `${org(login)}/onboarding`),
	/**
	 * Creates the registry: its name, and whether developers may publish from their own machines
	 * (`allow_manual_publish` in privatecrates.toml). `acceptTerms` is the current terms version, which an admin
	 * accepted on behalf of the organisation; the server refuses without it (`account::terms_not_accepted`).
	 * `billingEmail` starts the no-card free trial with them, when one is available, for Stripe's reminder; the
	 * registry is created whatever the trial does, and the plan step says whether it started.
	 */
	saveSettings: (
		login: string,
		slug: string,
		acceptTerms?: string,
		allowManualPublish = false,
		billingEmail?: string
	) =>
		request<Onboarding>('POST', `${org(login)}/settings`, {
			slug,
			allow_manual_publish: allowManualPublish,
			...(acceptTerms ? { accept_terms: acceptTerms } : {}),
			...(billingEmail ? { billing_email: billingEmail } : {})
		}),
	/**
	 * Accepts the current terms for an existing registry (admin only); returns nothing the page needs. Billing waits
	 * for them, so accepting them starts a trial that is available, with `billingEmail` for Stripe's reminder.
	 */
	acceptTerms: (login: string, version: string, billingEmail?: string) =>
		request<unknown>('POST', `${org(login)}/terms`, {
			accept_terms: version,
			...(billingEmail ? { billing_email: billingEmail } : {})
		}),
	/**
	 * Starts the no-card free trial; returns the onboarding document. Stripe sends the trial-ending reminder and
	 * invoices to the billing email.
	 */
	trial: (login: string, billingEmail: string) =>
		request<Onboarding>('POST', `${org(login)}/trial`, { billing_email: billingEmail }),
	/** The compliance dashboard; `before` pages back through the audit log. */
	compliance: (login: string, before?: string) =>
		request<Compliance>(
			'GET',
			`${org(login)}/compliance${before ? `?before=${encodeURIComponent(before)}` : ''}`
		),
	checkout: (login: string) => request<{ url: string }>('POST', `${org(login)}/checkout`),
	portal: (login: string) => request<{ url: string }>('POST', `${org(login)}/portal`),
	/** Sets the address Stripe sends the trial reminder and invoices to; returns the onboarding document. */
	billingEmail: (login: string, billingEmail: string) =>
		request<Onboarding>('POST', `${org(login)}/billing-email`, { billing_email: billingEmail }),
	logout: () => request<void>('POST', '/auth/logout'),
	/** Ends every token GitHub gave this user for PrivateCrates, on every device (a lost or stolen laptop). */
	logoutEverywhere: () => request<void>('POST', '/auth/logout-everywhere'),
	errors: () => request<CatalogEntry[]>('GET', '/api/errors')
};

/** The audit log as CSV, for auditors: a plain download with the session cookie. */
export function auditCsvUrl(login: string): string {
	return `${org(login)}/compliance/audit.csv`;
}

/** Where "Sign in with GitHub" goes. */
export function loginUrl(returnTo = '/account'): string {
	if (__MOCK_API__) return `/account?mock=admin`;
	return `/auth/github/login?return_to=${encodeURIComponent(returnTo)}`;
}

/** Subscription states in which the registry works (docs/website-api.md, billing model). */
export function isActive(status: TenantStatus | null): boolean {
	return status === 'trialing' || status === 'active' || status === 'past_due';
}

/** What the organisation pays, or would pay, per month: from the server, or worked out from its member count. */
export function priceOf(org: Org): number {
	return org.monthly_price_usd ?? monthlyPriceUsd(org.members ?? 0);
}

/** The organisation's plan, derived from the subscription for servers that do not send it. */
export function planOf(org: Org): Plan {
	if (org.plan) return org.plan;
	switch (org.tenant?.status ?? null) {
		case null:
			return 'free';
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

/** Whether the organisation has, or had, a Stripe subscription: then it has a billing portal. */
export function hasSubscription(org: Org): boolean {
	return org.tenant?.status != null || !!org.trial_ends_at || !!org.current_period_end;
}
