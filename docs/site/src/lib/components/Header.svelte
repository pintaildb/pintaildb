<script>
	import { base } from '$app/paths';
	import { page } from '$app/state';
	import Search from './Search.svelte';

	let { onmenu = null } = $props();

	let theme = $state('light');
	let searchOpen = $state(false);

	$effect(() => {
		theme = document.documentElement.dataset.theme ?? 'light';
	});

	function toggleTheme() {
		theme = theme === 'dark' ? 'light' : 'dark';
		document.documentElement.dataset.theme = theme;
		try {
			localStorage.setItem('pintaildb-theme', theme);
		} catch {}
	}

	function onkeydown(event) {
		if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === 'k') {
			event.preventDefault();
			searchOpen = true;
		} else if (event.key === '/' && !/INPUT|TEXTAREA/.test(document.activeElement?.tagName ?? '')) {
			event.preventDefault();
			searchOpen = true;
		}
	}

	const inBlog = $derived(page.url.pathname.startsWith(base + '/blog'));
	const inDocs = $derived(page.url.pathname !== base + '/' && page.url.pathname !== base && !inBlog);
</script>

<svelte:window {onkeydown} />

<header class="header">
	<div class="inner">
		{#if onmenu}
			<button class="icon-button menu" type="button" aria-label="Open the navigation" onclick={onmenu}>
				<svg viewBox="0 0 24 24" width="20" height="20" aria-hidden="true"
					><path d="M4 6h16M4 12h16M4 18h16" stroke="currentColor" stroke-width="2" stroke-linecap="round" /></svg
				>
			</button>
		{/if}
		<a class="brand" href="{base}/">
			<img src="{base}/favicon.svg" alt="" width="28" height="28" />
			<span>PintailDB</span>
		</a>
		<nav class="links" aria-label="Main">
			<a href="{base}/manual/" class:active={inDocs}>Docs</a>
			<a href="{base}/getting-started/install/">Install</a>
			<a href="{base}/sql/">SQL</a>
				<a href="{base}/blog/" class:active={inBlog}>Blog</a>
			<a href="{base}/functions/">Functions</a>
		</nav>
		<div class="spacer"></div>
		<button class="search-button" type="button" onclick={() => (searchOpen = true)}>
			<svg viewBox="0 0 24 24" width="16" height="16" aria-hidden="true"
				><circle cx="11" cy="11" r="7" fill="none" stroke="currentColor" stroke-width="2" /><path
					d="M20 20l-3.5-3.5"
					stroke="currentColor"
					stroke-width="2"
					stroke-linecap="round"
				/></svg
			>
			<span class="label">Search the docs</span>
			<kbd>⌘K</kbd>
		</button>
		<button class="icon-button" type="button" aria-label="Switch to {theme === 'dark' ? 'light' : 'dark'} theme" onclick={toggleTheme}>
			{#if theme === 'dark'}
				<svg viewBox="0 0 24 24" width="18" height="18" aria-hidden="true"
					><circle cx="12" cy="12" r="4.5" fill="none" stroke="currentColor" stroke-width="2" /><path
						d="M12 2v2M12 20v2M4.9 4.9l1.4 1.4M17.7 17.7l1.4 1.4M2 12h2M20 12h2M4.9 19.1l1.4-1.4M17.7 6.3l1.4-1.4"
						stroke="currentColor"
						stroke-width="2"
						stroke-linecap="round"
					/></svg
				>
			{:else}
				<svg viewBox="0 0 24 24" width="18" height="18" aria-hidden="true"
					><path
						d="M20 14.5A8 8 0 0 1 9.5 4a8 8 0 1 0 10.5 10.5z"
						fill="none"
						stroke="currentColor"
						stroke-width="2"
						stroke-linejoin="round"
					/></svg
				>
			{/if}
		</button>
		<a class="icon-button" href="https://github.com/pintaildb/pintaildb" aria-label="PintailDB on GitHub" rel="noopener">
			<svg viewBox="0 0 16 16" width="18" height="18" aria-hidden="true"
				><path
					fill="currentColor"
					d="M8 0C3.58 0 0 3.58 0 8c0 3.54 2.29 6.53 5.47 7.59.4.07.55-.17.55-.38 0-.19-.01-.82-.01-1.49-2.01.37-2.53-.49-2.69-.94-.09-.23-.48-.94-.82-1.13-.28-.15-.68-.52-.01-.53.63-.01 1.08.58 1.23.82.72 1.21 1.87.87 2.33.66.07-.52.28-.87.51-1.07-1.78-.2-3.64-.89-3.64-3.95 0-.87.31-1.59.82-2.15-.08-.2-.36-1.02.08-2.12 0 0 .67-.21 2.2.82.64-.18 1.32-.27 2-.27.68 0 1.36.09 2 .27 1.53-1.04 2.2-.82 2.2-.82.44 1.1.16 1.92.08 2.12.51.56.82 1.27.82 2.15 0 3.07-1.87 3.75-3.65 3.95.29.25.54.73.54 1.48 0 1.07-.01 1.93-.01 2.2 0 .21.15.46.55.38A8.013 8.013 0 0016 8c0-4.42-3.58-8-8-8z"
				/></svg
			>
		</a>
	</div>
</header>

<Search bind:open={searchOpen} />

<style>
	.header {
		position: sticky;
		top: 0;
		z-index: 40;
		height: var(--header-h);
		background: color-mix(in srgb, var(--bg) 82%, transparent);
		backdrop-filter: saturate(180%) blur(12px);
		-webkit-backdrop-filter: saturate(180%) blur(12px);
		border-bottom: 1px solid var(--border);
	}
	.inner {
		display: flex;
		align-items: center;
		gap: 0.5rem;
		height: 100%;
		max-width: 1440px;
		margin: 0 auto;
		padding: 0 1.25rem;
	}
	.brand {
		display: flex;
		align-items: center;
		gap: 0.6rem;
		margin-right: 1.25rem;
		color: var(--text);
		font-weight: 750;
		font-size: 1.08rem;
		letter-spacing: -0.01em;
	}
	.brand:hover {
		text-decoration: none;
	}
	.brand img {
		border-radius: 7px;
	}
	.links {
		display: flex;
		gap: 0.25rem;
	}
	.links a {
		color: var(--text-muted);
		font-size: 0.93rem;
		font-weight: 520;
		padding: 0.35rem 0.7rem;
		border-radius: 8px;
	}
	.links a:hover {
		color: var(--text);
		background: var(--bg-muted);
		text-decoration: none;
	}
	.links a.active {
		color: var(--text);
	}
	.spacer {
		flex: 1;
	}
	.search-button {
		display: flex;
		align-items: center;
		gap: 0.55rem;
		width: 260px;
		height: 38px;
		padding: 0 0.6rem 0 0.8rem;
		font: inherit;
		font-size: 0.9rem;
		color: var(--text-faint);
		background: var(--bg-subtle);
		border: 1px solid var(--border);
		border-radius: 9px;
		cursor: pointer;
		transition: border-color 0.15s;
	}
	.search-button:hover {
		border-color: var(--border-strong);
		color: var(--text-muted);
	}
	.search-button .label {
		flex: 1;
		text-align: left;
	}
	.search-button kbd {
		font-family: var(--font-sans);
		font-size: 0.72rem;
		font-weight: 600;
		padding: 0.1rem 0.4rem;
		border: 1px solid var(--border-strong);
		border-radius: 5px;
		background: var(--surface);
		color: var(--text-muted);
	}
	.icon-button {
		display: grid;
		place-items: center;
		width: 38px;
		height: 38px;
		color: var(--text-muted);
		background: transparent;
		border: 0;
		border-radius: 9px;
		cursor: pointer;
	}
	.icon-button:hover {
		color: var(--text);
		background: var(--bg-muted);
	}
	.menu {
		display: none;
	}
	@media (max-width: 1024px) {
		.menu {
			display: grid;
		}
	}
	@media (max-width: 860px) {
		.links {
			display: none;
		}
		.search-button {
			width: 38px;
			padding: 0;
			justify-content: center;
			background: transparent;
			border-color: transparent;
		}
		.search-button .label,
		.search-button kbd {
			display: none;
		}
		.brand {
			margin-right: 0;
		}
	}
</style>
