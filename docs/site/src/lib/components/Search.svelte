<script>
	import { base } from '$app/paths';
	import { afterNavigate } from '$app/navigation';
	import { tick } from 'svelte';

	let { open = $bindable(false) } = $props();

	let container = $state();
	let ready = $state(false);
	let missing = $state(false);
	let ui = null;

	// Pagefind's index and UI are written next to the site by `pagefind` after the build, so they are loaded
	// from there when search is first opened (a dev server has none).
	async function load() {
		if (ui || missing) return;
		try {
			const css = document.createElement('link');
			css.rel = 'stylesheet';
			css.href = `${base}/pagefind/pagefind-ui.css`;
			document.head.append(css);
			await new Promise((resolve, reject) => {
				const script = document.createElement('script');
				script.src = `${base}/pagefind/pagefind-ui.js`;
				script.onload = resolve;
				script.onerror = reject;
				document.head.append(script);
			});
			await tick();
			ui = new window.PagefindUI({
				element: container,
				baseUrl: `${base}/`,
				showSubResults: true,
				showImages: false,
				resetStyles: false,
				pageSize: 8,
				excerptLength: 22,
				translations: { placeholder: 'Search the docs' }
			});
			ready = true;
		} catch {
			missing = true;
		}
	}

	$effect(() => {
		if (open) {
			document.body.style.overflow = 'hidden';
			load().then(async () => {
				await tick();
				container?.querySelector('input')?.focus();
			});
		} else {
			document.body.style.overflow = '';
		}
	});

	afterNavigate(() => {
		open = false;
	});

	function onkeydown(event) {
		if (open && event.key === 'Escape') open = false;
	}
</script>

<svelte:window {onkeydown} />

{#if open}
	<!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_static_element_interactions -->
	<div class="backdrop" onclick={() => (open = false)}></div>
{/if}
<div class="dialog" class:open role="dialog" aria-modal="true" aria-label="Search the docs" hidden={!open}>
	<div class="search" bind:this={container}></div>
	{#if missing}
		<p class="note">Search works in the built site: run <code>npm run build</code>, then <code>npm run preview</code>.</p>
	{:else if !ready}
		<p class="note">Loading search…</p>
	{/if}
	<div class="foot"><kbd>Esc</kbd> to close</div>
</div>

<style>
	.backdrop {
		position: fixed;
		inset: 0;
		z-index: 60;
		background: rgb(10 14 20 / 45%);
		backdrop-filter: blur(2px);
	}
	.dialog {
		position: fixed;
		z-index: 61;
		top: 10vh;
		left: 50%;
		transform: translateX(-50%);
		width: min(680px, calc(100vw - 2rem));
		max-height: 75vh;
		display: flex;
		flex-direction: column;
		background: var(--surface);
		border: 1px solid var(--border);
		border-radius: 14px;
		box-shadow: var(--shadow);
		overflow: hidden;
	}
	.dialog[hidden] {
		display: none;
	}
	.search {
		padding: 1rem 1rem 0.25rem;
		overflow-y: auto;
	}
	/* Pagefind's stylesheet sets its variables on .pagefind-ui itself, so the site's go there too */
	.search :global(.pagefind-ui) {
		--pagefind-ui-primary: var(--brand);
		--pagefind-ui-text: var(--text);
		--pagefind-ui-background: var(--surface);
		--pagefind-ui-border: var(--border-strong);
		--pagefind-ui-tag: var(--bg-muted);
		--pagefind-ui-border-width: 1px;
		--pagefind-ui-border-radius: 9px;
		--pagefind-ui-font: var(--font-sans);
		--pagefind-ui-scale: 0.82;
	}
	.search :global(.pagefind-ui__search-input) {
		color: var(--text);
		background: var(--bg-subtle);
	}
	.search :global(.pagefind-ui__search-input::placeholder) {
		color: var(--text-faint);
		opacity: 1;
	}
	.search :global(mark) {
		background: var(--accent-soft);
		color: inherit;
		border-radius: 3px;
		padding: 0 2px;
	}
	.search :global(.pagefind-ui__result-link) {
		color: var(--link);
	}
	.note {
		margin: 0 1rem 1rem;
		color: var(--text-muted);
		font-size: 0.9rem;
	}
	.foot {
		padding: 0.55rem 1rem;
		border-top: 1px solid var(--border);
		font-size: 0.78rem;
		color: var(--text-faint);
		background: var(--bg-subtle);
	}
	kbd {
		font-family: var(--font-sans);
		font-size: 0.72rem;
		padding: 0.05rem 0.35rem;
		border: 1px solid var(--border-strong);
		border-radius: 4px;
	}
</style>
