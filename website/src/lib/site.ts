/** The production origin, used for canonical links, Open Graph and the sitemap. */
export const SITE_URL = 'https://privatecrates.dev';
export const SITE_NAME = 'PrivateCrates';

/**
 * The preview (docs/preview.md): free, as is, at your own risk, operated by INSTANTSTARTUP LTD.
 * Static pages read this; the account page follows the server's `session.preview`.
 */
export const PREVIEW = true;
/**
 * The terms: the version an admin accepts, and when it was published. The server's TERMS_VERSION (privatecrates-common)
 * must equal it; a test there checks.
 */
export const TERMS_VERSION = '2026-12-24';
export const TERMS_DATE = '24 December 2026';
export const TERMS_PATH = '/legal/terms';
/** The company that operates PrivateCrates: named as Companies House registered it. */
export const OPERATOR = 'INSTANTSTARTUP LTD';
/** What UK law requires the website to say about the company (Companies (Trading Disclosures) Regulations). */
export const COMPANY = {
	name: OPERATOR,
	number: '17505349',
	registeredIn: 'England and Wales',
	registeredOffice: '71-75 Shelton Street, Covent Garden, London, WC2H 9JQ, United Kingdom'
} as const;
/** When general availability, and so billing, is planned. */
export const GA_TARGET = '2027, subject to demand';

/** Organisations with this many active members or fewer are free (FREE_MEMBER_LIMIT on the server). */
export const FREE_MEMBER_LIMIT = 5;
/** Price per month of each member past the free limit, in US dollars (MEMBER_PRICE_USD on the server). */
export const MEMBER_PRICE_USD = 10;
/**
 * The price in steps: up to `upTo` members, `usd` a month. Below the first step's members the price ramps by
 * MEMBER_PRICE_USD a member and stops at the first step's price (PRICE_STEPS on the server).
 */
export const PRICE_STEPS = [
	{ upTo: 50, usd: 100 },
	{ upTo: 200, usd: 250 }
] as const;
/** The most an organisation pays per month, however many members it has (PRICE_CAP_USD on the server). */
export const PRICE_CAP_USD = 500;
/** The pricing in one phrase, for sentences such as "Free for personal accounts; organisations are …". */
export const PRICE_PHRASE = `free up to ${FREE_MEMBER_LIMIT} members, then $${MEMBER_PRICE_USD} a member a month up to $${PRICE_STEPS[0].usd}, $${PRICE_STEPS[1].usd} above ${PRICE_STEPS[0].upTo} members and $${PRICE_CAP_USD} above ${PRICE_STEPS[1].upTo}, never more than $${PRICE_CAP_USD}`;

/** The monthly price for an organisation with this many members (the server's `monthly_price_usd`). */
export function monthlyPriceUsd(members: number): number {
	if (members <= FREE_MEMBER_LIMIT) return 0;
	const step = PRICE_STEPS.findIndex((s) => members <= s.upTo);
	if (step === 0) return Math.min((members - FREE_MEMBER_LIMIT) * MEMBER_PRICE_USD, PRICE_STEPS[0].usd);
	return step === -1 ? PRICE_CAP_USD : PRICE_STEPS[step].usd;
}

/** The member count at which an organisation's price next rises, and what it rises to; null at the cap. */
export function nextPriceStep(members: number): { at: number; usd: number } | null {
	const next = Math.max(members, FREE_MEMBER_LIMIT) + 1;
	if (monthlyPriceUsd(next) > monthlyPriceUsd(members)) return { at: next, usd: monthlyPriceUsd(next) };
	const step = PRICE_STEPS.find((s) => members <= s.upTo);
	return step ? { at: step.upTo + 1, usd: monthlyPriceUsd(step.upTo + 1) } : null;
}
/** Length of the no-card free trial for larger organisations (TRIAL_DAYS on the server). */
export const TRIAL_DAYS = 90;
export const TRIAL_MONTHS = 3;
/** The trial banner and publish warnings start this many days before a trial without a card ends. */
export const TRIAL_REMINDER_DAYS = 14;
/** Reads keep working for this long after an inactive subscription's period ends. */
export const READ_GRACE_DAYS = 14;

export interface NavLink {
	href: string;
	label: string;
}

export const primaryNav: NavLink[] = [
	{ href: '/docs', label: 'Docs' },
	{ href: '/pricing', label: 'Pricing' },
	{ href: '/trust', label: 'Trust' }
];

export const docsNav: NavLink[] = [
	{ href: '/docs', label: 'Overview' },
	{ href: '/docs/setup', label: 'Set up a registry' },
	{ href: '/docs/joining', label: 'Joining a team' },
	{ href: '/docs/agents', label: 'Set up with an AI agent' },
	{ href: '/docs/ci', label: 'CI without secrets' },
	{ href: '/docs/deploy', label: 'Deploying apps' },
	{ href: '/docs/publishing', label: 'Publishing' },
	{ href: '/docs/verify', label: 'Verify the registry' },
	{ href: '/docs/security', label: 'Security model' },
	{ href: '/docs/errors', label: 'Error reference' }
];

/** Every prerendered, indexable page, for sitemap.xml. */
export const sitemapPaths = [
	'/',
	'/pricing',
	...docsNav.map((l) => l.href).filter((h) => h !== '/docs'),
	'/docs',
	'/trust',
	'/security',
	'/legal/terms',
	'/legal/refunds',
	'/legal/privacy',
	'/legal/dpa'
];

/** Registry name used in examples throughout the docs. */
export const EXAMPLE_SLUG = 'acme';
