// Which organisation /account shows (src/lib/account/selection.ts), run by Node's type stripping.
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { selectedLogin } from '../src/lib/account/selection.ts';

test('org wins over state, and a state naming no listed organisation is ignored', () => {
	const cases = [
		// [query, listed logins, shown]
		['org=acme&state=globex', ['acme', 'globex'], 'acme'],
		['state=globex&setup_action=install', ['acme', 'globex'], 'globex'],
		['state=elsewhere', ['acme', 'globex'], null],
		['state=elsewhere', ['acme'], 'acme'],
		['org=elsewhere&state=acme', ['acme'], 'elsewhere'],
		['', ['acme'], 'acme'],
		['', ['acme', 'globex'], null],
		['state=', ['acme', 'globex'], null]
	];
	for (const [query, logins, want] of cases) {
		assert.equal(selectedLogin(new URLSearchParams(query), logins), want, `${query} of ${logins}`);
	}
});
