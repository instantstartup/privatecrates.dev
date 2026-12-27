// The durable-records check: which tables the migrations leave standing, and how a mismatch with the list reads.
// Run: node --test scripts/check-durable-records.test.js (`pnpm lint` runs it).

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import {
	cellProblems,
	handWrittenExceptions,
	handWrittenSummaries,
	markdownProse,
	MIGRATIONS,
	outsideTrustBoundary,
	problems,
	readMigrations,
	readSummarySources,
	rustProse,
	specRows,
	specTables,
	standingTables,
	summaryProblems,
	twoRecords
} from './check-durable-records.js';

const durable = JSON.parse(readFileSync(new URL('../src/lib/durable-records.json', import.meta.url), 'utf8'));
/** Sentences naming two of the records durable-records.json lists, in its words. */
const pattern = twoRecords(durable);

/** Each case: the migrations, and the tables they leave standing. */
const cases = [
	['create adds a table', [['0001.sql', 'create table a (id int);']], ['a']],
	[
		'create then drop leaves nothing',
		[
			['0001.sql', 'create table a (id int);'],
			['0002.sql', 'drop table a;']
		],
		[]
	],
	[
		'files run in name order, not the order given',
		[
			['0002.sql', 'drop table a;'],
			['0001.sql', 'create table a (id int);']
		],
		[]
	],
	[
		'if (not) exists and upper case',
		[
			['0001.sql', 'CREATE TABLE IF NOT EXISTS A (id int);\ncreate table b (id int);'],
			['0002.sql', 'Drop Table If Exists b;']
		],
		['a']
	],
	['a quoted name', [['0001.sql', 'create table "a" (id int);']], ['a']],
	['a commented-out create is ignored', [['0001.sql', '-- create table a (id int);\nselect 1;']], []],
	['a comment after a statement is ignored', [['0001.sql', 'select 1; -- then drop table a']], []],
	['a block comment is ignored', [['0001.sql', '/* old:\ncreate table a (id int);\n*/ select 1;']], []],
	['an unlogged table is durable', [['0001.sql', 'create unlogged table a (id int);']], ['a']],
	[
		'a temporary table is not',
		[['0001.sql', 'create temp table a (id int);\ncreate global temporary table b (id int);']],
		[]
	]
];

for (const [name, files, tables] of cases)
	test(name, () => {
		assert.deepEqual([...standingTables(files.map(([n, text]) => ({ name: n, text })))].sort(), tables);
	});

test('the server migrations leave the five durable tables standing', () => {
	assert.deepEqual([...standingTables(readMigrations(MIGRATIONS))].sort(), [
		'index_heads',
		'provenance_verdicts',
		'slug_holders',
		'storage_repositories',
		'terms_acceptances'
	]);
});

test('a table missing from either side of each list is named', () => {
	const lists = [
		{ name: 'one', tables: new Set(['b', 'c']) },
		{ name: 'two', tables: new Set(['a', 'b']) }
	];
	assert.deepEqual(problems(new Set(['a', 'b']), lists), [
		'durable-records: migrations leave `a` standing, but one does not list it; add it there',
		'durable-records: one lists `c`, but no migration leaves it standing; remove it there'
	]);
});

test('agreeing lists pass', () => {
	assert.deepEqual(problems(new Set(['a']), [{ name: 'one', tables: new Set(['a']) }]), []);
});

test('the SPEC table is read from its first column, up to its end', () => {
	const spec = [
		'| Table | Before the section |',
		'| `z` | not read |',
		'### 10.1 Trust boundary',
		'| Table | What | Kept | Personal data |',
		'|---|---|---|---|',
		'| `a` | the `x` column | a while | no |',
		'| `B` | more | ever | yes: an ID |',
		'',
		'| `c` | another table | never | no |'
	].join('\n');
	assert.deepEqual([...specTables(spec)].sort(), ['a', 'b']);
	assert.deepEqual(
		specRows(spec),
		new Map([
			['a', { personal: 'no', kept: 'a while' }],
			['b', { personal: 'yes: an ID', kept: 'ever' }]
		])
	);
});

