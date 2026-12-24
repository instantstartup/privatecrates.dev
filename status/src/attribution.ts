/**
 * Decides each component's state and, above all, whose problem it is. Pure: no I/O, no clock.
 *
 * The rules (docs/trust-and-status.md §1, "Attribution"), for each component:
 *
 * 1. **Our probes.** If `/healthz` fails, every component that runs on our server is in outage; if the canary registry
 *    does not answer Cargo, the components on tenant hosts are too; if `/api/status` fails (not merely missing), the
 *    website is degraded; if the server reports GitHub refusing its sign-in client secret (our configuration), sign-in
 *    is in outage. These probes call neither GitHub nor Stripe, and a refused secret is ours, so a failure is ours
 *    whatever upstream says: it is listed first, and any upstream incident after it. The exception is a `/healthz` 503
 *    with a known reason (healthz.ts): the server is up, but its own discovery of its tenants through GitHub has not
 *    succeeded yet.
 *    - The website is served all the same: degraded (its account pages wait for the tenants).
 *    - The other components on our server are in outage.
 *    - Starting up, or GitHub refusing one of our Apps (our configuration), is ours whatever GitHub says. A discovery
 *      failure is upstream when GitHub reports a problem with a dependency we call: one of the component's own, or for
 *      the website any the server calls for the others. GitHub's reason first, ours after it as evidence. Another
 *      failure of ours beside it (the website's `/api/status`) keeps the component ours.
 *    - A 503 without a known reason is judged as any other failure.
 * 2. **Upstream reports a problem** with a dependency (the provider's Statuspage component is not operational):
 *    - a dependency we never call ourselves (GitHub Actions, where customers publish from): the component is
 *      degraded (outage for a major outage), attributed upstream, with a link to the provider's incident;
 *    - a dependency we call, and the server's own error rate for that provider is high: degraded or outage by our
 *      measured error rate, attributed upstream first, with our error rate as supporting evidence;
 *    - a dependency we call, and our error rate is normal: the component stays operational with a note ("GitHub
 *      degraded but we're fine");
 *    - a dependency we call, and we cannot see the server's error rate: we take upstream's word for it.
 * 3. **Nothing reported upstream but the server's error rate is high**: "Errors calling GitHub's API" (or Stripe's),
 *    blaming neither us nor them.
 * 4. Upstream effects are capped per component (registry reads only need GitHub on cold caches: at most degraded).
 * 5. An active incident we have written raises its components to at least its impact, linked to the write-up.
 */
import {
	cap,
	COMPONENTS,
	PROVIDER_NAMES,
	worst,
	type ComponentDefinition,
	type ComponentId,
	type Provider,
	type State,
	type UpstreamDependency,
} from './model.ts';
import {
	describeErrors,
	errorLevel,
	GITHUB_THRESHOLDS,
	STRIPE_THRESHOLDS,
	type CallCounts,
	type ServerStatus,
} from './server-status.ts';
import {
	componentStatus,
	describeUpstreamStatus,
	incidentFor,
	upstreamState,
	type UpstreamIncident,
	type UpstreamSnapshot,
	type UpstreamStatus,
} from './statuspage.ts';
import { HEALTHZ_BODIES, type HealthzReason } from './healthz.ts';

export interface ProbeResult {
	ok: boolean;
	/** HTTP status, or 0 when there was no response. */
	status: number;
	ms: number;
	/** Why it failed: `timeout`, `network error`, `HTTP 502`, `no WWW-Authenticate header`, … */
	error?: string;
}

export interface Observation {
	checkedAt: string;
	healthz: ProbeResult;
	/** Why `/healthz` answered 503, when its body says: the server is up but does not know its tenants yet. */
	healthzReason?: HealthzReason;
	apiStatus: ProbeResult;
	/** `/api/status` answered but is not there (404, or not the JSON we expect): the server predates it. */
	apiStatusMissing: boolean;
	canary: ProbeResult;
	server?: ServerStatus;
}

export type Upstreams = Partial<Record<Provider, UpstreamSnapshot>>;

/** One of our incidents that is active now. */
export interface ActiveIncident {
	id: string;
	title: string;
	components: ComponentId[];
	impact: Exclude<State, 'operational'>;
	href: string;
}

export type ReasonKind = 'ours' | 'upstream' | 'api-errors' | 'incident' | 'note';

export interface Reason {
	kind: ReasonKind;
	text: string;
	detail?: string;
	href?: string;
	/** The link's text, e.g. the upstream incident's title. */
	linkText?: string;
}

export type Cause = 'none' | 'ours' | 'upstream' | 'api-errors' | 'incident';

export interface ComponentStatus {
	id: ComponentId;
	name: string;
	state: State;
	cause: Cause;
	/** Why it is not operational, most relevant first. */
	reasons: Reason[];
	/** Informational only: upstream trouble that is not reaching us. */
	notes: Reason[];
}

