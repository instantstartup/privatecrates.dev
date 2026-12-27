<script lang="ts">
	import { COMPANY, PREVIEW, TERMS_PATH } from '$lib/site';
	import Callout from '$lib/components/Callout.svelte';
	import DraftBanner from '$lib/components/DraftBanner.svelte';
	import LegalMeta from '$lib/components/LegalMeta.svelte';
	import Seo from '$lib/components/Seo.svelte';
	import TableScroll from '$lib/components/TableScroll.svelte';
	import { DPA_DOC } from '$lib/legal/docs';
	import type { TocItem } from '$lib/components/Toc.svelte';
	import TocLayout from '$lib/components/TocLayout.svelte';
	import {
		CONTACT_EMAIL,
		durableRecords,
		personalRecords,
		personalSummary,
		SECURITY_EMAIL,
		storedSummary,
		subprocessors
	} from '$lib/trust';

	// One item each in the personal-data row, which parts its items by semicolons.
	const personalHeld = personalRecords
		.map((record) => `${record.personal}, in the processor’s records`)
		.join('; ');

	const toc: TocItem[] = [
		['parties', '1. Parties'],
		['processing', '2. Processing details'],
		['obligations', '3. Processor obligations'],
		['subprocessors', '4. Subprocessors'],
		['security', '5. Security measures'],
		['breach', '6. Personal data breach'],
		['deletion', '7. Deletion and return'],
		['transfers', '8. International transfers'],
		['general', '9. General']
	];
</script>

<Seo
	title={PREVIEW ? 'Data processing agreement (draft)' : 'Data processing agreement'}
	description={PREVIEW
		? 'Draft template of the PrivateCrates data processing agreement, not yet in force: parties, processing details, subprocessors, security measures, breach notification and deletion.'
		: 'The PrivateCrates data processing agreement: parties, processing details, subprocessors, security measures, breach notification, deletion, and the EU and UK transfer clauses.'}
	path="/legal/dpa"
/>

