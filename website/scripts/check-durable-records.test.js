// The durable-records check: which tables the migrations leave standing, and how a mismatch with the list reads.
// Run: node --test scripts/check-durable-records.test.js (`pnpm lint` runs it).

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { MIGRATIONS, problems, readMigrations, specTables, standingTables } from './check-durable-records.js';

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

test('the server migrations leave the three durable tables standing', () => {
	assert.deepEqual([...standingTables(readMigrations(MIGRATIONS))].sort(), [
		'provenance_verdicts',
		'slug_holders',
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
		'| Table | What |',
		'|---|---|',
		'| `a` | the `x` column |',
		'| `B` | more |',
		'',
		'| `c` | another table |'
	].join('\n');
	assert.deepEqual([...specTables(spec)].sort(), ['a', 'b']);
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

test('SPEC.md lists the three durable tables', () => {
	const spec = readFileSync(new URL('../../SPEC.md', import.meta.url), 'utf8');
	assert.deepEqual([...specTables(spec)].sort(), [
		'provenance_verdicts',
		'slug_holders',
		'terms_acceptances'
	]);
});
