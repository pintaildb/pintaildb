<script>
	let { items } = $props();

	let active = $state(null);

	// the heading nearest the top of the window is the one being read
	$effect(() => {
		const headings = items.map((i) => document.getElementById(i.id)).filter(Boolean);
		if (headings.length === 0) return;
		const update = () => {
			let current = headings[0].id;
			for (const h of headings) {
				if (h.getBoundingClientRect().top < 120) current = h.id;
				else break;
			}
			active = current;
		};
		update();
		window.addEventListener('scroll', update, { passive: true });
		return () => window.removeEventListener('scroll', update);
	});
</script>

{#if items.length > 1}
	<nav class="toc" aria-label="On this page">
		<p class="title">On this page</p>
		<ul>
			{#each items as item (item.id)}
				<li class:sub={item.level === 3}>
					<a href="#{item.id}" class:active={active === item.id}>{item.text}</a>
				</li>
			{/each}
		</ul>
	</nav>
{/if}

<style>
	.toc {
		font-size: 0.84rem;
		padding: 2rem 1rem 2rem 0.25rem;
	}
	.title {
		margin: 0 0 0.6rem;
		font-size: 0.74rem;
		font-weight: 700;
		letter-spacing: 0.06em;
		text-transform: uppercase;
		color: var(--text);
	}
	ul {
		list-style: none;
		margin: 0;
		padding: 0;
		border-left: 1px solid var(--border);
	}
	li a {
		display: block;
		margin-left: -1px;
		padding: 0.22rem 0 0.22rem 0.8rem;
		border-left: 2px solid transparent;
		color: var(--text-muted);
		line-height: 1.4;
	}
	li.sub a {
		padding-left: 1.6rem;
		font-size: 0.8rem;
	}
	a:hover {
		color: var(--text);
		text-decoration: none;
	}
	a.active {
		color: var(--brand);
		border-left-color: var(--brand);
		font-weight: 550;
	}
</style>
