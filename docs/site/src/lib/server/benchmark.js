// The chart of the TPC-H results, drawn from the tables of the README's Performance section when the site is built, so
// that both show the same numbers. The build fails if those tables are no longer as expected here.

import fs from 'node:fs';
import path from 'node:path';

const README = path.resolve(process.cwd(), '../../README.md');

/** What the Performance section says: the versions and the machine, the 22 queries and their total at both sizes, and
 * the queries that were timed with the GPU at scale factor 10. */
function results() {
	const section = fs.readFileSync(README, 'utf8').match(/^## Performance\n([^]*?)^## /m)?.[1];
	if (!section) throw new Error('README.md has no Performance section');
	const [main, gpu = ''] = section.split(/^### With the GPU$/m);

	const prose = main.replace(/\s+/g, ' ');
	const about = prose.match(
		/PintailDB (?<version>[\d.]+) against DuckDB (?<duckdb>[\d.]+) .*?measured on (?<date>[\d-]+)\..* on an? (?<machine>Apple [^(]+?) \(/
	)?.groups;
	if (!about) throw new Error('README.md: the Performance section does not say what was measured');

	const cells = (line) => line.split('|').slice(1, -1).map((cell) => cell.replace(/\*/g, '').trim());
	const rows = main.split('\n').filter((line) => /^\| (Q\d+|\*\*Total\*\*) \|/.test(line)).map(cells);
	if (rows.length !== 23 || rows.some((row) => row.length !== 7))
		throw new Error('README.md: the table of the Performance section does not have 22 queries and a total');
	const size = (at) =>
		rows.map((row) => ({ query: row[0], pintail: row[at], duckdb: row[at + 1], speed: row[at + 2] }));

	const table = gpu.split(/^\| Query \| SF10 CPU /m)[1] ?? '';
	const onGpu = table.split('\n').filter((line) => /^\| Q\d+ /.test(line)).map(cells);
	return {
		...about,
		sizes: [
			{ title: '1 GB of data', rows: size(1) },
			{ title: '10 GB of data', rows: size(4) }
		],
		gpu: onGpu.map(([query, cpu, gpu, duckdb, speed]) => ({ query, cpu, gpu, duckdb, speed }))
	};
}

const number = (text) => {
	const value = Number(text.replace(/,/g, ''));
	if (!(value > 0)) throw new Error(`README.md: "${text}" in the Performance section is not a time`);
	return value;
};

/** A bar as long as `time` is of DuckDB's time, which is the whole track (more than that is cut off). */
const bar = (time, duckdb, kind = '') =>
	`<span class="bench-track"><span class="bench-bar${kind}" style="width:${Math.min(100, (100 * number(time)) / number(duckdb)).toFixed(1)}%"></span></span>`;

const head = (columns) => `<thead><tr>${columns.map((c) => `<th scope="col">${c}</th>`).join('')}</tr></thead>`;
const BAR = '<span class="sr-only">Share of DuckDB’s time</span>';

/** The chart as HTML; its styles are in app.css. */
export function benchmarkChart() {
	const r = results();
	const sizes = r.sizes.map(({ title, rows }) => {
		const body = rows.map(
			(q) =>
				`<tr${q.query === 'Total' ? ' class="bench-total"' : ''}><th scope="row">${q.query}</th><td>${bar(q.pintail, q.duckdb)}</td>` +
				`<td>${q.pintail}</td><td>${q.duckdb}</td><td class="bench-speed">${q.speed}</td></tr>`
		);
		return `<table><caption>${title}</caption>${head(['Query', BAR, 'PintailDB', 'DuckDB', 'Speed'])}<tbody>${body.join('')}</tbody></table>`;
	});
	const gpu = r.gpu.map(
		(q) =>
			`<tr><th scope="row">${q.query}</th><td>${bar(q.cpu, q.duckdb)}${bar(q.gpu, q.duckdb, ' bench-gpu')}</td>` +
			`<td>${q.cpu}</td><td>${q.gpu}</td><td>${q.duckdb}</td><td class="bench-speed">${q.speed}</td></tr>`
	);
	return (
		`<div class="bench"><p class="bench-key"><span><i class="bench-bar"></i>PintailDB</span>` +
		(gpu.length ? '<span><i class="bench-bar bench-gpu"></i>PintailDB with the GPU</span>' : '') +
		`<span><i class="bench-track"></i>DuckDB</span><span>Milliseconds; shorter bars are faster</span></p>` +
		`<div class="bench-sizes">${sizes.join('')}</div>` +
		(gpu.length
			? `<table class="bench-with-gpu"><caption>With the Mac’s GPU, 10 GB of data in memory</caption>${head(['Query', BAR, 'CPU', 'GPU', 'DuckDB', 'Speed'])}<tbody>${gpu.join('')}</tbody></table>` +
				`<p class="bench-note">On Apple silicon, large aggregates over one table run on the GPU by default; joins stay on the CPU.</p>`
			: '') +
		`<p class="bench-note">TPC-H, PintailDB ${r.version} and DuckDB ${r.duckdb} on the same files, one processor thread, ${r.machine}, ${r.date}. The upper tables are without the GPU.</p></div>`
	);
}
