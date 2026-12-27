<script lang="ts">
  // A column's profile: NULLs, distinct values, min, max, mean, and a histogram of numbers or the commonest values.
  // Under a result, of the rows the grid shows (`profile.ts`); in the tables panel, of a table, worked out by the server.
  import type { Profile } from './profile';

  interface Props {
    p: Profile;
    column: { name: string; type: string };
    /** what the rows are, for the line under the head ("the 5,000 rows loaded so far") */
    of: string;
    /** the distinct count is an estimate */
    approx?: boolean;
    /** without it, the profile has no head of its own (its place says whose it is) */
    onclose?: () => void;
  }
  let { p, column, of, approx = false, onclose }: Props = $props();

  const fmt = new Intl.NumberFormat();
  const num = new Intl.NumberFormat(undefined, { maximumSignificantDigits: 6 });
  const percent = (n: number) => (p.rows ? `${((100 * n) / p.rows).toFixed(n && n < p.rows / 1000 ? 2 : 1)}%` : '0%');
  const shown = (v: number | string | null) => (v === null ? '—' : typeof v === 'number' ? num.format(v) : v);
  const tallest = $derived(p.histogram ? Math.max(1, ...p.histogram.map((b) => b.count)) : 1);
  const commonest = $derived(Math.max(1, ...p.top.map((t) => t.count), p.other));
</script>

<div class="profile" class:bare={!onclose} role="region" aria-label="Profile of {column.name}">
  {#if onclose}
    <div class="phead">
      <b>{column.name}</b><span class="type">{column.type}</span><span class="of">{of}</span>
      <span class="sp"></span>
      <button type="button" aria-label="Close the profile" onclick={onclose}>✕</button>
    </div>
  {:else}
    <p class="of bare-of">{of}</p>
  {/if}
  <dl class="stats">
    <div><dt>Rows</dt><dd>{fmt.format(p.rows)}</dd></div>
    <div><dt>NULL</dt><dd>{fmt.format(p.nulls)} <span class="mute">({percent(p.nulls)})</span></dd></div>
    <div><dt>Distinct</dt><dd title={approx ? 'An estimate' : undefined}>{p.more ? '≥ ' : approx ? '≈ ' : ''}{fmt.format(p.distinct)}</dd></div>
    <div><dt>Min</dt><dd title={String(p.min ?? '')}>{shown(p.min)}</dd></div>
    <div><dt>Max</dt><dd title={String(p.max ?? '')}>{shown(p.max)}</dd></div>
    {#if p.mean !== null}<div><dt>Mean</dt><dd>{num.format(p.mean)}</dd></div>{/if}
  </dl>
  {#if p.histogram}
    <div class="hist" role="img" aria-label="Histogram of {column.name}, {p.histogram.length} bars from {shown(p.min)} to {shown(p.max)}">
      {#each p.histogram as b, i (i)}
        <span class="bar" style:height="{Math.max(b.count ? 4 : 0, (100 * b.count) / tallest)}%" title="{num.format(b.from)} to {num.format(b.to)}: {fmt.format(b.count)} rows"></span>
      {/each}
    </div>
    <div class="axis"><span>{shown(p.min)}</span><span>{shown(p.max)}</span></div>
  {:else if p.top.length}
    <table class="top">
      <caption class="sr">The commonest values of {column.name}</caption>
      <tbody>
        {#each p.top as t (t.value)}
          <tr>
            <th scope="row" title={t.value}>{t.value === '' ? '(empty)' : t.value}</th>
            <td class="meter"><span style:width="{(100 * t.count) / commonest}%"></span></td>
            <td class="n">{fmt.format(t.count)}</td>
            <td class="pc">{percent(t.count)}</td>
          </tr>
        {/each}
        {#if p.other > 0}
          <tr class="rest">
            <th scope="row">other values</th>
            <td class="meter"><span style:width="{(100 * p.other) / commonest}%"></span></td>
            <td class="n">{fmt.format(p.other)}</td>
            <td class="pc">{percent(p.other)}</td>
          </tr>
        {/if}
      </tbody>
    </table>
  {:else}
    <p class="mute none">Every value is NULL.</p>
  {/if}
</div>

<style>
  .profile { margin-top: 6px; border: 1px solid var(--line); border-radius: 8px; background: var(--panel); font-size: 13px; max-width: 560px; }
  .profile.bare { margin: 2px 0 6px; background: var(--bg); }
  .bare-of { margin: 0; padding: 6px 10px 0; }
  .phead { display: flex; align-items: baseline; gap: 8px; padding: 6px 10px; border-bottom: 1px solid var(--line); }
  .phead .sp { flex: 1; }
  .phead button { font: 500 13px Inter, system-ui, sans-serif; border: 1px solid var(--line); background: var(--bg); color: var(--ink); border-radius: 6px; padding: 2px 10px; cursor: pointer; }
  .phead button:focus-visible { outline: 2px solid var(--acc); outline-offset: 1px; }
  .type { font: 11px var(--mono); color: var(--mute); }
  .of, .mute { color: var(--mute); font-size: 12px; }
  .stats { display: flex; flex-wrap: wrap; gap: 6px 22px; margin: 0; padding: 8px 10px; }
  .stats div { min-width: 0; }
  dt { color: var(--mute); font-size: 11.5px; }
  dd { margin: 0; font-variant-numeric: tabular-nums; max-width: 200px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .hist { display: flex; align-items: flex-end; gap: 2px; height: 64px; padding: 0 10px; }
  .bar { flex: 1; background: var(--cell-on-bar); border-radius: 2px 2px 0 0; min-width: 2px; }
  .bar:hover { opacity: 0.75; }
  .axis { display: flex; justify-content: space-between; padding: 2px 10px 8px; color: var(--mute); font-size: 11.5px; font-variant-numeric: tabular-nums; border-top: 1px solid var(--line); margin: 0 10px; padding-inline: 0; }
  .top { width: calc(100% - 20px); margin: 0 10px 8px; border-collapse: collapse; table-layout: fixed; }
  .top th { text-align: left; font: 12.5px var(--mono); font-weight: normal; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; width: 40%; padding: 2px 8px 2px 0; }
  .top .rest th { font-family: Inter, system-ui, sans-serif; color: var(--mute); font-style: italic; }
  .meter span { display: block; height: 10px; background: var(--cell-on-bar); border-radius: 2px; min-width: 1px; }
  .rest .meter span { background: var(--line); }
  .n, .pc { text-align: right; font-variant-numeric: tabular-nums; width: 12%; padding-left: 8px; }
  .pc { color: var(--mute); font-size: 12px; }
  .none { margin: 0; padding: 0 10px 8px; }
  .sr { position: absolute; width: 1px; height: 1px; overflow: hidden; clip-path: inset(50%); white-space: nowrap; }
</style>
