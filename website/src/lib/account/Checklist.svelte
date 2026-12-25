<script lang="ts">
	import { untrack } from 'svelte';
	import {
		api,
		type ApiError,
		toApiError,
		hasSubscription,
		planOf,
		priceOf,
		type Onboarding,
		type Org,
		type Step,
		type Terms
	} from '$lib/api';
	import AgentPrompt from '$lib/components/AgentPrompt.svelte';
	import Callout from '$lib/components/Callout.svelte';
	import { FREE_MEMBER_LIMIT, TRIAL_MONTHS } from '$lib/site';
	import { setupPrompt } from '$lib/snippets';
	import { CONTACT_EMAIL } from '$lib/trust';
	import ErrorNotice from './ErrorNotice.svelte';
	import { baseDomain, plural } from './format';
	import SlugForm from './SlugForm.svelte';
	import { IMMUTABLE_RELEASES, isPlanStep, listedSteps, opensNewTab, stepComplete } from './steps';
	import TrialForm from './TrialForm.svelte';

	interface Props {
		doc: Onboarding;
		/** The organisation from the session: its plan, member count and whether a trial is available. */
		org: Org;
		admin: boolean;
		/** Re-reads the onboarding document (after a step done on GitHub). */
		onrefresh: () => Promise<void>;
		onchange: (doc: Onboarding) => void;
		/**
		 * Called after the free trial starts, with the registry or from the plan step, with the new onboarding document
		 * already passed to onchange.
		 */
		ontrialstarted?: () => void;
		refreshing: boolean;
		/** The terms to accept with the registry name (session.terms). */
		terms?: Terms;
		/** The preview (session.preview): every organisation is free, so the plan step offers nothing. */
		preview?: boolean;
		/** Just back from GitHub: the current step is scrolled to and its action focused. */
		returned?: boolean;
	}

	let {
		doc,
		org,
		admin,
		onrefresh,
		onchange,
		ontrialstarted,
		refreshing,
		terms,
		preview = false,
		returned = false
	}: Props = $props();

	interface StepCopy {
		title: string;
		body: string;
		action?: string;
	}

	const copy: Record<string, StepCopy> = {
		reader_app: {
			title: 'Install the reader App',
			body: 'Lets PrivateCrates sign your developers in and ask GitHub what each of them can access. It reads repository metadata and organisation membership, nothing else. Install it on all repositories, or on those that will own crates.',
			action: 'Install the reader App on GitHub'
		},
		storage_repo: {
			title: 'Choose a storage repository',
			body: 'A private repository that holds your registry: the index, and every crate file as an immutable release. Create a new one, or use an existing empty one; it must hold nothing but PrivateCrates’ data. You pick it in the next step, when you install the storage App.',
			action: 'Create a new repository on GitHub'
		},
		immutable_releases: IMMUTABLE_RELEASES,
		storage_app: {
			title: 'Install the storage App on that repository',
			body: 'Choose “Only select repositories” and pick the storage repository alone. The App writes releases and index files there, and nowhere else.',
			action: 'Install the storage App on GitHub'
		},
		storage_access: {
			title: 'Who can read the storage repository',
			body: 'It holds every crate’s files, so per-crate read limits hold only while its admins alone can read it. Give nobody else access to it, and set the organisation’s base permission to No permission.',
			action: 'Open the repository’s access settings on GitHub'
		},
		// The storage App is installed but sees the wrong repositories: its step's warning says so, and its link opens
		// the installation's settings rather than a new installation.
		storageAppAccess: {
			title: 'Give the storage App that repository alone',
			body: 'Choose “Only select repositories” and pick the storage repository alone. The App writes releases and index files there, and nowhere else.',
			action: 'Change the storage App’s repository access on GitHub'
		},
		settings: {
			title: 'Choose your registry name',
			body: 'Saved as privatecrates.toml in your storage repository, so later changes are a pull request.'
		},
		settingsWithTerms: {
			title: 'Choose your registry name and accept the terms',
			body: 'The name is saved as privatecrates.toml in your storage repository, so later changes are a pull request. An admin accepts the terms on behalf of the organisation at the same time.'
		},
		plan: {
			title: 'Choose a plan',
			body: ''
		}
	};

	const limit = $derived(org.free_member_limit ?? FREE_MEMBER_LIMIT);
	const members = $derived(org.members ?? null);
	/** The free trial an admin can start, per docs/website-api.md. */
	const trialAvailable = $derived(!preview && !!org.trial_available);
	const registryCreated = $derived(doc.steps.some((s) => s.id === 'settings' && s.status === 'done'));
	/**
	 * The settings step can't be done while new registries are paused: it says so, and offers no form, and no agent
	 * prompt is offered, since the agent would stop at the same refusal.
	 */
	const PAUSED = `New registries are paused for now. Registries already set up are unaffected. Write to ${CONTACT_EMAIL} and we’ll tell you when they open.`;
	const paused = $derived(doc.new_registries_paused);
	const pausedStep = (step: Step) => step.id === 'settings' && paused;
	/**
	 * What the plan step offers an admin. Until the registry exists, the settings form starts the trial with it; a
	 * trial still available once it exists means Stripe refused it then, so the plan step offers it again.
	 */
	const planAction = $derived.by<'trial' | 'checkout' | null>(() => {
		if (trialAvailable) return registryCreated ? 'trial' : null;
		return !preview && planOf(org) === 'inactive' && hasSubscription(org) ? 'checkout' : null;
	});

	const shown = $derived(listedSteps(doc.steps, planOf(org), preview));

	function planCopy(step: Step): StepCopy {
		// Listed once done only when past due: the server's detail says what to do.
		if (step.status === 'done') return { title: 'Plan', body: step.detail ?? '' };
		const count = members === null ? 'This organisation' : `${plural(members, 'member')}:`;
		if (trialAvailable)
			return {
				title: `Start your ${TRIAL_MONTHS}-month free trial`,
				body:
					step.detail ??
					`${count} more than the ${limit} the free plan covers. Start a ${TRIAL_MONTHS}-month free trial, no card needed.`
			};
		if (planAction === 'checkout')
			return {
				title: 'Subscribe',
				body:
					step.detail ??
					`This organisation has had its free trial. Subscribe to use the registry: $${priceOf(org)} a month.`
			};
		return { title: 'Choose a plan', body: step.detail ?? '' };
	}

	function stepCopy(step: Step): StepCopy {
		if (isPlanStep(step)) return planCopy(step);
		if (step.id === 'settings' && terms) return copy.settingsWithTerms;
		if (step.id === 'storage_app' && step.warning) return copy.storageAppAccess;
		return (
			copy[step.id] ?? {
				title: step.id.replace(/_/g, ' ').replace(/^./, (c) => c.toUpperCase()),
				body: '',
				action: 'Continue on GitHub'
			}
		);
	}

	// The registry name typed into the form, so the agent prompt follows it.
	let chosenSlug = $state(untrack(() => (doc.suggested_slug ?? '').toLowerCase()));
	const SLUG_FORMAT = /^[a-z0-9](?:[a-z0-9-]*[a-z0-9])?$/;
	const promptSlug = $derived(
		org.tenant?.slug ??
			(SLUG_FORMAT.test(chosenSlug.trim())
				? chosenSlug.trim()
				: (doc.suggested_slug ?? doc.org.login).toLowerCase())
	);
	const agentPrompt = $derived(
		setupPrompt({
			org: doc.org.login,
			slug: promptSlug,
			apex: baseDomain(),
			// Action URLs may be relative (the mock's are); the agent needs them whole.
			steps: doc.steps.map((s) => ({
				...s,
				action_url: s.action_url ? new URL(s.action_url, location.origin).href : undefined
			})),
			plan: trialAvailable ? 'trial' : planAction === 'checkout' ? 'subscribe' : null,
			personal: org.personal ?? false,
			terms,
			preview
		})
	);

	const current = $derived(shown.find((s) => s.status === 'todo')?.id ?? null);
	const doneCount = $derived(shown.filter((s) => s.status === 'done').length);
	// Steps PrivateCrates cannot check hold nothing back, so the registry opens with them still unticked.
	const complete = $derived(shown.every(stepComplete));

	let awaitingGitHub = $state(false);

	// Back from GitHub: put the admin at the step that is next. Once, as the checklist appears; never a redirect on to
	// GitHub, which could loop while GitHub's state has not caught up.
	let list: HTMLOListElement;
	$effect(() => {
		if (!returned) return;
		untrack(() => {
			const step = list.querySelector<HTMLElement>('.step.current');
			step?.scrollIntoView({ block: 'center' });
			const action = step?.querySelector<HTMLElement>('.action a, .action button, .action input');
			action?.focus({ preventScroll: true });
		});
	});

	$effect(() => {
		const onVisible = () => {
			if (document.visibilityState === 'visible' && awaitingGitHub && !refreshing) {
				awaitingGitHub = false;
				void onrefresh();
			}
		};
		document.addEventListener('visibilitychange', onVisible);
		return () => document.removeEventListener('visibilitychange', onVisible);
	});

	let busy = $state<'checkout' | null>(null);
	let planError = $state<ApiError | null>(null);
	let planErrorTitle = $state('');

	function saved(created: Onboarding) {
		onchange(created);
		if (trialAvailable) ontrialstarted?.();
	}

	function trialStarted(started: Onboarding) {
		onchange(started);
		ontrialstarted?.();
	}

	async function subscribe() {
		busy = 'checkout';
		planError = null;
		try {
			const { url } = await api.checkout(doc.org.login);
			location.assign(url);
		} catch (e) {
			planError = toApiError(e);
			planErrorTitle = 'Checkout could not be opened';
			busy = null;
		}
	}
