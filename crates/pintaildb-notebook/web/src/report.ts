// A notebook as a report to read elsewhere: one HTML file that opens offline (its Markdown rendered, each SQL cell's
// code, its first rows and its chart), or Markdown. Made in the page from what the cells show; nothing runs.

import type { Table } from 'apache-arrow';
import type { ChartSpec } from './chart';
import { markdownTable } from './copy';
import { columnOf } from './format';
import { renderMarkdown } from './markdown';

/** What a SQL cell shows, for the report. */
export type Shown =
  | { kind: 'none' }
  | {
      kind: 'rows';
      table: Table;
      /** all the rows are loaded */
      done: boolean;
      /** what the line above the rows says of a statement's result ("Done · 3 rows changed"); null for a query */
      summary: string | null;
      /** the chart, when its tab is open */
      chart: ChartSpec | null;
      chartOpen: boolean;
      /** the columns hidden in the table, by name: left out of the report's table */
      hidden?: string[];
      /** whether the result held to what the cell expects, when it expects something */
      expect?: { pass: boolean; text: string } | null;
    }
  | { kind: 'error'; message: string }
  | { kind: 'stopped'; message: string };

export type ReportCell =
  | { kind: 'markdown'; source: string }
  | { kind: 'input'; name: string; value: string; type: string }
  | { kind: 'sql'; source: string; name?: string; shown: Shown };

export interface ReportOptions {
  /** show each SQL cell's code */
  code: boolean;
  /** the most rows of a result shown */
  rows: number;
}

const fmt = new Intl.NumberFormat('en');

/** The first `n` rows of `table`, as text (NULL as null), and the column names and types; without the columns
 * `hidden`. */
function firstRows(table: Table, n: number, hidden: string[] = []) {
  const all = table.schema.fields.map(columnOf);
  const kept = all.map((_, ci) => ci).filter((ci) => !hidden.includes(all[ci].name));
  const columns = kept.map((ci) => all[ci]);
  const rows: (string | null)[][] = [];
  let left = n;
  for (const batch of table.batches) {
    for (let i = 0; i < batch.numRows && left > 0; i++, left--) {
      rows.push(kept.map((ci) => (all[ci].full ?? all[ci].text)(batch.data.children[ci], i)));
    }
    if (left <= 0) break;
  }
  return { columns, rows };
}

/** "12 rows", "the first 50 of 2,000 rows", "the first 50 of the 5,000 rows loaded". */
function rowsLine(total: number, shown: number, done: boolean): string {
  const of = `${fmt.format(total)} ${total === 1 ? 'row' : 'rows'}`;
  if (shown >= total) return done ? of : `${of} loaded`;
  return done ? `the first ${fmt.format(shown)} of ${of}` : `the first ${fmt.format(shown)} of the ${of} loaded`;
}

const escape = (s: string) => s.replaceAll('&', '&amp;').replaceAll('<', '&lt;').replaceAll('>', '&gt;').replaceAll('"', '&quot;');

