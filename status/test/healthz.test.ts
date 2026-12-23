import { describe, expect, it } from 'vitest';
import { HEALTHZ_BODY_CAP, parseHealthz, readHealthzBody } from '../src/healthz.ts';

describe('parseHealthz', () => {
	const known = [
		['discovering tenants', 'discovering'],
		['GitHub refused the Reader App', 'refused-reader'],
		['GitHub refused the Storage App', 'refused-storage'],
		['tenant discovery failed; see the log', 'discovery-failed'],
	] as const;

	for (const [body, reason] of known) {
		it(`a 503 "${body}" is ${reason}, with or without a trailing newline`, () => {
			expect(parseHealthz(503, body)).toBe(reason);
			expect(parseHealthz(503, `${body}\n`)).toBe(reason);
		});
	}

	const unknown: [number, string][] = [
		[503, 'Service Unavailable'],
		[503, ''],
		[503, 'discovering tenants, and more'],
		[502, 'discovering tenants'],
		[500, 'GitHub refused the Reader App'],
		[200, 'ok'],
	];
	for (const [status, body] of unknown) {
		it(`HTTP ${status} "${body}" gives no reason`, () => {
			expect(parseHealthz(status, body)).toBeUndefined();
		});
	}
});

describe('readHealthzBody', () => {
	it('reads a short body whole', async () => {
		expect(await readHealthzBody(new Response('discovering tenants\n', { status: 503 }))).toBe('discovering tenants\n');
	});

	it('reads no further than the cap, and cancels the rest', async () => {
		let pulls = 0;
		let cancelled = false;
		// Endless: only the cap stops the read.
		const stream = new ReadableStream<Uint8Array>(
			{
				pull(c) {
					pulls++;
					c.enqueue(new TextEncoder().encode('x'.repeat(200)));
				},
				cancel() {
					cancelled = true;
				},
			},
			{ highWaterMark: 0 },
		);
		const text = await readHealthzBody(new Response(stream, { status: 503 }));
		expect(text).toHaveLength(HEALTHZ_BODY_CAP);
		expect(pulls).toBeLessThanOrEqual(3);
		expect(cancelled).toBe(true);
	});
});
