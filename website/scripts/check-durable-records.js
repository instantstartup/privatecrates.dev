// Fails unless three lists of the server's durable tables agree: the tables the server's migrations leave standing,
// the table in SPEC §10.1 (the one statement of what the server stores durably), and src/lib/durable-records.json,
// which the website renders. A new table cannot ship without being declared in both.
//
// It also fails on a sentence elsewhere (the website's source, SPEC.md outside §10.1, docs/*.md) that names two of
// the records together by hand: such a summary falls behind the list when a table is added. Pages render the list
// from durable-records.json; documents point at SPEC §10.1.
//
// Run: node scripts/check-durable-records.js (`pnpm lint` runs it; it needs the whole repository checked out).

import { readdirSync, readFileSync, realpathSync } from 'node:fs';
import { join } from 'node:path';
import { argv, exit } from 'node:process';
import { fileURLToPath } from 'node:url';

const MIGRATIONS_URL = new URL('../../crates/privatecrates-server/migrations', import.meta.url);
export const MIGRATIONS = fileURLToPath(MIGRATIONS_URL);
const SPEC = fileURLToPath(new URL('../../SPEC.md', import.meta.url));
const LIST = fileURLToPath(new URL('../src/lib/durable-records.json', import.meta.url));
const ROOT = fileURLToPath(new URL('../..', import.meta.url));

/** The `### 10.1` section of SPEC.md's `lines`: `start` is its heading's index (-1 when absent), `end` the next heading's. */
function trustBoundary(lines) {
	const start = lines.findIndex((line) => line.startsWith('### 10.1 '));
	const next = lines.findIndex((line, i) => start >= 0 && i > start && line.startsWith('#'));
	return { start, end: next < 0 ? lines.length : next };
}

/** Temporary tables are matched so that they can be left out: they are not durable. */
const STATEMENT =
	/\b(create|drop)\s+(?:(?:global|local)\s+)?(temp\s+|temporary\s+|unlogged\s+)?table\s+(?:if\s+(?:not\s+)?exists\s+)?"?(\w+)"?/gi;