export interface Evaluation {
	checkedAt: string;
	state: State;
	components: ComponentStatus[];
}

const THRESHOLDS = { github: GITHUB_THRESHOLDS, stripe: STRIPE_THRESHOLDS };

function describeProbe(p: ProbeResult): string {
	return p.error ?? (p.status ? `HTTP ${p.status}` : 'no response');
}

/** What a server that is up but does not know its tenants yet means for a component on it. */
const NOT_READY: Record<HealthzReason, string> = {
	discovering: 'Our server is starting and loading its registries',
	'refused-reader': "GitHub is refusing our server's Reader App",
	'refused-storage': "GitHub is refusing our server's Storage App",
	'discovery-failed': 'Our server cannot load its registries from GitHub',
};

interface OurFindings {
	state: State;
	/** Why `/healthz` says the server does not know its tenants yet: the one reason GitHub can explain. */
	notReady?: Reason;
	/** Our other reasons, ours whatever GitHub says. */
	reasons: Reason[];
	/** The server could not discover its tenants: trouble at a dependency we call explains it ({@link providerEffect}). */
	discoveryFailed: boolean;
}

function ourReasons(def: ComponentDefinition, obs: Observation): OurFindings {
	// Every reason that holds whatever else the server is doing comes first, so no early return below drops it.
	const reasons: Reason[] = [];
	if (def.signInSecret && obs.server?.signIn === 'refused') {
		reasons.push({ kind: 'ours', text: 'Signing in with GitHub fails: our configuration, being fixed' });
	}
	let state: State = reasons.length > 0 ? 'outage' : 'operational';
	const notReady = def.server && !obs.healthz.ok && obs.healthz.status === 503 ? obs.healthzReason : undefined;
	const discoveryFailed = notReady === 'discovery-failed';
	let notReadyReason: Reason | undefined;
	if (notReady) {
		const detail = `Health check: ${describeProbe(obs.healthz)}: ${HEALTHZ_BODIES[notReady]}`;
		if (!def.statusEndpoint) {
			return { state: 'outage', notReady: { kind: 'ours', text: NOT_READY[notReady], detail }, reasons, discoveryFailed };
		}
		state = worst(state, 'degraded');
		notReadyReason = { kind: 'ours', text: 'Account pages are unavailable until our server loads its registries', detail };
	} else if (def.server && !obs.healthz.ok) {
		return {
			state: 'outage',
			discoveryFailed: false,
			reasons: [
				{
					kind: 'ours',
					text: obs.healthz.status === 0 ? 'Our server is not responding' : 'Our server is failing its health check',
					detail: `Health check: ${describeProbe(obs.healthz)}`,
				},
				...reasons,
			],
		};
	}
	if (def.registryHost && !obs.canary.ok) {
		state = 'outage';
		reasons.push({
			kind: 'ours',
			text: 'The registry is not answering Cargo',
			detail: `Canary registry: ${describeProbe(obs.canary)}`,
		});
	}
	if (def.statusEndpoint && !obs.apiStatus.ok && !obs.apiStatusMissing) {
		state = worst(state, 'degraded');
		reasons.push({
			kind: 'ours',
			text: 'Our server is answering with errors',
			detail: `Status endpoint: ${describeProbe(obs.apiStatus)}`,
		});
	}
	return { state, notReady: notReadyReason, reasons, discoveryFailed };
}

/**
 * Every GitHub dependency our server calls for the components on it, each once: what its discovery of its tenants goes
 * through, as seen from the website, which calls no provider itself but whose account pages wait on that discovery.
 */
const DISCOVERY_DEPENDENCIES: readonly UpstreamDependency[] = [
	...new Set(
		COMPONENTS.filter((c) => c.server && c.provider === 'github').flatMap((c) =>
			c.dependencies.filter((d) => d.observed).map((d) => d.name),
		),
	),
].map((name) => ({ name, observed: true }));

function upstreamReason(provider: Provider, snap: UpstreamSnapshot, dep: string, status: UpstreamStatus): Reason {
	const who = dep === '*' ? PROVIDER_NAMES[provider] : `${PROVIDER_NAMES[provider]} ${dep}`;
	const incident: UpstreamIncident | undefined = incidentFor(snap, dep);
	if (incident) {
		return { kind: 'upstream', text: `${who} is having an incident`, href: incident.url, linkText: incident.name };
	}
	return {
		kind: 'upstream',
		text: `${who} reports ${describeUpstreamStatus(status)}`,
		href: snap.pageUrl,
		linkText: `${PROVIDER_NAMES[provider]} status`,
	};
}