/** The report as one HTML file: no script, nothing fetched (a content policy says so), its style inline. */
export async function reportHtml(title: string, cells: ReportCell[], options: ReportOptions, made = new Date()): Promise<string> {
  // the charting code loads only when a chart is drawn, as the Chart tab's does
  const charted = cells.some((c) => c.kind === 'sql' && c.shown.kind === 'rows' && c.shown.chartOpen && !c.shown.summary);
  const chartSvg = charted ? (await import('./chartOptions')).chartSvg : () => null;
  const parts: string[] = [];
  const inputs = cells.filter((c): c is Extract<ReportCell, { kind: 'input' }> => c.kind === 'input');
  for (const c of cells) {
    if (c.kind === 'markdown') {
      parts.push(`<section class="md">${renderMarkdown(c.source)}</section>`);
    } else if (c.kind === 'input') {
      parts.push(
        `<section class="input"><span class="label">$${escape(c.name)}</span> <span class="value">${c.value === '' ? '<i>NULL</i>' : escape(c.value)}</span></section>`,
      );
    } else {
      const out: string[] = [];
      if (options.code) {
        const name = c.name ? `<div class="name">as ${escape(c.name)}</div>` : '';
        out.push(`${name}<pre class="sql"><code>${escape(c.source)}</code></pre>`);
      }
      const s = c.shown;
      if (s.kind === 'rows' && s.expect) out.push(`<p class="expect ${s.expect.pass ? 'pass' : 'fail'}">${s.expect.pass ? '✓' : '✗'} ${escape(s.expect.text)}</p>`);
      if (s.kind === 'none') out.push('<p class="note">Not run.</p>');
      else if (s.kind === 'error') out.push(`<pre class="error">${escape(s.message)}</pre>`);
      else if (s.kind === 'stopped') out.push(`<p class="note">${escape(s.message)}</p>`);
      else if (s.summary) out.push(`<p class="note">${escape(s.summary)}</p>`);
      else {
        const svg = s.chartOpen ? chartSvg(s.table, s.chart) : null;
        if (svg) out.push(`<figure class="chart">${svg}</figure>`);
        const { columns, rows } = firstRows(s.table, options.rows, s.hidden);
        out.push(`<p class="note">${escape(rowsLine(s.table.numRows, rows.length, s.done))}</p>`);
        if (columns.length) {
          const head = columns.map((col) => `<th${col.numeric ? ' class="num"' : ''}>${escape(col.name)}<span>${escape(col.type)}</span></th>`).join('');
          const body = rows
            .map(
              (r) =>
                `<tr>${r.map((v, i) => (v === null ? '<td class="null">NULL</td>' : `<td${columns[i].numeric ? ' class="num"' : ''}>${escape(v)}</td>`)).join('')}</tr>`,
            )
            .join('\n');
          out.push(`<div class="scroll"><table><thead><tr>${head}</tr></thead><tbody>\n${body}\n</tbody></table></div>`);
        }
      }
      parts.push(`<section class="cell">${out.join('\n')}</section>`);
    }
  }
  const inputsLine = inputs.length ? ` · with ${inputs.map((i) => `$${escape(i.name)} = ${i.value === '' ? 'NULL' : escape(i.value)}`).join(', ')}` : '';
  return `<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'; img-src data:">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="generator" content="PintailDB Notebook">
<title>${escape(title)}</title>
<style>${STYLE}</style>
</head>
<body>
<header><h1 class="title">${escape(title)}</h1><p class="made">Made ${escape(made.toLocaleString('en', { dateStyle: 'medium', timeStyle: 'short' }))} with PintailDB Notebook${inputsLine}</p></header>
<main>
${parts.join('\n')}
</main>
</body>
</html>
`;
}

