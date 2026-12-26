<script lang="ts">
	import Callout from '$lib/components/Callout.svelte';
	import CodeBlock from '$lib/components/CodeBlock.svelte';
	import Seo from '$lib/components/Seo.svelte';
	import TableScroll from '$lib/components/TableScroll.svelte';
	import {
		cargoConfig,
		dependency,
		installProvider,
		loginCommands,
		publishTarget,
		settingsToml
	} from '$lib/snippets';
	import { FREE_MEMBER_LIMIT, PREVIEW, TERMS_PATH, TRIAL_MONTHS } from '$lib/site';
</script>

<Seo
	title="Set up a registry"
	description="Install the PrivateCrates GitHub Apps, create the storage repository, choose a registry name and configure Cargo with the credential provider."
	path="/docs/setup"
/>

<h1>Set up a registry</h1>
<p class="lede">
	About ten minutes for an organisation admin, then one config file and one install for each developer.
</p>

<Callout title="Works with AI coding agents">
	<p>
		A coding agent such as Claude Code can do most of this for you with the <code>cargo privatecrates</code>
		CLI, and stops to give you a link where GitHub needs a person. See
		<a href="/docs/agents">Set up with an AI agent</a>.
	</p>
</Callout>

<h2 id="organisation">For the organisation</h2>
<p>
	Sign in on the <a href="/account">account page</a> with GitHub and pick your organisation. The checklist there
	walks through these steps and ticks each one off as GitHub reports it done. Each GitHub App install brings you
	back to it, at the next step. Only organisation admins can complete them.
</p>
<p>
	A personal GitHub account can have a registry too: it appears on the account page once the reader App is
	installed on it, you are its only admin, and it is always free.
