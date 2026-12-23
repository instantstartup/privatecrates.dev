/**
 * The server's `/healthz` answers `503` with a one-line reason until it has discovered its tenants
 * (docs/trust-and-status.md §1). This is the one place that reads those bodies: everything else decides on
 * {@link HealthzReason}.
 */

export type HealthzReason = 'discovering' | 'refused-reader' | 'refused-storage' | 'discovery-failed';

/** The server's bodies, byte for byte, without the trailing newline it may send. */
export const HEALTHZ_BODIES: Record<HealthzReason, string> = {
	discovering: 'discovering tenants',
	'refused-reader': 'GitHub refused the Reader App',
	'refused-storage': 'GitHub refused the Storage App',
	'discovery-failed': 'tenant discovery failed; see the log',
};

/** The most of a `/healthz` body we read: it comes from outside, and every known body is far shorter. */
export const HEALTHZ_BODY_CAP = 256;

/** The reason a `503` gives, or `undefined` for any other answer (a host's 502, an empty body, unknown text). */
export function parseHealthz(status: number, body: string): HealthzReason | undefined {
	if (status !== 503) return undefined;
	const text = body.trim();
	return (Object.keys(HEALTHZ_BODIES) as HealthzReason[]).find((r) => HEALTHZ_BODIES[r] === text);
}

/** Reads at most {@link HEALTHZ_BODY_CAP} characters of a response's body, and cancels the rest. */
export async function readHealthzBody(res: Response): Promise<string> {
	if (!res.body) return '';
	const reader = res.body.getReader();
	const decoder = new TextDecoder();
	let text = '';
	while (text.length < HEALTHZ_BODY_CAP) {
		const { done, value } = await reader.read();
		if (done) return text + decoder.decode();
		text += decoder.decode(value, { stream: true });
	}
	await reader.cancel();
	return text.slice(0, HEALTHZ_BODY_CAP);
}
