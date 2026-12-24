// The checklist's rules for its setup steps (src/lib/account/steps.ts), run by Node's type stripping.
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { allDone, listedSteps, opensNewTab } from '../src/lib/account/steps.ts';

test('a step PrivateCrates cannot check holds nothing back', () => {
	const cases = [
		// [the immutable releases step's status, all done]
		['done', true],
		['unchecked', true],
		['todo', false],
		['blocked', false]
	];
	for (const [status, want] of cases) {
		const steps = [
			{ id: 'storage_repo', status: 'done' },
			{ id: 'immutable_releases', status },
			{ id: 'plan', status: 'done' }
		];
		assert.equal(allDone({ steps }), want, status);
	}
});

test('a link GitHub sends no one back from opens in a new tab', () => {
	const cases = [
		// [step, new tab]
		[{ id: 'reader_app' }, false],
		[{ id: 'storage_repo' }, true],
		[{ id: 'storage_app' }, false],
		[{ id: 'storage_app', warning: 'The storage App can see 3 repositories.' }, true],
		[{ id: 'immutable_releases' }, false]
	];
	for (const [step, want] of cases) {
		assert.equal(opensNewTab(step), want, JSON.stringify(step));
	}
});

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
		const step = { id: 'plan', status };
		const want = listed ? [...others, step] : others;
		assert.deepEqual(
			listedSteps([...others, step], plan, preview),
			want,
			`${status}, ${plan}, preview ${preview}`
		);
	}
});
