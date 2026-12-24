// The durable-records check: which tables the migrations leave standing, and how a mismatch with the list reads.
// Run: node --test scripts/check-durable-records.test.js (`pnpm lint` runs it).

import assert from 'node:assert/strict';
import { test } from 'node:test';
import { MIGRATIONS, problems, readMigrations, standingTables } from './check-durable-records.js';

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
	['a comment after a statement is ignored', [['0001.sql', 'select 1; -- then drop table a']], []]
];

for (const [name, files, tables] of cases)
	test(name, () => {
		assert.deepEqual([...standingTables(files.map(([n, text]) => ({ name: n, text })))].sort(), tables);
	});

test('the server migrations leave the two durable tables standing', () => {
	assert.deepEqual([...standingTables(readMigrations(MIGRATIONS))].sort(), [
		'provenance_verdicts',
		'terms_acceptances'
	]);
});

test('a table missing from either side is named', () => {
	const found = problems(new Set(['a', 'b']), ['b', 'c']);
	assert.equal(found.length, 2);
	assert.match(found[0], /lists `c`, but no migration leaves it standing/);
	assert.match(found[1], /migrations leave `a` standing, but .* does not list it/);
});

test('agreeing sides pass', () => {
	assert.deepEqual(problems(new Set(['a']), ['a']), []);
});
