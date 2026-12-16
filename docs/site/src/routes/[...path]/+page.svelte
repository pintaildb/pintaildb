<script>
	import { base } from '$app/paths';
	import { afterNavigate } from '$app/navigation';
	import Header from '$lib/components/Header.svelte';
	import Sidebar from '$lib/components/Sidebar.svelte';
	import Toc from '$lib/components/Toc.svelte';

	let { data } = $props();
	const doc = $derived(data.page);

	let drawer = $state(false);

	afterNavigate(() => {
		drawer = false;
	});

	// the Copy button of a code block copies its code
	async function onclick(event) {
		const button = event.target.closest?.('button.copy');
		if (!button) return;
		const code = button.closest('.code')?.querySelector('pre')?.innerText ?? '';
		try {
			await navigator.clipboard.writeText(code.replace(/\n$/, ''));
			button.textContent = 'Copied';
			button.classList.add('done');
			setTimeout(() => {
				button.textContent = 'Copy';
				button.classList.remove('done');
			}, 1600);
		} catch {
			button.textContent = 'Press ⌘C';
		}
	}
</script>

<svelte:document {onclick} />

<svelte:head>
	<title>{doc.title} · PintailDB</title>
	<meta name="description" content="{doc.title}: PintailDB documentation" />
</svelte:head>

<Header onmenu={() => (drawer = true)} />

<div class="layout">
	{#if drawer}
		<!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_static_element_interactions -->
		<div class="scrim" onclick={() => (drawer = false)}></div>
	{/if}
	<aside class="left" class:open={drawer}>
		<Sidebar nav={data.nav} current={doc.route} />
	</aside>

	<main class="main">
		<article class="prose" data-pagefind-body>
			{#if doc.part}
				<p class="eyebrow" data-pagefind-ignore>{doc.part}</p>
			{/if}
			{@html doc.html}
		</article>

		<div class="page-foot">
			<a class="edit" href={doc.editUrl} rel="noopener">
				<svg viewBox="0 0 24 24" width="15" height="15" aria-hidden="true"
					><path d="M4 20h4L19 9l-4-4L4 16v4z" fill="none" stroke="currentColor" stroke-width="2" stroke-linejoin="round" /></svg
				>
				Edit this page on GitHub
			</a>
		</div>

		<nav class="pager" aria-label="Previous and next pages">
			{#if doc.prev}
				<a class="prev" href="{base}{doc.prev.route}">
					<span class="dir">← Previous</span>
					<span class="name">{doc.prev.title}</span>
				</a>
			{:else}
				<span></span>
			{/if}
			{#if doc.next}
				<a class="next" href="{base}{doc.next.route}">
					<span class="dir">Next →</span>
					<span class="name">{doc.next.title}</span>
				</a>
			{/if}
		</nav>
	</main>

	<aside class="right">
		{#key doc.route}
			<Toc items={doc.toc} />
		{/key}
	</aside>
</div>

<style>
	.layout {
		display: grid;
		grid-template-columns: var(--sidebar-w) minmax(0, 1fr) var(--toc-w);
		max-width: 1440px;
		margin: 0 auto;
	}
	.left,
	.right {
		position: sticky;
		top: var(--header-h);
		height: calc(100vh - var(--header-h));
		overflow-y: auto;
		overscroll-behavior: contain;
		scrollbar-width: thin;
	}
	.left {
		border-right: 1px solid var(--border);
	}
	.main {
		min-width: 0;
		padding: 2.5rem 3.5rem 4rem;
		max-width: 900px;
		width: 100%;
		margin: 0 auto;
	}
	.eyebrow {
		margin: 0 0 0.5rem;
		font-size: 0.8rem;
		font-weight: 650;
		letter-spacing: 0.05em;
		text-transform: uppercase;
		color: var(--brand);
	}
	.page-foot {
		margin-top: 3rem;
		padding-top: 1.25rem;
		border-top: 1px solid var(--border);
		font-size: 0.88rem;
	}
	.edit {
		display: inline-flex;
		align-items: center;
		gap: 0.4rem;
		color: var(--text-muted);
	}
	.edit:hover {
		color: var(--brand);
	}
	.pager {
		display: grid;
		grid-template-columns: 1fr 1fr;
		gap: 1rem;
		margin-top: 1.5rem;
	}
	.pager a {
		display: flex;
		flex-direction: column;
		gap: 0.2rem;
		padding: 0.9rem 1.1rem;
		border: 1px solid var(--border);
		border-radius: var(--radius);
		transition:
			border-color 0.15s,
			box-shadow 0.15s;
	}
	.pager a:hover {
		border-color: var(--brand);
		box-shadow: var(--shadow);
		text-decoration: none;
	}
	.pager .next {
		text-align: right;
		grid-column: 2;
	}
	.dir {
		font-size: 0.8rem;
		color: var(--text-faint);
	}
	.name {
		font-weight: 600;
		color: var(--text);
	}
	.scrim {
		display: none;
	}

	@media (max-width: 1280px) {
		.layout {
			grid-template-columns: var(--sidebar-w) minmax(0, 1fr);
		}
		.right {
			display: none;
		}
	}
	@media (max-width: 1024px) {
		.layout {
			grid-template-columns: minmax(0, 1fr);
		}
		.left {
			position: fixed;
			z-index: 50;
			top: 0;
			left: 0;
			height: 100vh;
			width: min(320px, 86vw);
			background: var(--bg);
			box-shadow: var(--shadow);
			transform: translateX(-105%);
			transition: transform 0.2s ease;
		}
		.left.open {
			transform: none;
		}
		.scrim {
			display: block;
			position: fixed;
			inset: 0;
			z-index: 45;
			background: rgb(10 14 20 / 40%);
		}
		.main {
			padding: 1.75rem 1.25rem 3rem;
		}
	}
</style>
