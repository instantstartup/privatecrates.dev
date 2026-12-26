// The account page's installation texts (src/lib/account/installations.ts), run by Node's type stripping.
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { flagText, notListed, reachText } from '../src/lib/account/installations.ts';

test('each storage flag has its warning, naming the count where there is one', () => {
	assert.match(flagText('all_repositories', 40), /every repository/);
	assert.match(flagText('several_repositories', 3), /reach 3 repositories/);
	assert.match(flagText('no_repository', 0), /no repository/);
	assert.match(flagText('code_repository', 1), /Cargo\.toml/);
});

test('the reach names the selection and the total', () => {
	assert.equal(reachText({ selection: 'all', total: 12 }), 'Installed on all repositories');
	assert.equal(reachText({ selection: 'selected', total: 1 }), 'Installed on 1 selected repository');
	assert.equal(reachText({ selection: 'selected', total: 250 }), 'Installed on 250 selected repositories');
});

test('repositories past the listed page are counted, none on all repositories', () => {
	const names = Array.from({ length: 100 }, (_, i) => `acme/r${i}`);
	assert.equal(notListed({ selection: 'selected', repositories: names, total: 250 }), 150);
	assert.equal(notListed({ selection: 'selected', repositories: ['acme/store'], total: 1 }), 0);
	assert.equal(notListed({ selection: 'all', repositories: [], total: 12 }), 0);
});