test('a SPEC table without a Kept column fails loudly', () => {
	const spec = '### 10.1 Trust boundary\n| Table | Personal data |\n|---|---|\n| `a` | no |';
	assert.throws(() => specRows(spec), /§10.1's table has no column headed "Kept"; add it/);
});

const record = (table, personal, kept) => ({
	table,
	mentions: ['x'],
	title: 'T',
	detail: 'D.',
	personal,
	kept,
	onDeletionRequest: personal === null ? null : 'Kept.'
});
const rows = (...entries) => new Map(entries.map(([t, personal, kept]) => [t, { personal, kept }]));

/** Each case: SPEC's rows, the JSON's records, and the problems found. */
const cellCases = [
	[
		'equal cells pass, apostrophes either way',
		rows(['a', "yes: a person's ID", 'ever'], ['b', 'no: names nobody', 'a while']),
		[record('a', 'a person’s ID', 'ever'), record('b', null, 'a while')],
		[]
	],
	[
		'a Kept cell that differs',
		rows(['a', 'no', 'a while']),
		[record('a', null, 'ever')],
		[
			"durable-records: SPEC.md §10.1's Kept cell for `a` differs from src/lib/durable-records.json; make them the same"
		]
	],
	[
		'a yes cell where the JSON has no personal data',
		rows(['a', 'yes: an ID', 'ever']),
		[record('a', null, 'ever')],
		[
			"durable-records: SPEC.md §10.1's Personal data cell for `a` differs from src/lib/durable-records.json; make them the same"
		]
	],
	[
		'a no cell where the JSON has personal data',
		rows(['a', 'no', 'ever']),
		[record('a', 'an ID', 'ever')],
		[
			"durable-records: SPEC.md §10.1's Personal data cell for `a` differs from src/lib/durable-records.json; make them the same"
		]
	],
	[
		'a yes cell naming other personal data',
		rows(['a', 'yes: a login', 'ever']),
		[record('a', 'an ID', 'ever')],
		[
			"durable-records: SPEC.md §10.1's Personal data cell for `a` differs from src/lib/durable-records.json; make them the same"
		]
	],
	[
		'an entry missing the fields the pages render',
		rows(),
		[{ table: 'a', personal: null, onDeletionRequest: null }],
		[
			"durable-records: src/lib/durable-records.json's `a` has no `detail`; add it",
			"durable-records: src/lib/durable-records.json's `a` has no `kept`; add it",
			"durable-records: src/lib/durable-records.json's `a` has no `mentions`; add the words that name it in prose",
			"durable-records: src/lib/durable-records.json's `a` has no `title`; add it"
		]
	],
	[
		'personal data without a reason it is kept after a deletion request',
		rows(),
		[
			{ ...record('a', 'an ID', 'ever'), onDeletionRequest: null },
			{ ...record('b', 'a login', 'ever'), onDeletionRequest: undefined }
		],
		[
			'durable-records: `a` holds personal data but has no onDeletionRequest in src/lib/durable-records.json; say why it is kept after a deletion request',
			'durable-records: `b` holds personal data but has no onDeletionRequest in src/lib/durable-records.json; say why it is kept after a deletion request'
		]
	],
	[
		'a reason it is kept where it holds no personal data',
		rows(),
		[{ ...record('a', null, 'ever'), onDeletionRequest: 'Kept.' }],
		[
			'durable-records: `a` holds no personal data, so its onDeletionRequest in src/lib/durable-records.json must be null; set it to null'
		]
	]
];

for (const [name, specRowsOf, records, found] of cellCases)
	test(`SPEC cells against the JSON: ${name}`, () => {
		assert.deepEqual(cellProblems(specRowsOf, records), found);
	});

/** Each case: a SPEC whose §10.1 has no `| Table |` table, though another section does. */
const withoutTable = [
	['a table before the section', '| Table | elsewhere |\n### 10.1 Trust boundary\n| Threat | Outcome |'],
	[
		'a table in a later section',
		'### 10.1 Trust boundary\n| Threat | Outcome |\n### 10.2 Next\n| Table | What |\n|---|---|\n| `z` | not §10.1 |'
	]
];

for (const [name, spec] of withoutTable) {
	test(`a SPEC without the table fails loudly: ${name}`, () => {
		assert.throws(() => specTables(spec), /§10.1 has no table whose first column is headed "Table"/);
	});
}

/** Each case: a text, and the lines where it names durable records by hand. */
const summaries = [
	['terms, then provenance', 'We keep terms acceptances and provenance fingerprints.', [1]],
	['provenance, then terms', 'One line.\nWe keep provenance fingerprints and terms acceptances.', [2]],
	['table names', '`terms_acceptances` and `provenance_verdicts` are kept in Postgres.', [1]],
	['table names, provenance first', 'every table (`provenance_verdicts`, `terms_acceptances`)', [1]],
	['who accepted our terms', 'a record of who accepted our terms, and fingerprints of provenance', [1]],
	['across lines and tags', '<p>\nwho accepted the terms\n<br /> and who holds each registry name.', [2]],
	['a dot inside a word', 'who accepted our terms (`docs/x.md`) and provenance fingerprints', [1]],
	['one record alone', '<h3>Stored: terms acceptances</h3>\n<p>We record the admin’s login.</p>', []],
	['two sentences', 'Terms acceptances. Provenance fingerprints.', []],
	['a registry name beside the terms', 'Pick the registry name once an admin accepted the terms.', []],
	[
		'a pair without terms',
		"which organisation holds each slug, and which repository holds each organisation's crates",
		[1]
	],
	['index heads and slug holders by table name', '`index_heads` and `slug_holders` are per tenant', [1]],
	['one record named twice', '`index_heads` keeps the blob sha the registry last wrote', []],
	['a fingerprint keying index heads', '`index_heads` rows are keyed by a fingerprint.', []],
	[
		'storage repository alone beside a registry name',
		'Choose the registry name; the storage repository holds the crates.',
		[]
	]
];

for (const [name, text, lines] of summaries)
	test(`hand-written summaries, ${lines.length > 0 ? 'found' : 'passes'}: ${name}`, () => {
		assert.deepEqual(handWrittenSummaries(text, pattern), lines);
	});

test('every two distinct records named by their tables are found, in either order', () => {
	for (const a of durable)
		for (const b of durable.filter((other) => other !== a))
			assert.deepEqual(
				handWrittenSummaries(`\`${a.table}\` and \`${b.table}\`.`, pattern),
				[1],
				`${a.table}, ${b.table}`
			);
});

test('a mention that is not a pattern fails loudly, naming its record', () => {
	assert.throws(
		() => twoRecords([{ table: 'a', mentions: ['('] }]),
		/`a`'s mention `\(` is not a valid pattern/
	);
});

/** Each case: a text, and the lines where it says by hand why a record is kept after a deletion request. */
const exceptions = [
	['a deletion exception by hand', '<p>\nIt is kept even after a deletion request.', [2]],
	['a deletion request alone', 'We delete your data on a deletion request.', []]
];

for (const [name, text, lines] of exceptions)
	test(`hand-written deletion exceptions, ${lines.length > 0 ? 'found' : 'passes'}: ${name}`, () => {
		assert.deepEqual(handWrittenExceptions(text), lines);
	});

test('a SPEC summary inside §10.1 passes, and the same summary outside it is found', () => {
	const summary = 'We store terms acceptances and provenance fingerprints.';
	const inside = ['### 10.1 Trust boundary', summary, '### 10.2 Next', 'Other text.'].join('\n');
	const outside = ['## 1. Purpose', summary, '### 10.1 Trust boundary', 'The table.'].join('\n');
	assert.deepEqual(handWrittenSummaries(outsideTrustBoundary(inside), pattern), []);
	assert.deepEqual(handWrittenSummaries(outsideTrustBoundary(outside), pattern), [2]);
});

test('a fenced command naming two tables passes, and the same words in prose after it are found', () => {
	const command = "psql -c 'delete from slug_holders;' -c 'delete from index_heads;'";
	const text = ['Run', '', '```sh', command, '```', '', `Then ${command}`].join('\n');
	assert.deepEqual(handWrittenSummaries(markdownProse(text), pattern), [7]);
	assert.equal(markdownProse(text).split('\n').length, text.split('\n').length);
});

test('a fence closes only on its own character, at least as long, and one left open runs to the end', () => {
	const text = ['~~~~', '```', '~~~ not a close', '~~~~~', 'prose', '```rust', 'code'].join('\n');
	assert.equal(markdownProse(text), ['.', '.', '.', '.', 'prose', '.', '.'].join('\n'));
});

test('a hand-written summary is named by file and line', () => {
	const found = summaryProblems(
		[{ name: 'docs/a.md', text: 'x\nterms acceptances and provenance' }],
		durable
	);
	assert.deepEqual(found, [
		'durable-records: docs/a.md:2 names durable records by hand; render them from src/lib/durable-records.json (or point at SPEC §10.1)'
	]);
});

test('a hand-written deletion exception is named by file and line, with its own fix, in line order', () => {
	const text = 'kept after a deletion request\nterms acceptances and provenance';
	assert.deepEqual(summaryProblems([{ name: 'docs/a.md', text }], durable), [
		'durable-records: docs/a.md:1 says by hand why a durable record is kept after a deletion request; render the record’s onDeletionRequest from src/lib/durable-records.json',
		'durable-records: docs/a.md:2 names durable records by hand; render them from src/lib/durable-records.json (or point at SPEC §10.1)'
	]);
});

test('rustProse keeps comments and strings and blanks code, line for line', () => {
	const src = [
		'let terms_acceptances = provenance;',
		'// terms acceptances and provenance',
		'fn g() {',
		'    let s = "a \\" terms acceptances and provenance";',
		'    let r = r#"terms acceptances and "provenance"#;',
		"    let q = '\"'; let terms_acceptances = provenance;",
		'}',
		"fn f<'a>(x: &'a str) { terms_acceptances(provenance) }",
		'/* a "quote and',
		'   terms acceptances and provenance */',
		'let b = b"terms acceptances and provenance";',
		'let done = 1;'
	].join('\n');
	assert.deepEqual(handWrittenSummaries(rustProse(src), pattern), [2, 4, 5, 10, 11]);
	assert.equal(rustProse(src).split('\n').length, src.split('\n').length);
});

test('rustProse ends a sentence at the code between two strings', () => {
	const src = 'query("delete from slug_holders").run();\nquery("delete from index_heads").run();';
	assert.deepEqual(handWrittenSummaries(rustProse(src), pattern), []);
	assert.deepEqual(handWrittenSummaries(src, pattern), [1]);
});

test('the website, the legal pages included, SPEC.md, docs and the Rust under crates/ name no durable records by hand', () => {
	const sources = readSummarySources();
	const names = sources.map((source) => source.name);
	for (const page of ['dpa', 'privacy', 'terms'])
		assert.ok(names.includes(`website/src/routes/legal/${page}/+page.svelte`), page);
	assert.ok(names.includes('crates/privatecrates-server/src/lib.rs'));
	assert.deepEqual(summaryProblems(sources, durable), []);
});

test('the sources include the documents under docs/ subdirectories', () => {
	const names = readSummarySources().map((source) => source.name);
	for (const doc of ['docs/launch/journeys.md', 'docs/agents/worker.md']) assert.ok(names.includes(doc), doc);
});

test('SPEC.md lists the five durable tables', () => {
	const spec = readFileSync(new URL('../../SPEC.md', import.meta.url), 'utf8');
	assert.deepEqual([...specTables(spec)].sort(), [
		'index_heads',
		'provenance_verdicts',
		'slug_holders',
		'storage_repositories',
		'terms_acceptances'
	]);
});

test("SPEC.md's Personal data and Kept cells say what durable-records.json says", () => {
	const spec = readFileSync(new URL('../../SPEC.md', import.meta.url), 'utf8');
	assert.deepEqual(cellProblems(specRows(spec), durable), []);
});