function providerCounts(provider: Provider, server: ServerStatus | undefined): CallCounts | undefined {
	return provider === 'github' ? server?.github : server?.stripe;
}

function providerEffect(
	def: ComponentDefinition,
	obs: Observation,
	upstreams: Upstreams,
	discoveryFailed: boolean,
): { state: State; cause: Cause; reasons: Reason[]; notes: Reason[]; explainsDiscovery: boolean } {
	const none = { state: 'operational' as State, cause: 'none' as Cause, reasons: [], notes: [], explainsDiscovery: false };
	const own = def.provider !== undefined;
	const provider = def.provider ?? (discoveryFailed ? 'github' : undefined);
	if (!provider) return none;
	const dependencies = own ? def.dependencies : DISCOVERY_DEPENDENCIES;
	const name = PROVIDER_NAMES[provider];
	const snap = upstreams[provider];
	const counts = providerCounts(provider, obs.server);
	// Undefined: we cannot see the server's own calls (no /api/status, or the provider is not configured there).
	const level = counts ? errorLevel(counts, THRESHOLDS[provider]) : undefined;

	let state: State = 'operational';
	const reasons: Reason[] = [];
	const notes: Reason[] = [];
	let observedImpaired = false;
	// A dependency we call that is in trouble while the server cannot discover its tenants through it.
	let explainsDiscovery = false;

	if (snap?.available) {
		for (const dep of dependencies) {
			const status = componentStatus(snap, dep.name);
			if (!status || status === 'operational') continue;
			const reason = upstreamReason(provider, snap, dep.name, status);
			if (discoveryFailed && dep.observed) {
				// Our health check already set the state; this is why.
				explainsDiscovery = true;
				reasons.push(reason);
			} else if (!dep.observed || level === undefined) {
				state = worst(state, upstreamState(status));
				reasons.push(reason);
			} else if (level === 'none') {
				notes.push({ ...reason, kind: 'note', text: `${reason.text}; we are not seeing errors calling it` });
			} else {
				observedImpaired = true;
				state = worst(state, level);
				reasons.push(reason);
			}
		}
	}

	if (reasons.length > 0) {
		if (observedImpaired && counts) {
			reasons.push({
				kind: 'api-errors',
				text: `We are also seeing errors calling ${name}'s API`,
				detail: describeErrors(counts),
			});
		}
		return { state: cap(state, def.upstreamCap), cause: 'upstream', reasons, notes, explainsDiscovery };
	}
	if (own && counts && level && level !== 'none') {
		return {
			state: cap(level, def.upstreamCap),
			cause: 'api-errors',
			reasons: [{ kind: 'api-errors', text: `Errors calling ${name}'s API`, detail: describeErrors(counts) }],
			notes,
			explainsDiscovery: false,
		};
	}
	return { ...none, notes };
}

export function evaluateComponent(
	def: ComponentDefinition,
	obs: Observation,
	upstreams: Upstreams,
	incidents: readonly ActiveIncident[] = [],
): ComponentStatus {
	const ours = ourReasons(def, obs);
	const up = providerEffect(def, obs, upstreams, ours.discoveryFailed);

	let state = worst(ours.state, up.state);
	let cause: Cause;
	let reasons: Reason[];
	const allOurs = ours.notReady ? [ours.notReady, ...ours.reasons] : ours.reasons;
	if (ours.notReady && ours.reasons.length === 0 && up.explainsDiscovery) {
		cause = 'upstream';
		reasons = [...up.reasons, ours.notReady];
	} else if (allOurs.length > 0) {
		cause = 'ours';
		reasons = [...allOurs, ...up.reasons];
	} else {
		cause = up.cause;
		reasons = up.reasons;
	}

	for (const incident of incidents) {
		if (!incident.components.includes(def.id)) continue;
		state = worst(state, incident.impact);
		if (cause === 'none') cause = 'incident';
		reasons.push({ kind: 'incident', text: 'See our incident report', href: incident.href, linkText: incident.title });
	}

	return { id: def.id, name: def.name, state, cause, reasons, notes: up.notes };
}

export function evaluate(
	obs: Observation,
	upstreams: Upstreams,
	incidents: readonly ActiveIncident[] = [],
): Evaluation {
	const components = COMPONENTS.map((def) => evaluateComponent(def, obs, upstreams, incidents));
	return { checkedAt: obs.checkedAt, state: worst(...components.map((c) => c.state)), components };
}

export function headline(state: State): string {
	switch (state) {
		case 'operational':
			return 'All systems operational';
		case 'degraded':
			return 'Some systems are degraded';
		case 'outage':
			return 'Some systems are down';
	}
}

export function stateLabel(state: State): string {
	switch (state) {
		case 'operational':
			return 'Operational';
		case 'degraded':
			return 'Degraded';
		case 'outage':
			return 'Outage';
	}
}
