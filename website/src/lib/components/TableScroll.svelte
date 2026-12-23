<script lang="ts">
	import type { Snippet } from 'svelte';

	// A table that scrolls sideways on narrow screens. The region takes focus, as a keyboard can scroll only what is
	// focused, and has a name, so a screen reader says what that stop is. `pnpm lint` refuses the table-scroll class
	// anywhere else, so every scrolling table goes through here.
	interface Props {
		/** What the table holds, as its heading says it. */
		label: string;
		children: Snippet;
	}

	let { label, children }: Props = $props();
</script>

<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
<div class="table-scroll" role="region" aria-label={label} tabindex="0">
	{@render children()}
</div>