<div class="page">
	<div class="legal">
		<div class="prose intro">
			<h1>Data processing agreement</h1>
			<DraftBanner />
			{#if PREVIEW}
				<Callout title="A template">
					<p>
						This sets out the structure and the facts of how PrivateCrates processes data. Nobody signs it
						while it is a draft. The facts it relies on are on the <a href="/trust">trust centre</a>.
					</p>
				</Callout>
			{:else}
				<LegalMeta version={DPA_DOC.version} date={DPA_DOC.date} />
				<p class="lede">
					This agreement is part of the <a href={TERMS_PATH}>terms of service</a> and applies whenever an
					admin accepts them for an organisation; nothing needs signing. The facts it relies on are on the
					<a href="/trust">trust centre</a>.
				</p>
			{/if}
		</div>
		<TocLayout {toc}>
			<h2 id="parties">1. Parties</h2>
			<ul>
				<li>
					<strong>The customer</strong>, the controller: the organisation that uses PrivateCrates for its
					GitHub organisation, as named in the order or account.
				</li>
				<li>
					<strong>The processor:</strong>
					{COMPANY.name}, company number {COMPANY.number}, registered in {COMPANY.registeredIn}, of
					{COMPANY.registeredOffice}, which runs PrivateCrates.
				</li>
			</ul>
			<p>
				This agreement forms part of the <a href="/legal/terms">terms of service</a> between them.
			</p>

			<h2 id="processing">2. Processing details</h2>
			<TableScroll label="Processing details">
				<table>
					<tbody>
						<tr>
							<th scope="row">Subject matter</th>
							<td>Running a private Cargo registry for the customer’s GitHub organisation.</td>
						</tr>
						<tr>
							<th scope="row">Duration</th>
							<td>For as long as the customer uses the service, and then until deletion under section 7.</td>
						</tr>
						<tr>
							<th scope="row">Nature and purpose</th>
							<td>
								Authenticating developers and CI through GitHub; checking their access; publishing crate files
								to the customer’s own storage repository; serving the index and downloads; billing.
							</td>
						</tr>
						<tr>
							<th scope="row">Data subjects</th>
							<td>
								Members of the customer’s GitHub organisation and outside collaborators who use the registry;
								the customer’s billing contact.
							</td>
						</tr>
						<tr>
							<th scope="row">Personal data</th>
							<td>
								GitHub logins, names and avatars (shown at sign-in, not stored); organisation membership and
								roles; the GitHub login of each publisher, written into the customer’s repository; the billing
								email address, held by Stripe; {personalHeld}; GitHub tokens, in transit only; client IP
								addresses, in the hosting provider’s HTTP request logs.
							</td>
						</tr>
						<tr>
							<th scope="row">Special categories</th>
							<td>None.</td>
						</tr>
					</tbody>
				</table>
			</TableScroll>

			<h2 id="obligations">3. Processor obligations</h2>
			<ul>
				<li>
					Process personal data only on the customer’s documented instructions, including this agreement.
				</li>
				<li>Ensure that people authorised to process the data are bound by confidentiality.</li>
				<li>Apply the security measures in section 5.</li>
				<li>
					Help the customer respond to data subjects’ requests and meet its obligations on security, breach
					notification and impact assessments, taking into account that the only personal data the service
					stores durably is {personalSummary}.
				</li>
				<li>
					Make available the information needed to show compliance, and allow audits: on 30 days’ written
					notice, at most once a year, at the customer’s cost, answered first with the documents on the trust
					centre and the subprocessors’ own audit reports.
				</li>
			</ul>

			<h2 id="subprocessors">4. Subprocessors</h2>
			<p>
				The customer authorises the subprocessors below. The processor will tell the customer before adding or
				replacing one, at least 30 days before the change, by updating the subprocessor list on the trust
				centre and emailing the customer’s billing email address. The customer may object within that period
				on reasonable data protection grounds; if the processor cannot accommodate the objection, the customer
				may cancel its subscription: it ends with the billing period already paid for, and nothing more is
				charged. Where a subprocessor must be replaced urgently, for example after a failure or a breach, the
				processor may make the change at once and gives notice as soon as it can.{#if !PREVIEW}{' '}
					The processor puts data protection obligations on each subprocessor that are no less protective than this
					agreement, and remains liable to the customer for its subprocessors’ performance of them.{/if}
			</p>
			<TableScroll label="Subprocessors">
				<table class="table-cards">
					<thead>
						<tr>
							<th scope="col">Subprocessor</th><th scope="col">Purpose</th><th scope="col">Location</th>
						</tr>
					</thead>
					<tbody>
						{#each subprocessors as s (s.name)}
							<tr>
								<th scope="row">{s.name}</th><td data-label="Purpose">{s.purpose}</td><td
									data-label="Location"
								>
									{s.location}
								</td>
							</tr>
						{/each}
					</tbody>
				</table>
			</TableScroll>
			<p>
				GitHub stores the customer’s crates in the customer’s own organisation, under the customer’s own
				agreement with GitHub, so for that storage GitHub is the customer’s own processor. GitHub is listed as
				a subprocessor for what the service itself sends it: sign-in and permission checks.
			</p>

			<h2 id="security">5. Security measures</h2>
			<p>
				The measures in force are described on the <a href="/trust#security">trust centre</a>. In summary:
			</p>
			<ul>
				<li>
					No durable storage of registry data or code; in-memory caches keyed by token hashes. The only
					durable records are {storedSummary}.
				</li>
				<li>Tokens never logged, stored or sent anywhere but GitHub’s API.</li>
				<li>Least-privilege GitHub Apps; no repository administration permission.</li>
				<li>HTTPS only with HSTS; an encrypted, <code>HttpOnly</code> session cookie.</li>
				<li>Immutable releases, GitHub-signed provenance and an open-source verifier the customer runs.</li>
				<li>
					Signing keys held in a cloud key management service, which signs for the processor, and the session
					key encrypted by it; other secrets held as encrypted environment variables at the hosting provider,
					with rotation procedures.
				</li>
			</ul>

			<h2 id="breach">6. Personal data breach</h2>
			<p>
				The processor will notify the customer without undue delay after becoming aware of a personal data
				breach affecting the customer’s data, and in any case within 72 hours. Notice goes to the customer’s
				billing email address where there is one, and to any other contact the customer names by email to the
				contact address below. It will describe the breach, the data and people likely affected, the likely
				consequences, and the measures taken or proposed. Service incidents are also posted on the status
				page.
			</p>

			<h2 id="deletion">7. Deletion and return</h2>
			<ul>
				<li>
					<strong>Registry data</strong> (crates, index and settings) is in the customer’s own GitHub repository
					throughout. The customer keeps it, or deletes it, directly; uninstalling the PrivateCrates GitHub Apps
					ends the processor’s access.
				</li>
				<li>
					<strong>Caches</strong> are in memory only and are lost on restart; access caches expire within 5 minutes.
				</li>
				<li>
					<strong>Logs</strong> are kept at the hosting provider alone and deleted within 30 days.
				</li>
				{#each durableRecords as record (record.table)}
					<li><strong>{record.title}</strong> are kept {record.kept}.</li>
				{/each}
				<li>
					<strong>Billing records</strong> at Stripe are kept for as long as tax law requires (6 years in the
					UK).{#if PREVIEW}{' '}
						There are none during the preview.{/if}
				</li>
			</ul>

			<h2 id="transfers">8. International transfers</h2>
			{#if PREVIEW}
				<p>
					The service runs in the European Union, in Railway’s europe-west4 (Netherlands) region. GitHub and
					Cloudflare process data in the United States and elsewhere. Before this agreement comes into force,
					the EU Standard Contractual Clauses and the UK International Data Transfer Addendum will be
					incorporated for transfers from the EU and the UK.
				</p>
			{:else}
				<p>
					The service runs in the European Union, in Railway’s europe-west4 (Netherlands) region, and the
					subprocessors in section 4 process data in the locations listed there. Where personal data the
					processor handles for the customer is transferred out of the European Economic Area or the United
					Kingdom to a country without an adequacy decision, the following are incorporated into this
					agreement by reference, and the customer and the processor enter into them by accepting the terms:
				</p>
				<ul>
					<li>
						<strong>From the EEA:</strong> the Standard Contractual Clauses approved by
						<a href="https://eur-lex.europa.eu/eli/dec_impl/2021/914/oj">
							Commission Implementing Decision (EU) 2021/914
						</a>, Module 2 (controller to processor), with the customer as data exporter and the processor as
						data importer. Clause 7 (the docking clause) applies. Under Clause 9(a), Option 2 (general written
						authorisation) applies, with the notice period in section 4. The option in Clause 11 does not
						apply. Under Clauses 17 and 18, the law and courts are those of Ireland. Annex I is completed by
						sections 1 and 2, Annex II by section 5, and Annex III by the list in section 4. The competent
						supervisory authority is the one Clause 13 identifies for the customer.
					</li>
					<li>
						<strong>From the United Kingdom:</strong> the
						<a
							href="https://ico.org.uk/for-organisations/uk-gdpr-guidance-and-resources/international-transfers/international-data-transfer-agreement-and-guidance/"
						>
							International Data Transfer Addendum to the EU Commission Standard Contractual Clauses
						</a>, version B1.0, issued by the Information Commissioner under section 119A of the Data
						Protection Act 2018. Table 1 is completed by section 1; Table 2 by the Module 2 clauses above;
						Table 3 by sections 2, 4 and 5; and, under Table 4, either party may end the Addendum as its
						Section 19 allows.
					</li>
				</ul>
				<p>
					The processor makes the same transfers onward to its subprocessors under those clauses, or under the
					EU–US Data Privacy Framework and its UK extension where the subprocessor is certified under it. If
					the clauses and this agreement conflict, the clauses win.
				</p>
			{/if}

			<h2 id="general">9. General</h2>
			{#if PREVIEW}
				<p>
					Liability is as in the terms of service. Where this agreement and the terms conflict about personal
					data, this agreement wins. Governing law and jurisdiction are those of the terms of service, which
					will name them at general availability.
				</p>
			{:else}
				<p>
					Liability is as in the terms of service. Where this agreement and the terms conflict about personal
					data, this agreement wins. Apart from the clauses in section 8, which are governed as they say, this
					agreement is governed by the law of England and Wales, and its courts have exclusive jurisdiction.
				</p>
				<p>
					The processor may update this agreement in the same way as the terms, and does not reduce its
					protection of personal data without the customer’s agreement. Earlier versions are available on
					request.
				</p>
			{/if}
			<p>
				Questions about this agreement: <a href="mailto:{CONTACT_EMAIL}">{CONTACT_EMAIL}</a>. Security
				questions:
				<a href="mailto:{SECURITY_EMAIL}">{SECURITY_EMAIL}</a>.
			</p>
		</TocLayout>
	</div>
</div>

<style>
	.legal {
		padding-top: var(--space-10);
	}
	.intro {
		margin-bottom: var(--space-10);
	}
	h1 {
		font-size: var(--text-headline);
	}
</style>
