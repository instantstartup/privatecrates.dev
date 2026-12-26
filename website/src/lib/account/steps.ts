import type { Plan, Step } from '$lib/api';

/**
 * The immutable releases step's copy for the checklist and the registry view's prompt. Both show the server's
 * `detail`, which names the repository, and fall back to this `body` only when there is none.
 */
export const IMMUTABLE_RELEASES = {
	title: 'Turn on immutable releases',
	body: 'Before your first publish, turn on immutable releases in the storage repository’s Settings → General → Releases, so published versions can never change. PrivateCrates can’t read this setting, so it asks until your first successful publish; until then, a publish with it off is refused and no version is published.',
	action: 'Open the repository’s settings on GitHub'
};

export function isPlanStep(step: Pick<Step, 'id'>): boolean {
	return step.id === 'plan';
}

/**
 * Whether a step holds nothing back: done, or `unchecked`, one PrivateCrates cannot check, which the admin does
 * without being told it is done.
 */
export function stepComplete(step: Pick<Step, 'status'>): boolean {
	return step.status === 'done' || step.status === 'unchecked';
}

/** Whether every onboarding step holds nothing back, so the registry can be shown. */
export function allDone(doc: { steps: Pick<Step, 'status'>[] }): boolean {
	return doc.steps.every(stepComplete);
}

/**
 * Whether a step's GitHub link opens in a new tab. App installs open in this tab: GitHub sends the admin back to
 * /account with the organisation as `state`. GitHub sends no one back from its new-repository form, nor from an
 * installation's settings (the storage App's link when it has a warning; the Apps don't ask to be sent back on an
 * update), so those open in a new tab and the checklist checks again when the admin returns to it.
 */
export function opensNewTab(step: Pick<Step, 'id' | 'warning'>): boolean {
	return step.id === 'storage_repo' || (step.id === 'storage_app' && !!step.warning);
}

/**
 * The setup steps the checklist lists, in order. A done plan step asks nothing of the admin (free, personal, the
 * preview, a trial or paid), so it is left out; past due asks for a card, so it stays. The agent prompt is given
 * every step, not these.
 */
export function listedSteps<S extends Pick<Step, 'id' | 'status'>>(
	steps: S[],
	plan: Plan,
	preview: boolean
): S[] {
	return steps.filter((s) => !(isPlanStep(s) && s.status === 'done' && (preview || plan !== 'past_due')));
}