/** `sql` without its block and line comments. */
function uncommented(sql) {
	return sql.replace(/\/\*[\s\S]*?\*\//g, ' ').replace(/--.*$/gm, '');
}

/** The tables `sqlFiles` (`{ name, text }`) leave standing when run in name order. */
export function standingTables(sqlFiles) {
	const standing = new Set();
	const ordered = [...sqlFiles].sort((x, y) => (x.name < y.name ? -1 : x.name > y.name ? 1 : 0));
	for (const { text } of ordered) {
		for (const [, verb, kind, table] of uncommented(text).matchAll(STATEMENT)) {
			if (/^temp/i.test(kind ?? '')) continue;
			if (verb.toLowerCase() === 'create') standing.add(table.toLowerCase());
			else standing.delete(table.toLowerCase());
		}
	}
	return standing;
}

/**
 * The tables named in the first column of SPEC §10.1's table: the backticked names in the rows after the first
 * `| Table |` header in the `### 10.1` section, up to the first line that is not a row. Throws when the section
 * has no such header, whatever later sections hold.
 */
export function specTables(markdown) {
	const lines = markdown.split('\n');
	const { start: section, end } = trustBoundary(lines);
	const body = section < 0 ? [] : lines.slice(section + 1, end);
	const found = body.findIndex((line) => /^\|\s*Table\s*\|/.test(line));
	const header = found < 0 ? -1 : section + 1 + found;
	if (header < 0) throw new Error('SPEC.md §10.1 has no table whose first column is headed "Table"');
	const tables = new Set();
	for (const line of lines.slice(header + 1)) {
		if (!line.startsWith('|')) break;
		const name = /^\|\s*`(\w+)`\s*\|/.exec(line);
		if (name) tables.add(name[1].toLowerCase());
	}
	return tables;
}

function message(table, list, standing) {
	return standing
		? `durable-records: migrations leave \`${table}\` standing, but ${list} does not list it; add it there`
		: `durable-records: ${list} lists \`${table}\`, but no migration leaves it standing; remove it there`;
}

/**
 * One message for each table a list and the migrations disagree on, sorted. `lists` is `[{ name, tables }]`, each
 * name as a reader finds the list.
 */
export function problems(standing, lists) {
	const found = [];
	for (const { name, tables } of lists) {
		for (const table of standing) {
			if (!tables.has(table)) found.push(message(table, name, true));
		}
		for (const table of tables) {
			if (!standing.has(table)) found.push(message(table, name, false));
		}
	}
	return found.sort();
}

/** The `.sql` files in `dir`, as `{ name, text }`. */
export function readMigrations(dir) {
	return readdirSync(dir)
		.filter((name) => name.endsWith('.sql'))
		.map((name) => ({ name, text: readFileSync(join(dir, name), 'utf8') }));
}

/** `markdown` with SPEC §10.1's lines blanked, the list's own place, so that every other line keeps its number. */
export function outsideTrustBoundary(markdown) {
	const lines = markdown.split('\n');
	const { start, end } = trustBoundary(lines);
	return lines.map((line, i) => (start >= 0 && i >= start && i < end ? '' : line)).join('\n');
}

/** A record is named in prose or by its table's name. */
const TERMS = String.raw`terms[ _]acceptances?|accepted (?:our|the) terms`;
/** "Registry name" alone is not enough: setup steps name it beside accepting the terms. */
const OTHERS = String.raw`provenance|fingerprints?|holds? each registry name|slug[ _]holders?`;
/** Within one sentence: any character but a full stop that ends one, which a space or the text's end follows. */
const SAME_SENTENCE = String.raw`(?:[^.]|\.(?=\S)){0,160}?`;
const TWO_RECORDS = new RegExp(
	`(?:${TERMS})${SAME_SENTENCE}(?:${OTHERS})|(?:${OTHERS})${SAME_SENTENCE}(?:${TERMS})`,
	'gi'
);

/** The numbers (from 1, ascending) of the lines of `text` where a sentence naming two durable records starts. */
export function handWrittenSummaries(text) {
	const lines = new Set();
	for (const match of text.matchAll(TWO_RECORDS)) lines.add(text.slice(0, match.index).split('\n').length);
	return [...lines].sort((a, b) => a - b);
}

/**
 * The texts that must not name the durable records by hand, as `{ name, text }`, each name from the repository's root:
 * the website's `.svelte` and `.ts` sources, SPEC.md outside §10.1, and the top-level docs.
 */
export function readSummarySources() {
	const read = (name) => ({ name, text: readFileSync(join(ROOT, name), 'utf8') });
	const website = readdirSync(join(ROOT, 'website/src'), { recursive: true })
		.filter((name) => /\.(svelte|ts)$/.test(name))
		// The legal pages (DPA, privacy notice) still word their own lists of personal data; they move onto the list in
		// a change of their own.
		.filter((name) => !name.startsWith('routes/legal/'))
		.map((name) => read(`website/src/${name}`));
	const docs = readdirSync(join(ROOT, 'docs'))
		.filter((name) => name.endsWith('.md'))
		.map((name) => read(`docs/${name}`));
	const spec = { name: 'SPEC.md', text: outsideTrustBoundary(readFileSync(SPEC, 'utf8')) };
	return [...website, spec, ...docs];
}

const SUMMARY_FIX =
	'names durable records by hand; render them from src/lib/durable-records.json (or point at SPEC §10.1)';

/** One message for each hand-written summary in `sources` (`{ name, text }`), in the order given. */
export function summaryProblems(sources) {
	return sources.flatMap(({ name, text }) =>
		handWrittenSummaries(text).map((line) => `durable-records: ${name}:${line} ${SUMMARY_FIX}`)
	);
}

if (fileURLToPath(import.meta.url) === realpathSync(argv[1])) {
	const json = JSON.parse(readFileSync(LIST, 'utf8')).map((record) => record.table.toLowerCase());
	const lists = [
		{ name: 'SPEC.md §10.1', tables: specTables(readFileSync(SPEC, 'utf8')) },
		{ name: 'website/src/lib/durable-records.json', tables: new Set(json) }
	];
	const found = [
		...problems(standingTables(readMigrations(MIGRATIONS)), lists),
		...summaryProblems(readSummarySources())
	];
	for (const problem of found) console.error(problem);
	if (found.length > 0) exit(1);
}
