<script lang="ts">
  // Find and replace in every cell's text, SQL and Markdown: the matches counted, Enter and Shift+Enter move through
  // them (opening a folded SQL or a shown Markdown cell to select one), Replace and Replace all change them in the
  // cells' editors, where Ctrl/⌘+Z undoes them cell by cell.
  import { tick } from 'svelte';
  import type { NotebookCell } from './api.svelte';

  interface Editable {
    revealText?: (from: number, to: number) => Promise<void> | void;
    replaceText?: (from: number, to: number, text: string) => void;
  }
  interface Props {
    cells: NotebookCell[];
    cell: (id: string) => Editable | undefined;
    onclose: () => void;
    /** what was selected when Find opened, to look for */
    initial?: string;
  }
  let { cells, cell, onclose, initial = '' }: Props = $props();

  // svelte-ignore state_referenced_locally
  let query = $state(initial);
  let replacement = $state('');
  let matchCase = $state(false);
  let at = $state(0);
  let input = $state<HTMLInputElement>();
  let replacing = $state(false);

  export async function focus() {
    await tick();
    input?.focus();
    input?.select();
  }

  type Match = { id: string; from: number; to: number };
  const matches = $derived.by((): Match[] => {
    if (!query) return [];
    const pattern = new RegExp(query.replace(/[.*+?^${}()|[\]\\]/g, '\\$&'), matchCase ? 'g' : 'gi');
    const out: Match[] = [];
    for (const c of cells) {
      // an input's value is not text of the notebook to find in
      if (c.kind === 'input') continue;
      for (const m of c.source.matchAll(pattern)) out.push({ id: c.id, from: m.index, to: m.index + m[0].length });
      if (out.length >= 10_000) break;
    }
    return out;
  });
  const current = $derived(matches.length ? matches[Math.min(at, matches.length - 1)] : null);
  const cellsWith = $derived(new Set(matches.map((m) => m.id)).size);

  // Enter on a new search shows the first match; Enter again, the next
  let shownOnce = false;
  const next = () => show(shownOnce ? at + 1 : at);
  async function show(index: number) {
    if (!matches.length) return;
    shownOnce = true;
    at = (index + matches.length) % matches.length;
    const m = matches[at];
    document.querySelector(`[data-cell="${m.id}"]`)?.scrollIntoView({ block: 'nearest' });
    await cell(m.id)?.revealText?.(m.from, m.to);
  }

  function replaceOne() {
    if (!current) return;
    cell(current.id)?.replaceText?.(current.from, current.to, replacement);
    // the next match is now at the same place in the list
    queueMicrotask(() => show(at));
  }

  function replaceAll() {
    const count = matches.length;
    // last first, so the places before stay right
    for (const m of [...matches].reverse()) cell(m.id)?.replaceText?.(m.from, m.to, replacement);
    note = `Replaced ${count} ${count === 1 ? 'match' : 'matches'}`;
    at = 0;
  }
  let note = $state<string | null>(null);
  $effect(() => {
    // a new search starts at the first match, and drops the note of the last replace
    void query;
    void matchCase;
    at = 0;
    note = null;
    shownOnce = false;
  });

  function keys(e: KeyboardEvent) {
    if (e.key === 'Escape') {
      e.preventDefault();
      e.stopPropagation();
      onclose();
    } else if (e.key === 'Enter' && e.currentTarget === input) {
      e.preventDefault();
      if (e.shiftKey) show(at - 1);
      else next();
    } else if (e.key === 'Enter') {
      e.preventDefault();
      replaceOne();
    }
  }
</script>

<div class="find" role="search" aria-label="Find in the notebook">
  <div class="row">
    <button type="button" class="toggle" aria-expanded={replacing} aria-label={replacing ? 'Hide Replace' : 'Show Replace'} onclick={() => (replacing = !replacing)}
      ><svg class="chev" class:shut={!replacing} viewBox="0 0 10 10" width="10" height="10" aria-hidden="true"><path d="M2 3.5 5 6.5 8 3.5" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" /></svg></button>
    <input bind:this={input} bind:value={query} type="search" placeholder="Find in cells" aria-label="Find in cells" spellcheck="false" onkeydown={keys} />
    <button type="button" class="opt" aria-pressed={matchCase} onclick={() => (matchCase = !matchCase)} title="Match case" aria-label="Match case">Aa</button>
    <span class="count" role="status">
      {#if !query}&nbsp;{:else if !matches.length}No matches{:else}{Math.min(at, matches.length - 1) + 1} of {matches.length}{matches.length >= 10_000 ? '+' : ''} · {cellsWith} {cellsWith === 1 ? 'cell' : 'cells'}{/if}
    </span>
    <button type="button" class="nav" onclick={() => show(at - 1)} disabled={!matches.length} aria-label="Previous match" title="Previous (Shift+Enter)">↑</button>
    <button type="button" class="nav" onclick={next} disabled={!matches.length} aria-label="Next match" title="Next (Enter)">↓</button>
    <button type="button" class="nav" onclick={onclose} aria-label="Close Find" title="Close (Escape)">✕</button>
  </div>
  {#if replacing}
    <div class="row">
      <span class="pad"></span>
      <input bind:value={replacement} placeholder="Replace with" aria-label="Replace with" spellcheck="false" onkeydown={keys} />
      <button type="button" class="btn" onclick={replaceOne} disabled={!current}>Replace</button>
      <button type="button" class="btn" onclick={replaceAll} disabled={!matches.length}>Replace all</button>
      {#if note}<span class="count">{note} · Ctrl/⌘+Z in a cell undoes it there</span>{/if}
    </div>
  {/if}
</div>

<style>
  .find { position: sticky; top: 0; z-index: 8; background: var(--bg); border: 1px solid var(--line); border-radius: 10px; padding: 6px 8px; margin-bottom: 12px; box-shadow: 0 4px 16px rgb(0 0 0 / 0.08); display: grid; gap: 6px; }
  .row { display: flex; align-items: center; gap: 6px; flex-wrap: wrap; }
  input { flex: 1; min-width: 160px; max-width: 360px; font: 13px var(--mono); padding: 5px 8px; border: 1px solid var(--line); border-radius: 6px; background: var(--bg); color: var(--ink); }
  .count { color: var(--mute); font-size: 12.5px; font-variant-numeric: tabular-nums; min-width: 9ch; }
  .toggle, .nav, .opt { border: 1px solid transparent; background: none; color: var(--mute); border-radius: 6px; padding: 3px 7px; cursor: pointer; font: 500 13px Inter, system-ui, sans-serif; }
  .toggle:hover, .nav:hover:not(:disabled), .opt:hover { color: var(--ink); background: var(--panel); }
  .opt[aria-pressed='true'] { color: var(--ink); border-color: var(--line); background: var(--panel); }
  .nav:disabled { opacity: 0.4; cursor: default; }
  .pad { width: 26px; }
  .chev { transition: transform 0.12s; }
  .chev.shut { transform: rotate(-90deg); }
  @media (prefers-reduced-motion: reduce) { .chev { transition: none; } }
  .btn { font: 500 13px Inter, system-ui, sans-serif; border: 1px solid var(--line); background: var(--bg); color: var(--ink); border-radius: 6px; padding: 3px 10px; cursor: pointer; }
  .btn:hover:not(:disabled) { border-color: var(--ink); }
  .btn:disabled { opacity: 0.5; cursor: default; }
  input:focus-visible, button:focus-visible { outline: 2px solid var(--acc); outline-offset: 1px; }
</style>
