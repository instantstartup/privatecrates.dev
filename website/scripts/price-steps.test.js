// The price in steps (src/lib/site.ts), run by Node's type stripping. The server's tests hold the constants equal.
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { monthlyPriceUsd, nextPriceStep, PRICE_CAP_USD } from '../src/lib/site.ts';

test('the price at each edge', () => {
	const cases = [
		// [members, dollars a month]
		[0, 0],
		[5, 0],
		[6, 10],
		[15, 100],
		[16, 100],
		[50, 100],
		[51, 250],
		[200, 250],
		[201, 500],
		[100_000, 500]
	];
	for (const [members, want] of cases) {
		assert.equal(monthlyPriceUsd(members), want, `${members} members`);
	}
});

test('the price never falls as an organisation grows and never passes the cap', () => {
	for (let members = 0; members <= 1000; members++) {
		const next = monthlyPriceUsd(members + 1);
		assert.ok(monthlyPriceUsd(members) <= next, `${members} members`);
		assert.ok(next <= PRICE_CAP_USD, `${members + 1} members`);
	}
});

test('the next step is where the price next rises, and none at the cap', () => {
	const cases = [
		// [members, next step]
		[0, { at: 6, usd: 10 }],
		[5, { at: 6, usd: 10 }],
		[12, { at: 13, usd: 80 }],
		[15, { at: 51, usd: 250 }],
		[16, { at: 51, usd: 250 }],
		[50, { at: 51, usd: 250 }],
		[51, { at: 201, usd: 500 }],
		[200, { at: 201, usd: 500 }],
		[201, null]
	];
	for (const [members, want] of cases) {
		assert.deepEqual(nextPriceStep(members), want, `${members} members`);
	}
});
