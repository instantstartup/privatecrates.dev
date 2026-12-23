// The checklist's rule for which setup steps it lists (src/lib/account/steps.ts), run by Node's type stripping.
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { listedSteps } from '../src/lib/account/steps.ts';

const others = [
	{ id: 'reader_app', status: 'done' },
	{ id: 'settings', status: 'todo' }
];

test('a done plan step is listed only while the organisation is past due, outside the preview', () => {
	const cases = [
		// [plan, preview, plan step status, listed]
		['free', false, 'done', false],
		['free', true, 'done', false],
		['trial', false, 'done', false],
		['paid', false, 'done', false],
		['past_due', false, 'done', true],
		['past_due', true, 'done', false],
		['inactive', false, 'todo', true],
		['inactive', false, 'blocked', true]
	];
	for (const [plan, preview, status, listed] of cases) {
		for (const id of ['plan', 'subscription']) {
			const step = { id, status };
			const want = listed ? [...others, step] : others;
			assert.deepEqual(listedSteps([...others, step], plan, preview), want, `${id} ${status}, ${plan}, preview ${preview}`);
		}
	}
});
