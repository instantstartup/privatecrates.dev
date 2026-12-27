// Fails unless three lists of the server's durable tables agree: the tables the server's migrations leave standing,
// the table in SPEC §10.1 (the one statement of what the server stores durably), and src/lib/durable-records.json,
// which the website renders. A new table cannot ship without being declared in both. SPEC's "Personal data" and
// "Kept" cells must also say what the JSON's `personal` and `kept` say, since the legal pages render those, and each
// entry holding personal data must say why it is kept after a deletion request (`onDeletionRequest`).
//
// It also fails on a sentence elsewhere (the website's source, SPEC.md outside §10.1, the Markdown under docs/, and
// the comments and strings of the Rust under crates/) that names two of the records together by hand, or says by hand
// why one is kept after a deletion request: such a sentence falls behind the list when a table is added. A record is
// named by its table's name or by one of its `mentions` in durable-records.json, so every record listed there is
// covered. Pages render the list from durable-records.json; documents and code point at SPEC §10.1. Only prose is
// read: Markdown's fenced code blocks (a command must name the tables it acts on) and Rust outside its comments and
// strings are not.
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

/** A Markdown table row's cells, trimmed. */
function cells(line) {
	return line
		.split('|')
		.slice(1, -1)
		.map((cell) => cell.trim());
}

/**
 * SPEC §10.1's table, as a Map from each table's name to its `{ personal, kept }` cells: the rows after the first
 * `| Table |` header in the `### 10.1` section, up to the first line that is not a row, each named by the backticked
 * name in its first column and its cells read by their headers. Throws when the section has no such header, whatever
 * later sections hold, or when the header has no "Personal data" or "Kept" column.
 */
export function specRows(markdown) {
	const lines = markdown.split('\n');
	const { start: section, end } = trustBoundary(lines);
	const body = section < 0 ? [] : lines.slice(section + 1, end);
	const found = body.findIndex((line) => /^\|\s*Table\s*\|/.test(line));
	const header = found < 0 ? -1 : section + 1 + found;
	if (header < 0) throw new Error('SPEC.md §10.1 has no table whose first column is headed "Table"');
	const headings = cells(lines[header]);
	const column = (heading) => {
		const index = headings.indexOf(heading);
		if (index < 0) throw new Error(`SPEC.md §10.1's table has no column headed "${heading}"; add it`);
		return index;
	};
	const [personal, kept] = [column('Personal data'), column('Kept')];
	const rows = new Map();
	for (const line of lines.slice(header + 1)) {
		if (!line.startsWith('|')) break;
		const row = cells(line);
		const name = /^`(\w+)`$/.exec(row[0] ?? '');
		if (name) rows.set(name[1].toLowerCase(), { personal: row[personal] ?? '', kept: row[kept] ?? '' });
	}
	return rows;
}

/** The tables named in the first column of SPEC §10.1's table (see `specRows`). */
export function specTables(markdown) {
	return new Set(specRows(markdown).keys());
}

/** SPEC.md writes straight apostrophes, the website typographic ones; they read the same. */
function plain(text) {
	return text.replaceAll('’', "'");
}

const CELL_FIX = 'differs from src/lib/durable-records.json; make them the same';

/**
 * One message, sorted, for each of SPEC §10.1's "Personal data" and "Kept" cells (`rows`, from `specRows`) that does
 * not say what durable-records.json's entry (`records`) says, for each entry lacking a field the pages render, and
 * for each entry whose `onDeletionRequest` is not a sentence when it holds personal data, or not null when it holds
 * none. A "Personal data" cell is "yes: " and the entry's `personal`, or begins "no" when that is null. Tables only one
 * side lists are left to `problems`.
 */
