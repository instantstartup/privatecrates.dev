// Fails when a component or page under src uses the table-scroll class itself rather than <TableScroll>, which makes
// the scrolling region focusable and names it, so keyboard users can scroll it and screen readers say what it is.
//
// Run: node scripts/check-table-scroll.js (`pnpm lint` runs it).

import { readdirSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import { exit } from 'node:process';

const COMPONENT = join('src', 'lib', 'components', 'TableScroll.svelte');
const PROBLEM = 'wrap a scrolling table in <TableScroll label="…"> so keyboard users can scroll it';

const files = readdirSync('src', { recursive: true, withFileTypes: true })
	.filter((entry) => entry.isFile() && entry.name.endsWith('.svelte'))
	.map((entry) => join(entry.parentPath, entry.name))
	.filter((file) => file !== COMPONENT)
	.sort();

let failed = false;
for (const file of files) {
	for (const [i, line] of readFileSync(file, 'utf8').split('\n').entries()) {
		if (!line.includes('table-scroll')) continue;
		console.error(`${file}:${i + 1}: ${PROBLEM}`);
		failed = true;
	}
}
if (failed) exit(1);
