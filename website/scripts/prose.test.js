// Joining phrases into running text.
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { listed } from '../src/lib/prose.ts';

/** Each case: the phrases, and the text they make. */
const cases = [
	['none', [], ''],
	['one', ['a'], 'a'],
	['two are joined by and', ['a', 'b'], 'a and b'],
	['three take commas, and no comma before and', ['a', 'b', 'c'], 'a, b and c'],
	['a phrase with its own and parts two by semicolons', ['a and b', 'c'], 'a and b; and c'],
	['a phrase with its own comma parts three by semicolons', ['a', 'b, c', 'd'], 'a; b, c; and d'],
	['a word holding and is not an and', ['band', 'c'], 'band and c']
];

for (const [name, phrases, text] of cases)
	test(`listed: ${name}`, () => {
		assert.equal(listed(phrases), text);
	});