export function cellProblems(rows, records) {
	const found = [];
	for (const record of records) {
		for (const field of ['title', 'detail', 'kept']) {
			if (typeof record[field] !== 'string' || record[field] === '')
				found.push(
					`durable-records: src/lib/durable-records.json's \`${record.table}\` has no \`${field}\`; add it`
				);
		}
		if (!mentionsOf(record))
			found.push(
				`durable-records: src/lib/durable-records.json's \`${record.table}\` has no \`mentions\`; add the words that name it in prose`
			);
		const exception = record.onDeletionRequest;
		if (typeof record.personal === 'string' && (typeof exception !== 'string' || exception === ''))
			found.push(
				`durable-records: \`${record.table}\` holds personal data but has no onDeletionRequest in src/lib/durable-records.json; say why it is kept after a deletion request`
			);
		if (record.personal === null && exception !== null)
			found.push(
				`durable-records: \`${record.table}\` holds no personal data, so its onDeletionRequest in src/lib/durable-records.json must be null; set it to null`
			);
		const row = rows.get(record.table.toLowerCase());
		if (!row) continue;
		const personal =
			record.personal === null
				? /^no\b/.test(row.personal)
				: plain(row.personal) === plain(`yes: ${record.personal}`);
		if (!personal)
			found.push(`durable-records: SPEC.md §10.1's Personal data cell for \`${record.table}\` ${CELL_FIX}`);
		if (typeof record.kept === 'string' && plain(row.kept) !== plain(record.kept))
			found.push(`durable-records: SPEC.md §10.1's Kept cell for \`${record.table}\` ${CELL_FIX}`);
	}
	return found.sort();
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

/** A Markdown code fence's opening or closing line: its run of backticks or tildes (group 1), then its info string. */
const FENCE = /^\s*(`{3,}|~{3,})(.*)$/;

/**
 * `markdown` with each fenced code block, its fences included, replaced line for line by a lone full stop, so that a
 * command naming tables is not read as prose, prose either side of it is not read as one sentence, and every line keeps
 * its number. A fence closes on a line of the same character, at least as long, with nothing after it; a fence left
 * open runs to the end.
 */
export function markdownProse(markdown) {
	let open = null;
	return markdown
		.split('\n')
		.map((line) => {
			const fence = FENCE.exec(line);
			if (open === null) {
				if (fence === null) return line;
				open = fence[1];
			} else if (
				fence !== null &&
				fence[1][0] === open[0] &&
				fence[1].length >= open.length &&
				fence[2].trim() === ''
			) {
				open = null;
			}
			return '.';
		})
		.join('\n');
}

/**
 * A Rust comment or string (group 1, kept), or a char literal or a lifetime's quote (code). Matching a char literal
 * whole keeps `'"'` from opening a string; a quote no char literal starts is a lifetime's. A byte string's `b` is
 * left to the code around it, which is blanked.
 */
const RUST_TEXT =
	/(\/\/[^\n]*|\/\*[\s\S]*?(?:\*\/|$)|r(#*)"[\s\S]*?"\2|"(?:\\[\s\S]|[^\\"])*"?)|'(?:\\(?:u\{[0-9a-fA-F]+\}|.)|[^\\'\n])'|'/g;

/**
 * `source`, Rust, with every character outside a comment or string literal replaced by a space and newlines kept, so
 * that identifiers are not read as prose and every line keeps its number. Code between two literals also ends a
 * sentence, so that separate strings (two queries, say) are not read as one. Comments and strings are kept whole,
 * their delimiters included; nested block comments are not tracked.
 */
export function rustProse(source) {
	const blank = (code) => (/\S/.test(code) ? '. ' : '') + code.replace(/[^\n]/g, ' ');
	let out = '';
	let end = 0;
	for (const match of source.matchAll(RUST_TEXT)) {
		const text = match[1] === undefined ? blank(match[0]) : match[0];
		out += blank(source.slice(end, match.index)) + text;
		end = match.index + match[0].length;
	}
	return out + blank(source.slice(end));
}

/** A record's `mentions` when they are a non-empty list of strings, else null. */
function mentionsOf(record) {
	const { mentions } = record;
	const valid =
		Array.isArray(mentions) && mentions.length > 0 && mentions.every((m) => typeof m === 'string');
	return valid ? mentions : null;
}

/** Within one sentence: any character but a full stop that ends one, which a space or the text's end follows. */
const SAME_SENTENCE = String.raw`(?:[^.]|\.(?=\S)){0,160}?`;

/**
 * A pattern (global, any case) matching a sentence that names one of `records` and then another: each is named by its
 * table's name, `_` read as a space too and its plural's `s` optional, or by one of its `mentions`. Throws naming the
 * record when a mention is not a valid pattern.
 */
export function twoRecords(records) {
	const named = records.map((record) => {
		const table = record.table.replace(/s$/, '').replaceAll('_', '[ _]') + 's?';
		const mentions = mentionsOf(record) ?? [];
		for (const mention of mentions) {
			try {
				RegExp(mention);
			} catch (e) {
				throw new Error(
					`durable-records: \`${record.table}\`'s mention \`${mention}\` is not a valid pattern: ${e.message}`,
					{ cause: e }
				);
			}
		}
		return `(?:${[table, ...mentions].join('|')})`;
	});
	const pairs = named.flatMap((first, i) =>
		named.filter((_, j) => j !== i).map((second) => `${first}${SAME_SENTENCE}${second}`)
	);
	return new RegExp(pairs.join('|'), 'gi');
}

