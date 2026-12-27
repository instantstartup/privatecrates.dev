<script lang="ts">
	// What the admin does on GitHub once the registry is live, from the onboarding document. Before the first publish:
	// turn on immutable releases, which PrivateCrates cannot read, so it asks until a version is published. After it:
	// the verifier workflow, until the storage repository has one (SPEC §10.3); before then it has nothing to check. One
	// that installs a different verifier than the current workflow is offered that workflow to replace it.
	// The admin adds it with their own GitHub account, on GitHub's new-file page filled in by the server: our storage
	// App cannot write workflows, and should not maintain what checks it. When the document cannot be loaded, the error
	// is shown with a retry: without it the immutable-releases prompt would be missing with no word why.
	import { api, toApiError, type ApiError, type Step, type Verifier } from '$lib/api';
	import ErrorNotice from './ErrorNotice.svelte';
	import { IMMUTABLE_RELEASES } from './steps';
	import CodeBlock from '$lib/components/CodeBlock.svelte';
	import { cli } from '$lib/snippets';

	interface Props {
		org: string;
	}

	let { org }: Props = $props();

	let verifier = $state<Verifier | null>(null);
	/** The immutable releases step while it is unchecked: until the first publish. */
	let immutable = $state<Step | null>(null);
	let checking = $state(false);
	let checked = $state(false);
	let error = $state<ApiError | null>(null);

	/** Whether the document loaded: a failed load is shown by `error`, never as a finished check. */
	async function load(): Promise<boolean> {
		checking = true;
		error = null;
		try {
			const doc = await api.onboarding(org);
			verifier = doc.verifier ?? null;
			immutable = doc.steps.find((s) => s.id === 'immutable_releases' && s.status === 'unchecked') ?? null;
			return true;
		} catch (e) {
			error = toApiError(e);
			return false;
		} finally {
			checking = false;
		}
	}

	$effect(() => {
		void org;
		void load();
	});

	async function recheck() {
		// "Not found yet" speaks only for a check that ran.
		checked = await load();
	}
</script>

{#if error}
	<ErrorNotice {error} title="Your registry's next steps could not be loaded">
		<p><button class="btn btn-quiet" type="button" onclick={load} disabled={checking}>Try again</button></p>
	</ErrorNotice>
{/if}

{#if immutable?.action_url}
	<section class="card" aria-labelledby="immutable-{org}">
		<h3 id="immutable-{org}">Before your first publish: turn on immutable releases</h3>
		<p>{immutable.detail ?? IMMUTABLE_RELEASES.body}</p>
		<div class="actions">
			<a class="btn btn-primary" href={immutable.action_url} target="_blank" rel="noopener">
				{IMMUTABLE_RELEASES.action}<span class="new-tab" aria-hidden="true">↗</span><span
					class="visually-hidden"
				>
					(opens in a new tab)
				</span>
			</a>
		</div>
	</section>
{/if}

{#if verifier && verifier.published && !verifier.installed}
	<section class="card" aria-labelledby="verifier-{org}">
		<h3 id="verifier-{org}">Recommended: add the verifier</h3>
		<p>
			<code>privatecrates-verify</code> checks your registry independently of us, in your own storage repository:
			that every crate file is an immutable release matching the index, and that every version’s provenance is signed
			by GitHub. It runs on each publish and once a day, about a minute each time.
		</p>
		<p class="hint">
			You add it with your own GitHub account: GitHub opens the file in <strong>
				{verifier.repository}
			</strong>, and you commit it. We cannot write workflows to your repositories, and should not maintain
			what checks us.
		</p>
		<div class="actions">
			<a class="btn btn-primary" href={verifier.add_url} target="_blank" rel="noopener">
				Add it on GitHub<span class="new-tab" aria-hidden="true">↗</span><span class="visually-hidden">
					(opens in a new tab)
				</span>
			</a>
			<button class="btn" type="button" onclick={recheck} disabled={checking}>
				{checking ? 'Checking…' : 'I have added it'}
			</button>
		</div>
		<p class="status" aria-live="polite">
			{checked && !checking && !verifier.installed
				? `Not found yet in ${verifier.repository}. Commit ${verifier.path} there, then check again.`
				: ''}
		</p>
		<details>
			<summary>See the workflow, or add it from a terminal</summary>
			<CodeBlock caption={verifier.path} code={verifier.workflow} />
			<CodeBlock caption="shell, with your own gh login" code={cli(`add-verifier ${org}`)} />
		</details>
	</section>
{/if}

{#if verifier?.installed && verifier.outdated}
	<section class="card" aria-labelledby="verifier-outdated-{org}">
		<h3 id="verifier-outdated-{org}">Update the verifier workflow</h3>
		<p>
			The workflow in {verifier.outdated.path} installs a different <code>privatecrates-verify</code> than today's
			workflow, so it can fail on every run without telling anyone. Replace its contents with the workflow below,
			then commit.
		</p>
		<div class="actions">
			<a class="btn btn-primary" href={verifier.outdated.edit_url} target="_blank" rel="noopener">
				Edit it on GitHub<span class="new-tab" aria-hidden="true">↗</span><span class="visually-hidden">
					(opens in a new tab)
				</span>
			</a>
			<button class="btn" type="button" onclick={recheck} disabled={checking}>
				{checking ? 'Checking…' : 'I have updated it'}
			</button>
		</div>
		<p class="status" aria-live="polite">
			{checked && !checking && verifier.outdated
				? `Still out of date in ${verifier.repository}. Commit the workflow below, then check again.`
				: ''}
		</p>
		<CodeBlock caption={verifier.outdated.path} code={verifier.workflow} />
	</section>
{/if}

<style>
	.card {
		display: grid;
		gap: var(--space-4);
		padding: var(--space-5) var(--space-card-x);
		border: var(--border-outline) dashed var(--line);
		border-radius: var(--radius-card);
		margin-bottom: var(--space-6);
	}
	h3 {
		font-size: var(--text-lead);
	}
	.hint,
	.status {
		font-size: var(--text-meta);
		color: var(--ink-muted);
	}
	.actions {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-3);
	}
	summary {
		cursor: pointer;
		font-weight: 700;
	}
	details[open] summary {
		margin-bottom: var(--space-3);
	}
</style>
