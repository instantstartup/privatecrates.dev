// Fails when the server's migrations leave standing a table that src/lib/durable-records.json does not list, or the
// list names a table no migration leaves standing. The list mirrors SPEC §10.1, the one statement of what the server
// stores durably, and the website renders it, so a new table cannot ship without being declared there.
//
// Run: node scripts/check-durable-records.js (`pnpm lint` runs it; it needs the whole repository checked out).

import { readdirSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import { argv, exit } from 'node:process';
import { fileURLToPath } from 'node:url';

const MIGRATIONS_URL = new URL('../../crates/privatecrates-server/migrations', import.meta.url);
export const MIGRATIONS = fileURLToPath(MIGRATIONS_URL);
const LIST = fileURLToPath(new URL('../src/lib/durable-records.json', import.meta.url));
const LIST_NAME = 'website/src/lib/durable-records.json';

const STATEMENT = /\b(create|drop)\s+table\s+(?:if\s+(?:not\s+)?exists\s+)?"?(\w+)"?/gi;

/** The tables `sqlFiles` (`{ name, text }`) leave standing when run in name order. */
export function standingTables(sqlFiles) {
	const standing = new Set();
	const ordered = [...sqlFiles].sort((x, y) => (x.name < y.name ? -1 : x.name > y.name ? 1 : 0));
	for (const { text } of ordered) {
		for (const [, verb, table] of text.replace(/--.*$/gm, '').matchAll(STATEMENT)) {
			if (verb.toLowerCase() === 'create') standing.add(table.toLowerCase());
			else standing.delete(table.toLowerCase());
		}
	}
	return standing;
}

function message(table, standing) {
	return standing
		? `durable-records: migrations leave \`${table}\` standing, but ${LIST_NAME} does not list it; add it there and to SPEC §10.1`
		: `durable-records: ${LIST_NAME} lists \`${table}\`, but no migration leaves it standing; remove it there and from SPEC §10.1`;
}

/** One message for each table the migrations and the list disagree on, sorted. */
export function problems(standing, listed) {
	const listedSet = new Set(listed);
	const unlisted = [...standing].filter((table) => !listedSet.has(table));
	const gone = [...listedSet].filter((table) => !standing.has(table));
	return [...unlisted.map((t) => message(t, true)), ...gone.map((t) => message(t, false))].sort();
}

/** The `.sql` files in `dir`, as `{ name, text }`. */
export function readMigrations(dir) {
	return readdirSync(dir)
		.filter((name) => name.endsWith('.sql'))
		.map((name) => ({ name, text: readFileSync(join(dir, name), 'utf8') }));
}

if (import.meta.url === `file://${argv[1]}`) {
	const listed = JSON.parse(readFileSync(LIST, 'utf8')).map((record) => record.table);
	const found = problems(standingTables(readMigrations(MIGRATIONS)), listed);
	for (const problem of found) console.error(problem);
	if (found.length > 0) exit(1);
}