/** Why a record is kept after a deletion request is its `onDeletionRequest`, which pages render. */
const DELETION_EXCEPTION = /after a deletion request/gi;

/** The numbers (from 1, ascending) of the lines of `text` where a match of `pattern` (global) starts. */
function linesMatching(text, pattern) {
	const lines = new Set();
	for (const match of text.matchAll(pattern)) lines.add(text.slice(0, match.index).split('\n').length);
	return [...lines].sort((a, b) => a - b);
}

/**
 * The numbers (from 1, ascending) of the lines of `text` where a sentence naming two durable records starts, as
 * `pattern` (from `twoRecords`) finds them.
 */
export function handWrittenSummaries(text, pattern) {
	return linesMatching(text, pattern);
}

/**
 * The numbers (from 1, ascending) of the lines of `text` that say by hand why a record is kept after a deletion
 * request.
 */
export function handWrittenExceptions(text) {
	return linesMatching(text, DELETION_EXCEPTION);
}

/**
 * The `.rs` files under `dir` (from the repository's root), named from the root with `/`, never descending into a
 * build directory (`target`, `node_modules`), which can hold far more files than the sources.
 */
function rustFiles(dir) {
	return readdirSync(join(ROOT, dir), { withFileTypes: true }).flatMap((entry) => {
		const path = `${dir}/${entry.name}`;
		if (entry.isDirectory()) return ['target', 'node_modules'].includes(entry.name) ? [] : rustFiles(path);
		return entry.isFile() && entry.name.endsWith('.rs') ? [path] : [];
	});
}

/**
 * The texts that must not name the durable records by hand, as `{ name, text }`, each name from the repository's root:
 * the website's `.svelte` and `.ts` sources, SPEC.md outside §10.1 and the Markdown under docs/ outside their fenced
 * code blocks, and the comments and strings of the `.rs` files under crates/ (build directories left out).
 */
export function readSummarySources() {
	const read = (name) => ({ name, text: readFileSync(join(ROOT, name), 'utf8') });
	const website = readdirSync(join(ROOT, 'website/src'), { recursive: true })
		.filter((name) => /\.(svelte|ts)$/.test(name))
		.map((name) => read(`website/src/${name}`));
	const docs = readdirSync(join(ROOT, 'docs'), { recursive: true })
		.filter((name) => name.endsWith('.md'))
		.map((name) => read(`docs/${name}`))
		.map(({ name, text }) => ({ name, text: markdownProse(text) }));
	const spec = { name: 'SPEC.md', text: markdownProse(outsideTrustBoundary(readFileSync(SPEC, 'utf8'))) };
	const rustNames = rustFiles('crates').sort();
	const rust = rustNames.map((name) => ({ name, text: rustProse(read(name).text) }));
	return [...website, spec, ...docs, ...rust];
}

const SUMMARY_FIX =
	'names durable records by hand; render them from src/lib/durable-records.json (or point at SPEC §10.1)';

const EXCEPTION_FIX =
	'says by hand why a durable record is kept after a deletion request; render the record’s onDeletionRequest from src/lib/durable-records.json';

/**
 * One message for each hand-written summary of `records` or deletion exception in `sources` (`{ name, text }`), in
 * the order given, and by line within each.
 */
export function summaryProblems(sources, records) {
	const pattern = twoRecords(records);
	return sources.flatMap(({ name, text }) =>
		[
			...handWrittenSummaries(text, pattern).map((line) => ({ line, fix: SUMMARY_FIX })),
			...handWrittenExceptions(text).map((line) => ({ line, fix: EXCEPTION_FIX }))
		]
			.sort((a, b) => a.line - b.line)
			.map(({ line, fix }) => `durable-records: ${name}:${line} ${fix}`)
	);
}

if (fileURLToPath(import.meta.url) === realpathSync(argv[1])) {
	const records = JSON.parse(readFileSync(LIST, 'utf8'));
	const rows = specRows(readFileSync(SPEC, 'utf8'));
	const lists = [
		{ name: 'SPEC.md §10.1', tables: new Set(rows.keys()) },
		{
			name: 'website/src/lib/durable-records.json',
			tables: new Set(records.map((record) => record.table.toLowerCase()))
		}
	];
	const found = [
		...problems(standingTables(readMigrations(MIGRATIONS)), lists),
		...cellProblems(rows, records),
		...summaryProblems(readSummarySources(), records)
	];
	for (const problem of found) console.error(problem);
	if (found.length > 0) exit(1);
}
