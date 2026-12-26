<script lang="ts">
  // The first rows of a table or view, beside the tables panel, without a cell: read on the server's second connection,
  // so the result a cell has open stays open. Escape or a click elsewhere closes it.
  import { onMount } from 'svelte';
  import { peekTable, type Peek, type SchemaTable } from './api.svelte';

  interface Props {
    table: SchemaTable;
    /** the button it opened from, which it sits beside and gives the focus back to */
    from: HTMLElement;
    onquery: () => void;
    onclose: () => void;
  }
  let { table, from, onquery, onclose }: Props = $props();

  let shown = $state<{ kind: 'loading' } | { kind: 'ok'; peek: Peek } | { kind: 'error'; message: string }>({ kind: 'loading' });
  let box = $state<HTMLDivElement>();
  // beside the panel the button is in: to its right when there is room, else to its left; inside the window
  const place = (() => {
    const r = from.getBoundingClientRect();
    const panel = from.closest('aside')?.getBoundingClientRect() ?? r;
    const width = Math.min(560, window.innerWidth - 24);
    const left = panel.right + 8 + width <= window.innerWidth - 8 ? panel.right + 8 : Math.max(8, panel.left - width - 8);
    return { left, top: Math.max(8, Math.min(r.top - 8, window.innerHeight - 340)) };
  })();

  onMount(() => {
    let live = true;
    peekTable(table)
      .then((peek) => live && (shown = { kind: 'ok', peek }))
      .catch((e: Error) => live && (shown = { kind: 'error', message: e.message }));
    const away = (e: PointerEvent) => {
      if (box && !box.contains(e.target as Node) && !from.contains(e.target as Node)) onclose();
    };
    const key = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.preventDefault();
        e.stopPropagation();
        onclose();
        from.focus();
      }
    };
    window.addEventListener('pointerdown', away);
    window.addEventListener('keydown', key, true);
    return () => {
      live = false;
      window.removeEventListener('pointerdown', away);
      window.removeEventListener('keydown', key, true);
    };
  });
  const fmt = new Intl.NumberFormat();
</script>

<div class="peek" role="dialog" aria-label="First rows of {table.name}" bind:this={box} style:left="{place.left}px" style:top="{place.top}px">
  <div class="phead">
    <b>{table.name}</b>
    <span class="mute">
      {#if shown.kind === 'ok'}
        {shown.peek.count === null ? `view · first ${shown.peek.rows.length} rows` : `${fmt.format(shown.peek.count)} ${shown.peek.count === 1 ? 'row' : 'rows'}${shown.peek.count > shown.peek.rows.length ? ` · first ${shown.peek.rows.length}` : ''}`}
      {/if}
    </span>
    <span class="sp"></span>
    <button type="button" class="btn" onclick={onquery}>Query</button>
    <button type="button" class="btn" aria-label="Close" onclick={() => (onclose(), from.focus())}>✕</button>
  </div>
  {#if shown.kind === 'loading'}
    <p class="mute pad">Reading…</p>
  {:else if shown.kind === 'error'}
    <p class="err pad">{shown.message}</p>
  {:else if !shown.peek.rows.length}
    <p class="mute pad">No rows.</p>
  {:else}
    <div class="scroll">
      <table>
        <thead>
          <tr>{#each shown.peek.columns as c, i (i)}<th scope="col">{c.name}<span class="type">{c.type.toLowerCase()}</span></th>{/each}</tr>
        </thead>
        <tbody>
          {#each shown.peek.rows as row, r (r)}
            <tr>{#each row as v, i (i)}<td class:null={v === null} title={v ?? 'NULL'}>{v ?? 'NULL'}</td>{/each}</tr>
          {/each}
        </tbody>
      </table>
    </div>
  {/if}
</div>

<style>
  .peek { position: fixed; z-index: 40; width: min(560px, calc(100vw - 24px)); max-height: 340px; display: flex; flex-direction: column; background: var(--bg); border: 1px solid var(--line); border-radius: 10px; box-shadow: 0 10px 32px rgb(0 0 0 / 0.18); font-size: 13px; }
  .phead { display: flex; align-items: center; gap: 8px; padding: 8px 10px; border-bottom: 1px solid var(--line); }
  .phead b { font-family: var(--mono); font-size: 13px; }
  .sp { flex: 1; }
  .mute { color: var(--mute); font-size: 12px; }
  .pad { margin: 0; padding: 12px; }
  .err { color: var(--err); margin: 0; padding: 12px; font: 12.5px var(--mono); white-space: pre-wrap; }
  .btn { font: 500 12.5px Inter, system-ui, sans-serif; border: 1px solid var(--line); background: var(--bg); color: var(--ink); border-radius: 6px; padding: 2px 9px; cursor: pointer; }
  .btn:hover { border-color: var(--ink); }
  .btn:focus-visible { outline: 2px solid var(--acc); outline-offset: 1px; }
  .scroll { overflow: auto; }
  table { border-collapse: collapse; font-variant-numeric: tabular-nums; }
  th, td { padding: 3px 10px; border-bottom: 1px solid var(--line); text-align: left; white-space: nowrap; max-width: 220px; overflow: hidden; text-overflow: ellipsis; }
  th { position: sticky; top: 0; background: var(--panel); font-weight: 600; }
  th .type { display: block; font: 10.5px var(--mono); color: var(--mute); font-weight: normal; }
  td { font: 12.5px var(--mono); }
  td.null { color: var(--mute); font-style: italic; }
</style>