</p>
<ol>
	<li>
		<strong>Install the reader App</strong> on all repositories, or on those that own crates. It can read repository
		metadata and organisation membership, nothing else. PrivateCrates uses it to sign developers in and to ask GitHub
		what each person can access.
	</li>
	<li>
		<strong>Choose the storage repository</strong>: a new private repository, conventionally
		<code>crates-store</code>, or an existing empty one. It holds your registry and nothing else: the index,
		and every crate file as a release. With GitHub’s <a href="https://cli.github.com">gh</a> signed in as an
		admin, <code>cargo privatecrates setup your-org --create-storage</code>
		creates it and turns on immutable releases (the last step) with your own login: it shows the
		<code>gh</code> commands, asks, then runs them. Only its admins should be able to read it: it holds every crate’s
		files, so per-crate read limits hold only while nobody else can. Give nobody else access to it, and set the
		organisation’s base permission to No permission; the account page checks who can read it. Only admins should
		be able to write to it as well: an index file changed by anything but the registry, or set back to an earlier
		version, is not served, and its crate can’t be published or yanked until an admin restores the file as the registry
		last wrote it.
	</li>
	<li>
		<strong>Install the storage App</strong> on that one repository only. It has contents write there, which it
		uses to add releases and index files.
	</li>
	<li>
		<strong>Choose your registry name.</strong> It becomes your hostname,
		<code>your-name.privatecrates.dev</code>, and is saved as <code>privatecrates.toml</code> in the storage
		repository. In the same step you accept the <a href={TERMS_PATH}>terms</a> on behalf of your organisation.
	</li>
	{#if !PREVIEW}
		<li>
			<strong>Start the {TRIAL_MONTHS}-month free trial</strong>, with one click and no card, if the
			organisation has more than {FREE_MEMBER_LIMIT} members. Smaller organisations and personal accounts are free,
			and the checklist has no step for them. See
			<a href="/pricing">pricing</a>.
		</li>
	{/if}
	<li>
		<strong>Before your first publish, turn on immutable releases</strong> in the storage repository’s Settings
		→ General → Releases. Immutability means that once a version is published, nobody (including us) can change
		its bytes. PrivateCrates can’t read this setting, so the account page links to it until your first successful
		publish, and ticks it then; a publish with it off is refused and no version is published.
	</li>
</ol>
{#if PREVIEW}
	<p>No plan to choose: every organisation is free during the preview (<a href="/pricing">pricing</a>).</p>
{/if}

<h3 id="settings-file">The settings file</h3>
<p>
	Settings live in your repository, not in our database, so you change them with a pull request and the git
	history is the audit log.
</p>
<CodeBlock caption="privatecrates.toml" code={settingsToml('acme')} />
<ul>
	<li>
		<code>name_clash</code>: publishing a crate whose name also exists on crates.io is refused by default,
		because a developer who forgets <code>registry = "acme"</code> would get the public crate.
	</li>
	<li>
		<code>ci_read</code>: with <code>"same-access"</code>, the default, a workflow reads the crates of its own
		repository, and the crates of repositories the person who started the run can read. With
		<code>"organisation"</code>, any workflow in the organisation reads every crate. A run a bot starts, such
		as a Dependabot or Renovate build, reads only its own repository’s crates under
		<code>"same-access"</code>: set <code>"organisation"</code> if those builds depend on crates from other repositories.
	</li>
	<li>
		<code>allow_manual_publish</code>: whether crates may also be published from developers’ machines, first
		versions included (you choose when you create the registry). It is the default for every repository; a
		<code>[repositories.&lt;name&gt;]</code> table overrides it for one. See
		<a href="/docs/publishing#laptop">Publishing from a developer’s machine</a>.
	</li>
</ul>

<h2 id="developers">For each developer</h2>
<h3>1. Install the credential provider</h3>
<p>
	<code>cargo-credential-privatecrates</code> is open source and implements Cargo’s credential provider protocol,
	so every Cargo command works unchanged.
</p>
<CodeBlock caption="shell" code={installProvider} />

<h3>2. Add the registry</h3>
<p>
	Commit this to the repository of every project that uses private crates, or put it in
	<code>~/.cargo/config.toml</code>.
</p>
<CodeBlock caption=".cargo/config.toml" code={cargoConfig('acme', 'https://acme.privatecrates.dev')} />

<h3>3. Depend on private crates</h3>
<CodeBlock caption="Cargo.toml" code={dependency('acme')} />
<p>
	The first time Cargo needs a token, the provider prints a code and opens GitHub’s device sign-in. Only enter
	a code that your own terminal printed just now: a code from anyone else would sign them in with your access.
	Approve it in the browser and you are done: the refresh token goes into your operating system’s keyring, and
	the 8-hour access token is refreshed silently from then on. <a href="#per-os">Where each OS keeps it</a> is below.
</p>
<CodeBlock caption="shell" code={loginCommands('acme')} />

<Callout title="What that token can do">
	<p>
		The token comes from the reader App, so on GitHub it can list repository metadata and nothing more. On
		PrivateCrates it is your credential for up to 8 hours: it reads your crates, and yanks or publishes where
		you’re allowed. Signing out ends it.
	</p>
</Callout>

<h3 id="per-os">Where the token is kept, on each operating system</h3>
<p>The provider and <code>cargo privatecrates</code> share one store.</p>
<TableScroll label="Where the token is kept, on each operating system">
	<table>
		<thead>
			<tr>
				<th scope="col"><span class="visually-hidden">Detail</span></th>
				<th scope="col">Linux</th>
				<th scope="col">macOS</th>
				<th scope="col">Windows</th>
			</tr>
		</thead>
		<tbody>
			<tr>
				<th scope="row">Prebuilt binary</th>
				<td>x86_64 and aarch64, glibc</td>
				<td>x86_64 and aarch64</td>
				<td>x86_64</td>
			</tr>
			<tr>
				<th scope="row">Otherwise builds from source</th>
				<td>musl (Alpine) and every other target, with <code>cargo install … --locked</code></td>
				<td>—</td>
				<td>ARM64, with <code>cargo install … --locked</code></td>
			</tr>
			<tr>
				<th scope="row">Token kept in</th>
				<td>the Secret Service over D-Bus (GNOME Keyring, KWallet)</td>
				<td>the login Keychain</td>
				<td>Credential Manager</td>
			</tr>
			<tr>
				<th scope="row">Without a keyring</th>
				<td>
					<code>credentials.json</code> in the config directory, readable only by you, with a note on stderr: the
					usual case over SSH, in containers and in WSL
				</td>
				<td><code>credentials.json</code> in the config directory, readable only by you</td>
				<td><code>credentials.json</code> in the config directory, in your own profile</td>
			</tr>
			<tr>
				<th scope="row">Config directory</th>
				<td><code>$XDG_CONFIG_HOME/privatecrates</code>, or <code>~/.config/privatecrates</code></td>
				<td><code>~/.config/privatecrates</code>, or <code>$XDG_CONFIG_HOME/privatecrates</code> when set</td>
				<td><code>%APPDATA%\privatecrates</code>, or <code>$XDG_CONFIG_HOME/privatecrates</code> when set</td>
			</tr>
		</tbody>
	</table>
</TableScroll>
<p>
	The config directory also holds sign-ins still waiting for approval.
	<code>PRIVATECRATES_CREDENTIAL_STORE=file</code> forces the file store, for example in a container where a
	keyring is present but locked, and every keyring failure message names this setting;
	<code>PRIVATECRATES_CREDENTIAL_STORE=keyring</code> forces the keyring, and any other value is an error.
	<code>PRIVATECRATES_CONFIG_DIR</code> moves the config directory, ahead of every other location.
</p>

<h3>4. Make crates publishable</h3>
<p>
	Set <code>publish</code> so a crate can only ever go to your registry, and <code>repository</code> so its first
	publish knows which repository owns it.
</p>
<CodeBlock caption="Cargo.toml" code={publishTarget('acme')} />
<p>
	Then <a href="/docs/ci">set up CI</a> and <a href="/docs/publishing">publish from a tag</a>. After the first
	publish, the <a href="/account">account page</a> offers the <a href="/docs/verify">verifier</a>, which
	checks everything we write to your storage repository.
</p>

<h2 id="other-tokens">Using gh or a personal access token instead</h2>
<p>
	Tokens from <code>gh auth token</code>, and classic or fine-grained personal access tokens, also work
	through Cargo’s <code>cargo:token-from-stdout</code> provider. We recommend the credential provider instead, because
	those tokens are usually far broader than the registry needs. Such a token works once a crate owned by one of
	its repositories exists; until then, a first publish goes through the credential provider or CI.
</p>

<h2 id="limits">GitHub’s limits</h2>
<p>
	Your registry works through two GitHub Apps installed on your organisation, and GitHub gives each
	installation an hourly allowance of API calls: 5,000 to start with, more for large organisations. It is your
	organisation’s own, not shared with other customers. Crate downloads come from GitHub’s file servers and use
	none of it, but the short-lived link to each download does, as do publishing and checking a new token’s
	permissions.
</p>
<p>
	When less than a fifth is left, the <a href="/account">account page</a> and every <code>cargo publish</code> say
	so. If it runs out, downloads and publishing pause until GitHub refills it, at most an hour later; Cargo is told
	when to try again and retries by itself. To use less:
</p>
<ul>
	<li>
		Cache Cargo’s registry between CI runs (<code>~/.cargo/registry</code>, which
		<code>Swatinem/rust-cache</code> does). A fresh runner fetches every crate again; a cached one mostly asks whether
		anything changed, which costs no GitHub calls.
	</li>
	<li>
		Build once and share the artifacts between jobs, rather than every job of a large matrix downloading the
		same crates.
	</li>
</ul>
<p>
	GitHub also limits how quickly releases and commits can be created. A publish makes about four such
	requests, so only very large releases of many crates at once come near it; when they do, the publish is told
	to wait and retry.
</p>

<h2 id="sso">SAML single sign-on</h2>
<p>
	If your organisation enforces SAML SSO, GitHub requires an active SSO session for the token. When it is
	missing, the registry answers with an error saying so and the URL to authorise, rather than a confusing “not
	found”.
</p>
