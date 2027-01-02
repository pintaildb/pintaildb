<script>
	import { base } from '$app/paths';
	import Header from '$lib/components/Header.svelte';

	let { data } = $props();

	let tab = $state('python');
	let copied = $state(false);
	const install = $derived(data.install.find((i) => i.id === tab));

	async function copy() {
		try {
			await navigator.clipboard.writeText(install.code);
			copied = true;
			setTimeout(() => (copied = false), 1500);
		} catch {}
	}

	const features = [
		{
			title: 'In-process',
			text: 'A library inside your program, like SQLite: no server to run, no setup, one file per database.',
			icon: 'M4 7h16M4 12h16M4 17h10'
		},
		{
			title: 'Columnar and vectorized',
			text: 'Data is stored by column and processed in batches on every core, so scans, joins and aggregates are fast.',
			icon: 'M5 20V9M10 20V4M15 20v-7M20 20V11'
		},
		{
			title: 'Query files where they are',
			text: 'Parquet, CSV, JSON and Excel files, on disk or on HTTP(S), S3, Google Cloud Storage and Azure, are tables.',
			icon: 'M7 3h7l5 5v13H7zM14 3v5h5'
		},
		{
			title: 'Larger than memory',
			text: 'Sorts, joins and aggregates that do not fit in memory spill to disk and finish instead of failing.',
			icon: 'M12 3v12M7 10l5 5 5-5M5 21h14'
		},
		{
			title: 'Every way you work',
			text: 'A shell, a notebook, Python with pandas, Polars and Arrow, Rust, a C API, and a Postgres-wire server.',
			icon: 'M8 9l-4 3 4 3M16 9l4 3-4 3M13 6l-2 12'
		},
		{
			title: 'Written in Rust',
			text: 'Safe, fast and free software under the MIT licence, with its own extension SDK.',
			icon: 'M12 3l8 4.5v9L12 21l-8-4.5v-9z'
		}
	];

	const paths = [
		{ title: 'Quick start', text: 'Your first queries in five minutes.', href: '/getting-started/quick-start/' },
		{ title: 'Tutorial', text: 'Analyse a dataset from start to finish.', href: '/getting-started/tutorial/' },
		{ title: 'SQL reference', text: 'Statements, types and expressions.', href: '/sql/' },
		{ title: 'Functions', text: 'All 554 built-in functions, with examples.', href: '/functions/' },
		{ title: 'Python', text: 'DB API, Arrow, pandas and Polars.', href: '/interfaces/python/' },
		{ title: 'Data import and export', text: 'CSV, JSON, Parquet, Excel and remote files.', href: '/data/csv/' }
	];
</script>

<svelte:head>
	<title>PintailDB: an in-process analytical SQL database</title>
	<meta
		name="description"
		content="PintailDB is an in-process analytical SQL database written in Rust: columnar, vectorized and parallel, with Parquet, CSV and JSON built in."
	/>
</svelte:head>

<Header />