/** The report as Markdown: the Markdown as written, SQL in fenced blocks, results as tables; charts left out. */
export function reportMarkdown(title: string, cells: ReportCell[], options: ReportOptions): string {
  const parts: string[] = [`# ${title}`];
  for (const c of cells) {
    if (c.kind === 'markdown') parts.push(c.source.trim());
    else if (c.kind === 'input') parts.push(`**$${c.name}** = ${c.value === '' ? 'NULL' : `\`${c.value.replaceAll('`', "'")}\``}`);
    else {
      if (options.code) {
        // a fence longer than any run of backticks in the SQL
        const fence = '`'.repeat(Math.max(3, ...[...c.source.matchAll(/`+/g)].map((m) => m[0].length + 1)));
        parts.push(`${c.name ? `*as ${c.name}*\n\n` : ''}${fence}sql\n${c.source}\n${fence}`);
      }
      const s = c.shown;
      if (s.kind === 'rows' && s.expect) parts.push(s.expect.pass ? `✓ ${s.expect.text}` : `**✗ ${s.expect.text}**`);
      if (s.kind === 'none') parts.push('*Not run.*');
      else if (s.kind === 'error' || s.kind === 'stopped') parts.push(`> ${s.message.replace(/\n/g, '\n> ')}`);
      else if (s.summary) parts.push(`*${s.summary}*`);
      else {
        const { columns, rows } = firstRows(s.table, options.rows, s.hidden);
        parts.push(`*${rowsLine(s.table.numRows, rows.length, s.done)}*`);
        // a value is text, not markup, in a viewer that renders HTML in Markdown
        const text = (v: string | null) => (v === null ? null : v.replaceAll('&', '&amp;').replaceAll('<', '&lt;').replaceAll('>', '&gt;'));
        if (columns.length) parts.push(markdownTable(columns.map((col) => text(col.name)!), rows.map((r) => r.map(text))));
      }
    }
  }
  return `${parts.join('\n\n')}\n`;
}

const STYLE = `
:root { color-scheme: light; --ink: #1c2024; --mute: #5f6670; --line: #e3e6ea; --panel: #f7f8fa; --kw: #2459c9; --err: #b42318; }
* { box-sizing: border-box; }
body { margin: 0; font: 15px/1.55 Inter, system-ui, -apple-system, 'Segoe UI', sans-serif; color: var(--ink); background: #fff; }
header, main { max-width: 900px; margin: 0 auto; padding: 0 24px; }
header { padding-top: 32px; border-bottom: 1px solid var(--line); margin-bottom: 8px; }
.title { margin: 0 0 4px; font-size: 26px; }
.made { margin: 0 0 16px; color: var(--mute); font-size: 13px; }
section { margin: 18px 0; }
.md h1, .md h2, .md h3 { line-height: 1.25; margin: 1.2em 0 0.4em; }
.md img { max-width: 100%; }
.md code, .sql, .error { font: 13px/1.5 ui-monospace, 'SF Mono', Menlo, Consolas, monospace; }
.md code { background: var(--panel); padding: 1px 5px; border-radius: 4px; }
.md pre { background: var(--panel); padding: 10px 12px; border-radius: 8px; overflow: auto; }
.md pre code { background: none; padding: 0; }
.md table { border-collapse: collapse; }
.md th, .md td { border: 1px solid var(--line); padding: 4px 8px; }
.md blockquote { margin: 0; padding-left: 12px; border-left: 3px solid var(--line); color: var(--mute); }
.input { display: inline-flex; gap: 8px; align-items: baseline; border: 1px solid var(--line); border-radius: 8px; padding: 6px 12px; background: var(--panel); margin-right: 8px; }
.input .label { font: 600 12px ui-monospace, Menlo, monospace; color: var(--mute); }
.input .value { font: 14px ui-monospace, Menlo, monospace; }
.cell .name { font: 12px ui-monospace, Menlo, monospace; color: var(--mute); margin-bottom: 4px; }
.sql { margin: 0; background: var(--panel); border: 1px solid var(--line); border-radius: 8px; padding: 10px 12px; overflow: auto; white-space: pre-wrap; }
.error { margin: 8px 0 0; color: var(--err); white-space: pre-wrap; background: #fdecea; border-radius: 8px; padding: 10px 12px; }
.note { margin: 8px 0 4px; color: var(--mute); font-size: 13px; }
.expect { margin: 8px 0 4px; font-size: 13px; font-weight: 600; }
.expect.pass { color: #1f7a4d; }
.expect.fail { color: var(--err); }
.chart { margin: 10px 0; }
.chart svg { max-width: 100%; height: auto; }
.scroll { overflow: auto; border: 1px solid var(--line); border-radius: 8px; }
table { border-collapse: collapse; font-size: 13px; width: max-content; min-width: 100%; }
thead th { position: sticky; top: 0; background: var(--panel); text-align: left; font-weight: 600; padding: 6px 10px; border-bottom: 1px solid var(--line); white-space: nowrap; }
th span { display: block; font: 400 10.5px ui-monospace, Menlo, monospace; color: var(--mute); }
td { padding: 4px 10px; border-bottom: 1px solid var(--line); white-space: pre; font-variant-numeric: tabular-nums; }
tr:last-child td { border-bottom: 0; }
.num { text-align: right; }
.null { color: var(--mute); font-style: italic; }
@media print { header, main { max-width: none; } .scroll { overflow: visible; border: 0; } thead th { position: static; } section { break-inside: avoid; } }
`;
