// When /account shows the test-mode notice (src/lib/account/test-mode.ts), run by Node's type stripping.
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { showsTestMode } from '../src/lib/account/test-mode.ts';

test('the notice shows only when billing is on with a test-mode key', () => {
	const cases = [
		// [session, shown]
		[{ preview: false, stripe_test_mode: true }, true],
		[{ stripe_test_mode: true }, true],
		[{ preview: true, stripe_test_mode: true }, false],
		[{ preview: false, stripe_test_mode: false }, false],
		[{ preview: false }, false],
		[null, false]
	];
	for (const [session, want] of cases) {
		assert.equal(showsTestMode(session), want, JSON.stringify(session));
	}
});
