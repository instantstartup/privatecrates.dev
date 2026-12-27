// Facts shared by the trust centre, the security policy and the DPA template, so they cannot drift apart.

import { PREVIEW } from '$lib/site';
import { listed } from './prose';
import records from './durable-records.json';

/** Where security reports go (also in static/.well-known/security.txt). */
export const SECURITY_EMAIL = 'security@privatecrates.dev';
/** Everything that is not a security report: terms, privacy, questions. */
export const CONTACT_EMAIL = 'contact@privatecrates.dev';
/** The public status page, a Cloudflare Worker independent of Railway (docs/trust-and-status.md §1). */
export const STATUS_URL = 'https://status.privatecrates.dev';

/** A table the server keeps in Postgres (SPEC §10.1); `pnpm lint` holds the list to the server's migrations. */
export interface DurableRecord {
	table: string;
	/**
	 * Patterns naming this record in prose, beside its table's name; `pnpm lint` refuses a sentence outside SPEC §10.1
	 * naming two records.
	 */
	mentions: string[];
	/** The record's name as a plural heading, "Terms acceptances"; it also starts "… are kept". */
	title: string;
	/** What a row records, as a phrase that completes "The durable records are". */
	what: string;
	/** What it records, as a noun phrase that completes "We store"; `storedSummary` joins them. */
	short: string;
	/** Whole sentences on when a row is written and what it holds, for a reader who wants the detail. */
	detail: string;
	/**
	 * The personal data a row holds, as a noun phrase that completes "The personal data stored is", or null when it
	 * holds none. SPEC §10.1's "Personal data" cell is "yes: " and this, or begins "no" when it is null.
	 */
	personal: string | null;
	/** How long a row is kept, completing "Kept"; SPEC §10.1's "Kept" cell is the same. */
	kept: string;
	/**
	 * Whole sentences saying why a row is kept when a person asks for their data to be deleted, and on what basis; the
	 * privacy notice's rights section renders them. Null exactly when `personal` is null.
	 */
	onDeletionRequest: string | null;
}

export const durableRecords: DurableRecord[] = records;

/** Everything the service stores durably, as a phrase that completes "We store". */
export const storedSummary = listed(durableRecords.map((record) => record.short));

/**
 * The records that hold personal data, each with what it holds and why it is kept when asked to delete it. `pnpm
 * lint` (scripts/check-durable-records.js) refuses a record holding personal data without the latter.
 */
export const personalRecords = durableRecords.flatMap(({ personal, onDeletionRequest, ...record }) =>
	personal === null || onDeletionRequest === null ? [] : [{ ...record, personal, onDeletionRequest }]
);

/** All the personal data the service stores durably, as a phrase that completes "The personal data stored is". */
export const personalSummary = listed(personalRecords.map((record) => record.personal));

export interface Subprocessor {
	name: string;
	/** What we use them for. */
	purpose: string;
	/** What customer data they see through us. */
	data: string;
	/** Where the processing happens, as far as we know it. */
	location: string;
	url: string;
}

export const subprocessors: Subprocessor[] = [
	{
		name: 'Railway',
		purpose: `Hosts the PrivateCrates service: it runs the server, terminates TLS for our domains, keeps its logs, and runs the Postgres database (with backups) where we store ${storedSummary}.`,
		data: `Everything in transit through the service (tokens, crate files during publishing), the in-memory caches, the service’s logs, and our durable records: ${storedSummary}.`,
		location: 'European Union, europe-west4 (Netherlands) region',
		url: 'https://railway.com/legal/privacy'
	},
	{
		name: 'GitHub',
		purpose:
			'Identity, permissions and storage. Your crates and index live in your own organisation’s repository; GitHub Actions signs provenance.',
		data: 'Your crates, index and release history (in your repository, under your agreement with GitHub); the API calls we make on your behalf.',
		location: 'Under your organisation’s GitHub agreement',
		url: 'https://docs.github.com/site-policy/privacy-policies/github-general-privacy-statement'
	},
	{
		name: 'Stripe',
		purpose: PREVIEW
			? 'Subscriptions, invoices, card payments and the trial-ending reminder email, from general availability. Billing is off during the preview, so Stripe receives nothing yet.'
			: 'Subscriptions, invoices, card payments, the billing portal and the trial-ending reminder email.',
		data: PREVIEW
			? 'The organisation’s GitHub name and ID, the billing email you give us, and card details (entered on Stripe; we never see them).'
			: 'The organisation’s GitHub name and ID, the number of members it pays for, the billing email you give us, card details (entered on Stripe; we never see them), and a billing address or tax ID if Stripe asks for one.',
		location: 'United States and elsewhere, under Stripe’s terms',
		url: 'https://stripe.com/privacy'
	},
	{
		name: 'Cloudflare',
		purpose:
			'DNS for privatecrates.dev (not proxied: traffic goes straight to Railway), the status page at status.privatecrates.dev, and forwarding email sent to our addresses (contact@, security@).',
		data: 'DNS lookups for our domains. The status page probes only our public endpoints and holds no customer data. Email you send us passes through Cloudflare Email Routing on its way to our inbox.',
		location: 'Global network',
		url: 'https://www.cloudflare.com/privacypolicy/'
	}
];
