<!-- What each App's installation can reach, read-only: every change is made on GitHub. Admins only. -->
<script lang="ts">
	import type {
		AppInstallation,
		Installations,
		StorageRepository,
		UnlistedInstallation
	} from '$lib/api';
	import { flagText, notListed, reachText } from './installations';

	let {
		installations,
		storageRepository
	}: { installations: Installations; storageRepository: StorageRepository | null } = $props();

	const apps: { name: string; inst: AppInstallation | UnlistedInstallation | null }[] = $derived([
		{ name: 'Reader App', inst: installations.reader },
		{ name: 'Storage App', inst: installations.storage }
	]);
</script>

<section class="installations" aria-labelledby="installations-heading">
	<h3 id="installations-heading">Repository access</h3>
	<p class="lead">Which repositories each App can reach. Change them on GitHub.</p>
	{#each apps as { name, inst } (name)}
		<div class="app">
			<h4>{name}</h4>
			{#if inst && 'error' in inst}
				<p class="warning" role="alert">{inst.error}</p>
				<p>
					<a href={inst.configure_url} target="_blank" rel="noopener noreferrer">Configure on GitHub</a>
				</p>
			{:else if inst}
				{#if inst.flag}
					<p class="warning" role="alert">{flagText(inst.flag, inst.total)}</p>
				{/if}
				<p>{reachText(inst)}</p>
				{#if inst.repositories.length > 0}
					<ul>
						{#each inst.repositories as repo (repo)}
							<li><code>{repo}</code></li>
						{/each}
					</ul>
				{/if}
				{#if notListed(inst) > 0}
					<p>and {notListed(inst)} more</p>
				{/if}
				<p>
					<a href={inst.configure_url} target="_blank" rel="noopener noreferrer">Configure on GitHub</a>
				</p>
			{:else}
				<p>Not installed</p>
			{/if}
		</div>
	{/each}
	{#if storageRepository}
		<div class="app">
			<h4>Storage repository</h4>
			{#if storageRepository.holds_crates}
				<p>
					<code>{storageRepository.full_name}</code> holds this registry's crates, so the storage repository
					can't change: builds check each crate's history there. To give it another name,
					<a href={storageRepository.settings_url} target="_blank" rel="noopener noreferrer"
						>rename it on GitHub</a
					>; the registry follows it.
				</p>
			{:else}
				<p>
					To use another repository, open the storage App's settings (Configure on GitHub) and select
					only the new one. The checklist then checks it as at first setup: its
					<code>privatecrates.toml</code>, immutable releases, and who can read it.
				</p>
			{/if}
		</div>
	{/if}
</section>

<style>
	.installations {
		margin-block-start: var(--space-4);
	}
	.lead {
		font-size: var(--text-meta);
	}
	.app {
		margin-block-end: var(--space-3);
	}
	.app p,
	.app ul {
		margin-block: var(--space-1);
	}
	.warning {
		padding: var(--space-2) var(--space-3);
		border-radius: var(--radius-inline);
		background: var(--notice);
		color: var(--notice-ink);
	}
</style>
