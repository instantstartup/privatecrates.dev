<!-- Billing runs on Stripe's test mode (the server's key is a test-mode one): nobody should think they paid. -->
<aside class="test-mode-notice" aria-label="Test mode notice">
	<p class="line">
		<strong class="tag">Test mode</strong>
		<span>
			Billing here uses Stripe's test mode: no real money is taken. Pay with Stripe's test cards, such as 4242 4242
			4242 4242 with any future date and any CVC.
		</span>
	</p>
</aside>

<style>
	.test-mode-notice {
		margin-block-end: var(--space-4);
		border-radius: var(--radius-inline);
		background: var(--notice);
		color: var(--notice-ink);
		font-size: var(--text-meta);
	}
	.line {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: var(--space-1) var(--space-3);
		min-height: var(--size-control-compact);
		margin: 0;
		padding: var(--space-2) var(--space-3);
		line-height: 1.3;
	}
	.tag {
		padding: var(--space-1) var(--space-3);
		border-radius: var(--radius-inline);
		background: var(--action);
		color: var(--action-ink);
		font-weight: 700;
	}
</style>
