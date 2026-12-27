<script>
	import { base } from '$app/paths';
	import Header from '$lib/components/Header.svelte';

	let { data } = $props();
	const doc = $derived(data.post);

	function dated(iso) {
		const [y, m, d] = iso.split('-').map(Number);
		return new Date(Date.UTC(y, m - 1, d)).toLocaleDateString('en-GB', {
			day: 'numeric',
			month: 'long',
			year: 'numeric',
			timeZone: 'UTC'
		});
	}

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
	<title>{doc.title} · PintailDB blog</title>
	<meta name="description" content={doc.summary} />
</svelte:head>

<Header />

<main class="post-page">
	<p class="back"><a href="{base}/blog/">← Blog</a></p>
	<article class="prose" data-pagefind-body>
		<p class="meta"><time datetime={doc.date}>{dated(doc.date)}</time></p>
		<h1>{doc.title}</h1>
		{@html doc.html}
	</article>

	<div class="page-foot">
		<a class="edit" href={doc.editUrl} rel="noopener">Edit this post on GitHub</a>
	</div>

	<nav class="pager" aria-label="Previous and next posts">
		{#if doc.prev}
			<a class="prev" href="{base}/blog/{doc.prev.slug}/">
				<span class="dir">← Older</span>
				<span class="name">{doc.prev.title}</span>
			</a>
		{:else}
			<span></span>
		{/if}
		{#if doc.next}
			<a class="next" href="{base}/blog/{doc.next.slug}/">
				<span class="dir">Newer →</span>
				<span class="name">{doc.next.title}</span>
			</a>
		{/if}
	</nav>
</main>

<style>
	.post-page {
		max-width: 760px;
		margin: 0 auto;
		padding: 2.5rem 1.5rem 4rem;
	}
	.back {
		margin: 0 0 1.5rem;
		font-size: 0.9rem;
	}
	.meta {
		margin: 0 0 0.5rem;
		font-size: 0.8rem;
		color: var(--text-faint);
	}
	.page-foot {
		margin-top: 3rem;
		padding-top: 1.25rem;
		border-top: 1px solid var(--border);
		font-size: 0.88rem;
	}
	.edit {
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
	}
	.pager a:hover {
		border-color: var(--brand);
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
</style>
