<script lang="ts">
	import Callout from '$lib/components/Callout.svelte';
	import CodeBlock from '$lib/components/CodeBlock.svelte';
	import Seo from '$lib/components/Seo.svelte';
	import TableScroll from '$lib/components/TableScroll.svelte';
	import { STORAGE_REPO, cli, lockfileCheckSteps, verifyWorkflow } from '$lib/snippets';

	const output = `Verified: nothing to report.`;
</script>

<Seo
	title="Verify the registry"
	description="Run the open-source privatecrates-verify in your own CI to check every version, provenance record and index change PrivateCrates makes."
	path="/docs/verify"
/>

<h1>Verify the registry</h1>
<p class="lede">
	Don’t trust us, verify us. <code>privatecrates-verify</code> is open source and runs in your own CI with a read-only
	token. It checks everything PrivateCrates has written to your storage repository.
</p>

<h2 id="workflow">Run it on every publish</h2>
<p>
	Add this workflow to the storage repository itself. The <a href="/account">account page</a> offers it once
	your registry holds its first published crate: <strong>Add it on GitHub</strong> opens the file, filled in,
	for you to commit with your own account. From a terminal, <code>{cli('add-verifier acme')}</code> commits it
	with your own <code>gh</code> login. We never add it ourselves: our storage App cannot write workflows, and should
	not maintain what checks it.
</p>
<CodeBlock
	caption="crates-store/.github/workflows/privatecrates-verify.yml"
	code={verifyWorkflow('https://acme.privatecrates.dev')}
/>
<p>
	It runs on every push to the storage repository, so after every publish, yank and settings change, and daily
	for changes to releases, which are not pushes. It needs the full git history (<code>fetch-depth: 0</code>)
	and uses the job’s own <code>GITHUB_TOKEN</code> with <code>contents: read</code>; only the
	<code>report</code> job, which runs when the check fails, may write, and only issues. A cache keeps a small state
	file of the versions already verified, in the runner’s temporary directory outside the checkout, so each run checks
	only what is new. The verifier is installed from its pinned release, with its checksum and build attestation checked.
	A run takes about a minute of Actions time.
</p>
<p>
	It also runs, with <code>--settings-only</code>, on a pull request that changes
	<code>privatecrates.toml</code> and checks only that file, so a settings file the registry can’t be served from
	is caught before it is merged. That is one good reason to add the verifier, though the registry does not require
	it.
</p>

<h2 id="checks">What it reports</h2>
<ul>
	<li>
		Any change to the index history other than appends by our storage App and <code>yanked</code> flips.
	</li>
	<li>
		Any change by the storage App to an existing owners file or to <code>privatecrates.toml</code>. The App
		only ever creates an owners file at a crate’s first publish; every other change there must come from a
		person.
	</li>
	<li>
		Any version whose release is missing, is not immutable, or whose <code>.crate</code> digest differs from the
		index checksum.
	</li>
	<li>
		Any version whose provenance is missing, has an invalid GitHub signature, names a different crate, version
		or checksum, or names a repository, workflow, environment or ref the owners file did not allow at the
		time.
	</li>
	<li>A release asset larger than the verifier reads; that version is not checked, the others are.</li>
	<li>Every manual publish, for review, on crates that allow them.</li>
	<li>Crate names that clash with crates.io.</li>
	<li>
		A <code>privatecrates.toml</code> the registry can’t be served from, checked with the service’s own parser.
	</li>
	<li>
		Run on a build’s <code>Cargo.lock</code>, any package from your registry that the storage repository does
		not hold with the same checksum (see below).
	</li>
</ul>

<h2 id="builds">Check what your builds used</h2>
<p>This check needs privatecrates-verify 0.4.0 or later.</p>
<p>
	The checks above read the storage repository, so they cannot see a version handed to a build that is not in
	it. A compromised PrivateCrates could serve one. To catch that, add these steps to a crate repository’s
	build workflow, after the build. They check out the storage repository into <code>storage</code>, then check
	that every package in <code>Cargo.lock</code> that comes from your registry is in its index with the same
	checksum. This needs no history, no state file and no network beyond the checkout. Give
	<code>--lockfile</code>
	once for each <code>Cargo.lock</code>.
