<script>
	import { base } from '$app/paths';
	import { page } from '$app/state';
	import { onMount } from 'svelte';

	let { nav, current } = $props();

	const STORAGE = 'pintaildb-sidebar-collapsed';
	let collapsed = $state(new Set());
	let list = $state();

	onMount(() => {
		try {
			collapsed = new Set(JSON.parse(localStorage.getItem(STORAGE) ?? '[]'));
		} catch {}
		list?.querySelector('a.active')?.scrollIntoView({ block: 'center' });
	});

	function holds(part, route) {
		return part.items.some((i) => i.route === route || i.children.some((c) => c.route === route));
	}

	function toggle(title) {
		const next = new Set(collapsed);
		if (next.has(title)) next.delete(title);
		else next.add(title);
		collapsed = next;
		try {
			localStorage.setItem(STORAGE, JSON.stringify([...next]));
		} catch {}
	}

	const route = $derived(current ?? page.url.pathname.slice(base.length));
</script>

<nav class="sidebar" aria-label="Manual" bind:this={list}>
	{#each nav as part (part.title ?? '')}
		{@const open = !part.title || holds(part, route) || !collapsed.has(part.title)}
		<section class="part">
			{#if part.title}
				<button class="part-title" type="button" aria-expanded={open} onclick={() => toggle(part.title)}>
					<span>{part.title}</span>
					<svg class:open viewBox="0 0 16 16" width="12" height="12" aria-hidden="true"
						><path d="M6 4l4 4-4 4" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" /></svg
					>
				</button>
			{/if}
			{#if open}
				<ul>
					{#each part.items as item (item.route)}
						<li>
							<a href="{base}{item.route}" class:active={item.route === route} aria-current={item.route === route ? 'page' : undefined}
								>{item.title}</a
							>
							{#if item.children.length}
								<ul class="children">
									{#each item.children as child (child.route)}
										<li>
											<a
												href="{base}{child.route}"
												class:active={child.route === route}
												aria-current={child.route === route ? 'page' : undefined}>{child.title}</a
											>
										</li>
									{/each}
								</ul>
							{/if}
						</li>
					{/each}
				</ul>
			{/if}
		</section>
	{/each}
</nav>

<style>
	.sidebar {
		padding: 1.5rem 0.75rem 3rem 1.25rem;
		font-size: 0.9rem;
	}
	.part + .part {
		margin-top: 1.1rem;
	}
	.part-title {
		display: flex;
		align-items: center;
		justify-content: space-between;
		width: 100%;
		padding: 0.3rem 0.6rem;
		font: inherit;
		font-size: 0.76rem;
		font-weight: 700;
		letter-spacing: 0.06em;
		text-transform: uppercase;
		color: var(--text);
		background: none;
		border: 0;
		border-radius: 6px;
		cursor: pointer;
	}
	.part-title:hover {
		background: var(--bg-muted);
	}
	.part-title svg {
		color: var(--text-faint);
		transition: transform 0.15s;
	}
	.part-title svg.open {
		transform: rotate(90deg);
	}
	ul {
		list-style: none;
		margin: 0.2rem 0 0;
		padding: 0;
	}
	.children {
		margin: 0.1rem 0 0.2rem 0.85rem;
		padding-left: 0.5rem;
		border-left: 1px solid var(--border);
	}
	a {
		display: block;
		padding: 0.32rem 0.6rem;
		border-radius: 7px;
		color: var(--text-muted);
		line-height: 1.4;
	}
	a:hover {
		color: var(--text);
		background: var(--bg-muted);
		text-decoration: none;
	}
	a.active {
		color: var(--brand);
		background: var(--brand-soft);
		font-weight: 600;
	}
</style>
