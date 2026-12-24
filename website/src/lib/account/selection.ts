/**
 * The organisation /account shows: `org`, as the page's own links give it; else `state`, which GitHub hands back from
 * an App install link the server gave; else the only one listed. `state` is a hint alone: one naming no organisation
 * in the session is ignored, so a forged one selects nothing new.
 */
export function selectedLogin(params: URLSearchParams, logins: readonly string[]): string | null {
	const org = params.get('org');
	if (org !== null) return org;
	const state = params.get('state');
	if (state !== null && logins.includes(state)) return state;
	return logins.length === 1 ? logins[0] : null;
}
