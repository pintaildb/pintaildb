// The chart of the TPC-H results, drawn from the tables of the README's Performance section when the site is built, so
// that both show the same numbers. The build fails if those tables are no longer as expected here.

import fs from 'node:fs';
import path from 'node:path';

const README = path.resolve(process.cwd(), '../../README.md');

/** What the Performance section says of scale factor 10: the versions and the machine, the 22 queries and their total, and
 * the queries that were timed with the GPU. */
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
	const table = gpu.split(/^\| Query \| SF10 CPU /m)[1] ?? '';
	const onGpu = table.split('\n').filter((line) => /^\| Q\d+ /.test(line)).map(cells);
	return {
		...about,
		rows: rows.map(([query, , , , pintail, duckdb, speed]) => ({ query, pintail, duckdb, speed })),
		gpu: onGpu.map(([query, cpu, gpu, duckdb, speed]) => ({ query, cpu, gpu, duckdb, speed }))
	};
}

const number = (text) => {
	const value = Number(text.replace(/,/g, ''));
	if (!(value > 0)) throw new Error(`README.md: "${text}" in the Performance section is not a time`);
	return value;
};

/** Columns of times in milliseconds, a group for each query with its speed below. `series` are the keys of the times in a
 * row with the class and the name of their columns; `labels` writes each time above its column, where there is room. */
function columns(rows, series, { label, labels = false, kind = '' }) {
	const highest = Math.max(...rows.flatMap((row) => series.map((s) => number(row[s.key]))));
	const step = [50, 100, 200, 250, 500, 1000, 2000, 5000].find((s) => highest / s <= 5) ?? 10000;
	const top = Math.ceil((highest * 1.02) / step) * step;
	const share = (value) => `${((100 * value) / top).toFixed(2)}%`;
	const lines = Array.from(
		{ length: top / step + 1 },
		(_, i) => `<span class="bench-line" style="bottom:${share(i * step)}">${(i * step).toLocaleString('en')}</span>`
	);
	const groups = rows.map((row) => {
		const times = series.map((s) => `${s.name} ${row[s.key]} ms`).join(', ');
		const bars = series.map(
			(s) =>
				`<span class="bench-column ${s.kind}" style="height:${share(number(row[s.key]))}">${labels ? `<b>${row[s.key]}</b>` : ''}</span>`
		);
		return `<div class="bench-group" title="${row.query}: ${times}"><div class="bench-columns">${bars.join('')}</div><b>${row.query}</b><span>${labels ? row.speed : row.speed.replace('×', '')}</span></div>`;
	});
	return (
		`<div class="bench-scroll"><div class="bench-plot${kind}" role="img" aria-label="${label}">` +
		`<div class="bench-lines">${lines.join('')}</div>${groups.join('')}</div></div>`
	);
}

const PINTAIL = { key: 'pintail', kind: 'bench-pintail', name: 'PintailDB' };
const CPU = { ...PINTAIL, key: 'cpu', name: 'PintailDB on the CPU' };
const GPU = { key: 'gpu', kind: 'bench-gpu', name: 'PintailDB on the GPU' };
const DUCKDB = { key: 'duckdb', kind: 'bench-duckdb', name: 'DuckDB' };

const key = (series) => `<p class="bench-key">${series.map((s) => `<span><i class="${s.kind}"></i>${s.name}</span>`).join('')}</p>`;

/** The chart as HTML; its styles are in app.css. */
export function benchmarkChart() {
	const r = results();
	const queries = r.rows.slice(0, -1);
	const total = r.rows.at(-1);
	const body = r.rows.map(
		(q) => `<tr><th scope="row">${q.query}</th><td>${q.pintail}</td><td>${q.duckdb}</td><td>${q.speed}</td></tr>`
	);
	return (
		`<div class="bench"><p class="bench-title">10 GB of data: ${total.speed} the speed of DuckDB in total</p>` +
		`<p>Milliseconds for each query; lower is faster. Below each query is PintailDB’s speed, with DuckDB’s as 1.</p>` +
		key([PINTAIL, DUCKDB]) +
		columns(queries, [PINTAIL, DUCKDB], {
			label: `Times of the 22 TPC-H queries at 10 GB. In total PintailDB takes ${total.pintail} ms and DuckDB ${total.duckdb} ms.`
		}) +
		`<details><summary>All times as a table</summary><table><thead><tr><th scope="col">Query</th><th scope="col">PintailDB (ms)</th><th scope="col">DuckDB (ms)</th><th scope="col">Speed</th></tr></thead><tbody>${body.join('')}</tbody></table></details>` +
		(r.gpu.length
			? `<p class="bench-title">With the Mac’s GPU</p>` +
				`<p>On Apple silicon, large aggregates over one table run on the GPU by default; joins stay on the CPU. These are repeated runs, with the 10 GB already in memory.</p>` +
				key([CPU, GPU, DUCKDB]) +
				columns(r.gpu, [CPU, GPU, DUCKDB], {
					label: r.gpu.map((q) => `${q.query}: PintailDB ${q.cpu} ms, with the GPU ${q.gpu} ms, DuckDB ${q.duckdb} ms.`).join(' '),
					labels: true,
					kind: ' bench-few'
				})
			: '') +
		`<p class="bench-note">TPC-H, PintailDB ${r.version} and DuckDB ${r.duckdb} on the same files, one processor thread, ${r.machine}, ${r.date}. The first chart is without the GPU.</p></div>`
	);
}
