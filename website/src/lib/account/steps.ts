import type { Plan, Step } from '$lib/api';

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
