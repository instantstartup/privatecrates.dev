import { describe, expect, it } from 'vitest';
import { parseServerStatus } from '../src/server-status.ts';

const BODY = {
	version: '0.2.0',
	started_at: '2026-09-27T14:13:23Z',
	github: { window_seconds: 300, requests: 1840, errors: 3, rate_limited: 0 },
	stripe: { configured: true, requests: 12, errors: 0 },
};

const REST = {
	version: '0.2.0',
	startedAt: '2026-09-27T14:13:23Z',
	github: { windowSeconds: 300, requests: 1840, errors: 3, rateLimited: 0 },
	stripe: { windowSeconds: 300, requests: 12, errors: 0, rateLimited: 0 },
};

describe('the sign-in check in /api/status', () => {
	it.each(['ok', 'refused', 'unknown'] as const)('reads state %s', (state) => {
		const parsed = parseServerStatus({ ...BODY, sign_in: { state, checked_at: '2026-09-27T14:29:00Z' } });
		expect(parsed).toEqual({ ...REST, signIn: state });
	});

	it.each([
		['absent', undefined],
		['null', null],
		['a number', 3],
		['a state that is a number', { state: 1, checked_at: null }],
		['a state we do not know', { state: 'expired', checked_at: null }],
		['no state', { checked_at: null }],
	])('reads %s as no sign-in check, and the rest as before', (_, signIn) => {
		const body = signIn === undefined ? BODY : { ...BODY, sign_in: signIn };
		expect(parseServerStatus(body)).toEqual({ ...REST, signIn: undefined });
	});
});
