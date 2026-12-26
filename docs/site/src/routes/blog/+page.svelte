<script>
	import { base } from '$app/paths';
	import Header from '$lib/components/Header.svelte';

	let { data } = $props();

	// 2026-12-26 as "26 December 2026", read as a calendar date so the time zone does not move it
	function dated(iso) {
		const [y, m, d] = iso.split('-').map(Number);
		return new Date(Date.UTC(y, m - 1, d)).toLocaleDateString('en-GB', {
			day: 'numeric',
			month: 'long',
			year: 'numeric',
			timeZone: 'UTC'
		});
	}
</script>

<svelte:head>
	<title>Blog · PintailDB</title>
	<meta name="description" content="News and articles about PintailDB" />
</svelte:head>

<Header />

<main class="blog">
	<h1>Blog</h1>
	<p class="lede">News and articles about PintailDB.</p>

	{#if data.posts.length === 0}
		<p>No posts yet.</p>
	{/if}

	<ul class="posts">
		{#each data.posts as p (p.slug)}
			<li>
				<a class="post" href="{base}/blog/{p.slug}/">
					<time datetime={p.date}>{dated(p.date)}</time>
					<span class="title">{p.title}</span>
					<span class="summary">{p.summary}</span>
				</a>
			</li>
		{/each}
	</ul>
</main>

<style>
	.blog {
		max-width: 760px;
		margin: 0 auto;
		padding: 2.5rem 1.5rem 4rem;
	}
	h1 {
		margin: 0 0 0.5rem;
		font-size: 2.2rem;
	}
	.lede {
		margin: 0 0 2.5rem;
		color: var(--text-muted);
	}
	.posts {
		list-style: none;
		margin: 0;
		padding: 0;
		display: grid;
		gap: 1rem;
	}
	.post {
		display: flex;
		flex-direction: column;
		gap: 0.3rem;
		padding: 1.1rem 1.3rem;
		border: 1px solid var(--border);
		border-radius: var(--radius);
		transition:
			border-color 0.15s,
			box-shadow 0.15s;
	}
	.post:hover {
		border-color: var(--brand);
		box-shadow: var(--shadow);
		text-decoration: none;
	}
	time {
		font-size: 0.8rem;
		color: var(--text-faint);
	}
	.title {
		font-size: 1.15rem;
		font-weight: 650;
		color: var(--text);
	}
	.summary {
		color: var(--text-muted);
	}
</style>