<main>
	<section class="hero">
		<div class="glow" aria-hidden="true"></div>
		<div class="hero-inner">
			<div class="copy">
				<p class="badge"><span class="dot"></span> Version {data.version} · MIT licensed</p>
				<h1>Analytical SQL, <span class="accent">inside your program</span></h1>
				<p class="lead">
					PintailDB is an in-process analytical database written in Rust. Query Parquet, CSV and JSON files where
					they are, crunch millions of rows on every core, and embed it in Python, Rust or C with no server to run.
				</p>
				<div class="actions">
					<a class="button primary" href="{base}/getting-started/install/">Get started</a>
					<a class="button" href="{base}/manual/">Read the manual</a>
				</div>

				<div class="install">
					<div class="tabs" role="tablist" aria-label="Install">
						{#each data.install as item (item.id)}
							<button
								type="button"
								role="tab"
								aria-selected={tab === item.id}
								class:active={tab === item.id}
								onclick={() => (tab = item.id)}>{item.label}</button
							>
						{/each}
						<button class="copy" type="button" onclick={copy}>{copied ? 'Copied' : 'Copy'}</button>
					</div>
					<div class="snippet">{@html install.html}</div>
				</div>
			</div>

			<div class="demo" aria-label="An example query and its result">
				<div class="window">
					<div class="window-bar">
						<span class="lights"><i></i><i></i><i></i></span>
						<span class="window-title">pintaildb</span>
					</div>
					<div class="query">{@html data.query}</div>
					<pre class="result">{data.result}</pre>
				</div>
			</div>
		</div>
	</section>

	<section class="features">
		<div class="section-inner">
			<h2>Built for analysis</h2>
			<p class="section-lead">Everything you need to explore data with SQL, in a single library.</p>
			<div class="grid">
				{#each features as f (f.title)}
					<div class="card">
						<div class="icon">
							<svg viewBox="0 0 24 24" width="22" height="22" aria-hidden="true"
								><path d={f.icon} fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" /></svg
							>
						</div>
						<h3>{f.title}</h3>
						<p>{f.text}</p>
					</div>
				{/each}
			</div>
		</div>
	</section>

	<section class="speed">
		<div class="section-inner">
			<h2>Measured against DuckDB</h2>
			<p class="section-lead">
				The 22 queries of TPC-H, a standard benchmark for analytics.
				<a href="{base}/more/benchmarks/">Run them yourself</a>: the data and the queries are built in.
			</p>
			{@html data.chart}
		</div>
	</section>

	<section class="paths">
		<div class="section-inner">
			<h2>Find your way</h2>
			<div class="grid">
				{#each paths as p (p.href)}
					<a class="path" href="{base}{p.href}">
						<span class="path-title">{p.title} <span class="arrow">→</span></span>
						<span class="path-text">{p.text}</span>
					</a>
				{/each}
			</div>
		</div>
	</section>
</main>

<footer>
	<div class="section-inner foot">
		<span>PintailDB · MIT licence</span>
		<span class="foot-links">
			<a href="{base}/manual/">Manual</a>
			<a href="{base}/more/release-notes/">Release notes</a>
			<a href="https://github.com/pintaildb/pintaildb" rel="noopener">GitHub</a>
		</span>
	</div>
</footer>

<style>
	main {
		overflow-x: hidden;
	}
	.hero {
		position: relative;
		border-bottom: 1px solid var(--border);
	}
	.glow {
		position: absolute;
		inset: -40% -10% auto;
		height: 140%;
		background:
			radial-gradient(40% 50% at 25% 30%, color-mix(in srgb, var(--brand) 16%, transparent), transparent 70%),
			radial-gradient(35% 45% at 80% 20%, color-mix(in srgb, var(--accent) 14%, transparent), transparent 70%);
		pointer-events: none;
	}
	.hero-inner {
		position: relative;
		display: grid;
		grid-template-columns: minmax(0, 1.05fr) minmax(0, 1fr);
		gap: 3.5rem;
		align-items: center;
		max-width: 1200px;
		margin: 0 auto;
		padding: 5.5rem 1.5rem 5rem;
	}
	.badge {
		display: inline-flex;
		align-items: center;
		gap: 0.5rem;
		margin: 0 0 1.25rem;
		padding: 0.3rem 0.8rem;
		font-size: 0.82rem;
		font-weight: 550;
		color: var(--text-muted);
		background: var(--surface);
		border: 1px solid var(--border);
		border-radius: 999px;
	}
	.dot {
		width: 7px;
		height: 7px;
		border-radius: 50%;
		background: var(--accent);
	}
	h1 {
		margin: 0 0 1.25rem;
		font-size: clamp(2.4rem, 5vw, 3.6rem);
		line-height: 1.07;
		letter-spacing: -0.035em;
		font-weight: 800;
	}
	.accent {
		background: linear-gradient(100deg, var(--brand), color-mix(in srgb, var(--brand) 55%, var(--accent)));
		-webkit-background-clip: text;
		background-clip: text;
		color: transparent;
	}
	.lead {
		margin: 0 0 2rem;
		max-width: 36rem;
		font-size: 1.15rem;
		line-height: 1.6;
		color: var(--text-muted);
	}
	.actions {
		display: flex;
		flex-wrap: wrap;
		gap: 0.75rem;
		margin-bottom: 2rem;
	}
	.button {
		display: inline-flex;
		align-items: center;
		height: 44px;
		padding: 0 1.3rem;
		font-weight: 600;
		font-size: 0.97rem;
		color: var(--text);
		background: var(--surface);
		border: 1px solid var(--border-strong);
		border-radius: 10px;
		transition:
			transform 0.12s,
			box-shadow 0.12s;
	}
	.button:hover {
		text-decoration: none;
		box-shadow: var(--shadow);
		transform: translateY(-1px);
	}
	.button.primary {
		color: #fff;
		background: var(--brand);
		border-color: var(--brand);
	}
	:global([data-theme='dark']) .button.primary {
		color: #062229;
	}
	.install {
		max-width: 34rem;
		border: 1px solid var(--border);
		border-radius: 12px;
		background: var(--code-bg);
		overflow: hidden;
	}
	.tabs {
		display: flex;
		gap: 0.25rem;
		padding: 0.4rem 0.5rem;
		border-bottom: 1px solid var(--border);
		background: var(--bg-subtle);
	}
	.tabs button {
		font: inherit;
		font-size: 0.83rem;
		font-weight: 550;
		color: var(--text-muted);
		background: none;
		border: 0;
		border-radius: 7px;
		padding: 0.3rem 0.7rem;
		cursor: pointer;
	}
	.tabs button:hover {
		color: var(--text);
	}
	.tabs button.active {
		color: var(--text);
		background: var(--surface);
		box-shadow: 0 0 0 1px var(--border);
	}
	.tabs .copy {
		margin-left: auto;
	}
	.snippet :global(pre) {
		margin: 0;
		padding: 0.85rem 1rem;
		font-size: 0.86rem;
		overflow-x: auto;
		background: transparent !important;
	}
	.snippet :global(span),
	.query :global(span) {
		color: var(--shiki-light);
	}
	:global([data-theme='dark']) .snippet :global(span),
	:global([data-theme='dark']) .query :global(span) {
		color: var(--shiki-dark);
	}

	.window {
		border: 1px solid var(--border);
		border-radius: 14px;
		background: var(--surface);
		box-shadow:
			var(--shadow),
			0 30px 60px -30px color-mix(in srgb, var(--brand) 35%, transparent);
		overflow: hidden;
	}
	.window-bar {
		display: flex;
		align-items: center;
		gap: 0.75rem;
		height: 38px;
		padding: 0 0.9rem;
		border-bottom: 1px solid var(--border);
		background: var(--bg-subtle);
	}
	.lights {
		display: flex;
		gap: 6px;
	}
	.lights i {
		width: 11px;
		height: 11px;
		border-radius: 50%;
		background: var(--border-strong);
	}
	.window-title {
		font-size: 0.8rem;
		font-family: var(--font-mono);
		color: var(--text-faint);
	}
	.query :global(pre) {
		margin: 0;
		padding: 1rem 1.1rem;
		font-size: 0.85rem;
		line-height: 1.6;
		background: transparent !important;
		overflow-x: auto;
	}
	.result {
		margin: 0;
		padding: 0.9rem 1.1rem 1.1rem;
		border-top: 1px dashed var(--border-strong);
		font-size: 0.8rem;
		line-height: 1.35;
		color: var(--text-muted);
		background: var(--result-bg);
		overflow-x: auto;
	}

	.section-inner {
		max-width: 1200px;
		margin: 0 auto;
		padding: 0 1.5rem;
	}
	.features {
		padding: 5rem 0 3rem;
	}
	h2 {
		margin: 0 0 0.5rem;
		font-size: 2rem;
		letter-spacing: -0.02em;
		font-weight: 750;
	}
	.section-lead {
		margin: 0 0 2.25rem;
		color: var(--text-muted);
		font-size: 1.05rem;
	}
	.grid {
		display: grid;
		grid-template-columns: repeat(3, minmax(0, 1fr));
		gap: 1rem;
	}
	.card {
		padding: 1.4rem 1.4rem 1.2rem;
		border: 1px solid var(--border);
		border-radius: 14px;
		background: var(--surface);
	}
	.icon {
		display: grid;
		place-items: center;
		width: 40px;
		height: 40px;
		margin-bottom: 0.9rem;
		color: var(--brand);
		background: var(--brand-soft);
		border-radius: 10px;
	}
	.card h3 {
		margin: 0 0 0.4rem;
		font-size: 1.05rem;
		font-weight: 650;
	}
	.card p {
		margin: 0;
		color: var(--text-muted);
		font-size: 0.94rem;
		line-height: 1.55;
	}
	.speed {
		padding: 2rem 0 3rem;
	}
	.paths {
		padding: 2rem 0 5rem;
	}
	.paths h2 {
		margin-bottom: 1.5rem;
	}
	.path {
		display: flex;
		flex-direction: column;
		gap: 0.25rem;
		padding: 1.1rem 1.25rem;
		border: 1px solid var(--border);
		border-radius: 12px;
		transition:
			border-color 0.15s,
			box-shadow 0.15s,
			transform 0.15s;
	}
	.path:hover {
		text-decoration: none;
		border-color: var(--brand);
		box-shadow: var(--shadow);
		transform: translateY(-1px);
	}
	.path-title {
		font-weight: 650;
		color: var(--text);
	}
	.arrow {
		color: var(--brand);
		transition: margin 0.15s;
	}
	.path:hover .arrow {
		margin-left: 0.25rem;
	}
	.path-text {
		font-size: 0.92rem;
		color: var(--text-muted);
	}
	footer {
		border-top: 1px solid var(--border);
		padding: 1.75rem 0;
		font-size: 0.88rem;
		color: var(--text-muted);
	}
	.foot {
		display: flex;
		justify-content: space-between;
		flex-wrap: wrap;
		gap: 1rem;
	}
	.foot-links {
		display: flex;
		gap: 1.25rem;
	}
	.foot-links a {
		color: var(--text-muted);
	}

	@media (max-width: 960px) {
		.hero-inner {
			grid-template-columns: minmax(0, 1fr);
			padding-top: 3.5rem;
		}
		.grid {
			grid-template-columns: repeat(2, minmax(0, 1fr));
		}
	}
	@media (max-width: 620px) {
		.tabs {
			flex-wrap: wrap;
		}
		.tabs button {
			padding: 0.3rem 0.5rem;
		}
		.grid {
			grid-template-columns: minmax(0, 1fr);
		}
	}
</style>
