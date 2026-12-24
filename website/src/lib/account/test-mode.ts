/**
 * Whether the account page says that billing is in Stripe's test mode, so no real money is taken: billing is on (not
 * the preview) and the server holds a test-mode key (`stripe_test_mode`, docs/website-api.md).
 */
export function showsTestMode(session: { preview?: boolean; stripe_test_mode?: boolean } | null): boolean {
	return !!session && !session.preview && session.stripe_test_mode === true;
}