</p>
<CodeBlock
	caption="story-engine/.github/workflows/ci.yml, steps after the build"
	code={lockfileCheckSteps('https://acme.privatecrates.dev', `acme/${STORAGE_REPO}`)}
/>
<p>
	A package missing from the index, a checksum that differs, or a package with no checksum is an error. A
	<code>Cargo.lock</code> with no package from <code>--registry</code> is a warning, so a mistyped URL does not
	pass quietly.
</p>
<Callout tone="warn" title="The token reads every crate">
	<p>
		<code>STORAGE_READ_TOKEN</code> has to read the storage repository, so it can read all of it, every crate’s
		files included, whatever the build itself may read. Add it only to workflows your admins control.
	</p>
</Callout>

<h2 id="results">Reading the results</h2>
<p>A clean run prints one line and exits with status 0:</p>
<CodeBlock caption="output" code={output} hashComments={false} />
<p>
	Otherwise it prints one line per finding, labelled <code>ERROR</code>, <code>warning</code> or
	<code>info</code>, and exits with status 1 if there is any error. Status 2 means it could not run at all.
	Add
	<code>--json</code> for machine-readable findings.
</p>
<p>
	Either fails the workflow, and its <code>report</code> job then opens an issue in the storage repository, or
	comments on the one still open, so everyone watching the repository is told. GitHub’s own email about a
	failed run goes only to the run’s actor: for a publish that is our storage App’s bot, and for the daily run
	whoever last changed the schedule. So watch the storage repository, keep its issues turned on (the report
	fails without them), and close the issue once the findings are dealt with. A workflow added before the
	<code>report</code> job existed does not have it: replace the file with the one above, from the account
	page’s
	<strong>Add it on GitHub</strong> or <code>{cli('add-verifier acme')}</code>.
</p>

<Callout tone="warn" title="Run it promptly">
	<p>
		GitHub rotates the keys that sign OIDC tokens, and old keys eventually disappear. Provenance has to be
		checked while the key is still published, which is why the workflow runs on every publish. The verifier
		remembers every key it has fetched in its state file, so a version whose key it has seen is still checked
		after GitHub retires the key; a version signed by a key it never saw is reported as signed by a key GitHub
		no longer publishes.
	</p>
</Callout>

<h2 id="options">Options</h2>
<TableScroll label="Options">
	<table>
		<thead>
			<tr><th scope="col">Option</th><th scope="col">Default</th><th scope="col">Purpose</th></tr>
		</thead>
		<tbody>
			<tr><td><code>--registry</code></td><td>required</td><td>Your registry’s base URL.</td></tr>
			<tr>
				<td><code>--repo</code></td><td><code>GITHUB_REPOSITORY</code></td><td>
					The storage repository, <code>owner/name</code>.
				</td>
			</tr>
			<tr>
				<td><code>--token</code></td><td><code>GITHUB_TOKEN</code></td><td>
					A token that can read the storage repository.
				</td>
			</tr>
			<tr>
				<td><code>--clone</code></td><td><code>.</code></td><td>
					The storage repository’s local clone: with full history, or just its working tree with
					<code>--lockfile</code>.
				</td>
			</tr>
			<tr>
				<td><code>--lockfile</code></td><td>none</td><td>
					A <code>Cargo.lock</code> a build used, checked against the storage repository; repeatable. Needs
					<code>--registry</code>, but not <code>--repo</code> or <code>--token</code>.
				</td>
			</tr>
			<tr>
				<td><code>--state</code></td><td><code>$RUNNER_TEMP/privatecrates-verify.json</code></td><td>
					Where to record what has been verified. The default applies in GitHub Actions; elsewhere there is
					none, so every version is checked and nothing is saved. Refused inside the checkout, where a commit
					could change it.
				</td>
			</tr>
			<tr><td><code>--json</code></td><td>off</td><td>Print findings as JSON.</td></tr>
		</tbody>
	</table>
</TableScroll>