</script>

<section class="checklist" aria-labelledby="checklist-{doc.org.login}">
	<div class="head">
		<h3 id="checklist-{doc.org.login}">Set up {doc.org.login}</h3>
		<p class="progress">{doneCount} of {shown.length} steps done</p>
	</div>

	{#if !admin}
		<p class="member-note">
			Only admins of <strong>{doc.org.login}</strong> on GitHub can complete these steps. Ask one of them to finish
			setting up; this page shows their progress.
		</p>
	{/if}

	<ol bind:this={list}>
		{#each shown as step, i (step.id)}
			{@const c = stepCopy(step)}
			{@const isCurrent = step.id === current && admin}
			<li class={['step', step.status, isCurrent && 'current']}>
				<span class="marker" aria-hidden="true">
					{#if step.status === 'done'}
						<svg viewBox="0 0 20 20"><path d="M4.5 10.5l3.5 3.5 7.5-8" /></svg>
					{:else if step.status === 'blocked'}
						<svg viewBox="0 0 20 20">
							<rect x="4.5" y="9" width="11" height="8" rx="1.5" /><path d="M7 9V6.5a3 3 0 0 1 6 0V9" />
						</svg>
					{:else if step.status === 'unchecked'}
						?
					{:else}
						{i + 1}
					{/if}
				</span>
				<div class="step-body">
					<h4>
						{c.title}
						{#if step.status === 'unchecked'}
							<span class="unchecked-note">(we can’t check this)</span>
						{:else}
							<span class="visually-hidden">
								({step.status === 'done' ? 'done' : step.status === 'blocked' ? 'needs an admin' : 'to do'})
							</span>
						{/if}
					</h4>
					{#if isPlanStep(step)}
						<!-- Built from the server's detail where there is one (see planCopy). -->
						{#if c.body}<p>{c.body}</p>{/if}
					{:else if step.status !== 'done'}
						<!-- The server's detail is organisation-specific; our own copy covers the rest. -->
						{@const text = pausedStep(step)
							? PAUSED
							: step.detail && (step.id !== 'settings' || step.status === 'blocked')
								? step.detail
								: c.body}
						{#if step.warning}
							<Callout tone="warn" role="alert"><p>{step.warning}</p></Callout>
						{/if}
						{#if text}<p>{text}</p>{/if}
					{/if}

					{#if isCurrent && !pausedStep(step)}
						<div class="action">
							{#if step.id === 'settings'}
								<SlugForm
									org={doc.org.login}
									suggested={doc.suggested_slug}
									{terms}
									trial={trialAvailable ? { price: priceOf(org) } : undefined}
									onsaved={saved}
									bind:slug={chosenSlug}
								/>
							{:else if isPlanStep(step)}
								{#if planError}
									<ErrorNotice error={planError} title={planErrorTitle} />
								{/if}
								{#if planAction === 'trial'}
									<TrialForm org={doc.org.login} price={priceOf(org)} onstarted={trialStarted} />
								{:else if planAction === 'checkout'}
									<div class="row">
										<button
											class="btn btn-primary"
											type="button"
											onclick={subscribe}
											disabled={busy !== null}
										>
											{busy === 'checkout'
												? 'Opening Stripe Checkout…'
												: `Subscribe, $${priceOf(org)} a month`}
										</button>
										<span class="fine">
											You enter card details on Stripe. The first charge is taken today.
										</span>
									</div>
								{/if}
							{:else if step.action_url}
								<div class="row">
									{#if opensNewTab(step)}
										<a
											class="btn btn-primary"
											href={step.action_url}
											target="_blank"
											rel="noopener noreferrer"
											onclick={() => (awaitingGitHub = true)}
										>
											{c.action ?? 'Continue on GitHub'}<span class="new-tab" aria-hidden="true">↗</span><span
												class="visually-hidden"
											>
												(opens in a new tab)
											</span>
										</a>
									{:else}
										<a class="btn btn-primary" href={step.action_url}>{c.action ?? 'Continue on GitHub'}</a>
									{/if}
									<button class="btn btn-quiet" type="button" onclick={onrefresh} disabled={refreshing}>
										{refreshing ? 'Checking…' : 'I’ve done this: check again'}
									</button>
								</div>
							{/if}
						</div>
					{:else if step.status === 'unchecked' && admin && step.action_url}
						<!-- Never the current step, as it holds nothing back; checking again would not tick it. -->
						<div class="action">
							<div class="row">
								<a class="btn btn-quiet" href={step.action_url} target="_blank" rel="noopener noreferrer">
									{c.action ?? 'Continue on GitHub'}<span class="new-tab" aria-hidden="true">↗</span><span
										class="visually-hidden"
									>
										(opens in a new tab)
									</span>
								</a>
							</div>
						</div>
					{/if}
				</div>
			</li>
		{/each}
	</ol>

	{#if admin && !paused && doneCount < shown.length}
		<AgentPrompt id="agent-{doc.org.login}" title="Set up with your AI agent" prompt={agentPrompt}>
			<p>
				Or hand the rest to Claude Code or another coding agent. This prompt is filled in for
				<strong>{doc.org.login}</strong>. The agent works with your own <code>gh</code> login, and stops to
				give you a link when GitHub needs you: to approve its sign-in, and to install each App.{terms
					? ' It also shows you the terms and waits for you to accept them: it never accepts for you.'
					: ''}
			</p>
			<p><a href="/docs/agents">What the agent does, step by step</a></p>
		</AgentPrompt>
	{/if}

	{#if complete}
		<p class="all-done" role="status">
			{doneCount === shown.length ? 'Every step is done.' : 'Every step we can check is done.'} Opening your registry…
			<button class="btn btn-quiet" type="button" onclick={onrefresh} disabled={refreshing}>
				{refreshing ? 'Checking…' : 'Check again'}
			</button>
		</p>
	{/if}
</section>

<style>
	.checklist {
		display: grid;
		gap: var(--space-5);
	}
	.head {
		display: flex;
		flex-wrap: wrap;
		justify-content: space-between;
		align-items: baseline;
		gap: var(--space-2) var(--space-5);
	}
	h3 {
		font-size: var(--text-heading);
	}
	.progress {
		color: var(--ink-muted);
	}
	.member-note {
		background: var(--warn-bg);
		border-left: var(--border-bar) solid var(--action);
		padding: var(--space-4) var(--space-5);
		border-radius: 0 var(--radius-card) var(--radius-card) 0;
	}
	ol {
		display: grid;
		gap: var(--space-3);
	}
	.step {
		display: flex;
		gap: var(--space-step);
		padding: var(--space-step) var(--space-5);
		border: var(--border-outline) solid transparent;
		border-radius: var(--radius-panel);
	}
	.step.current {
		border-color: var(--ink);
		background: var(--surface-raised);
		box-shadow: var(--shadow);
	}
	.marker {
		flex: none;
		display: grid;
		place-items: center;
		width: var(--size-marker-compact);
		height: var(--size-marker-compact);
		border: var(--border-outline) solid var(--line);
		border-radius: 50%;
		font-weight: 700;
		font-size: var(--text-meta);
	}
	.done .marker {
		background: var(--ok);
		border-color: var(--ok);
		color: var(--ok-ink);
	}
	.current .marker {
		background: var(--action);
		color: var(--action-ink);
	}
	.blocked .marker {
		border-style: dashed;
		color: var(--ink-muted);
	}
	.unchecked .marker {
		border-style: dotted;
		color: var(--ink-muted);
	}
	.unchecked-note {
		color: var(--ink-muted);
		font-weight: 400;
	}
	.marker svg {
		width: var(--size-icon-small);
		height: var(--size-icon-small);
		fill: none;
		stroke: currentColor;
		stroke-width: 2.5;
		stroke-linecap: round;
		stroke-linejoin: round;
	}
	.step-body {
		min-width: 0;
		flex: 1;
	}
	h4 {
		font-size: var(--text-body);
		line-height: 1.35;
		padding-top: var(--space-step-title);
	}
	.done h4 {
		color: var(--ink-muted);
		font-weight: 400;
	}
	.step-body p {
		color: var(--ink-muted);
		margin-top: var(--space-2);
		max-width: var(--container-measure);
	}
	.action {
		margin-top: var(--space-5);
		display: grid;
		gap: var(--space-5);
	}
	.row {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: var(--space-4);
	}
	.fine {
		font-size: var(--text-meta);
		color: var(--ink-muted);
	}
	.all-done {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: var(--space-4);
		color: var(--ink-muted);
	}
</style>
