<script lang="ts">
  // The profile of a table's column, in the tables panel under the column: read by the server on a connection of its
  // own (all the table's rows, or a sample of a large table's), so the result a cell has open stays open.
  import { onMount } from 'svelte';
  import { profileColumn, type SchemaColumn, type SchemaTable, type TableProfile } from './api.svelte';
  import ColumnProfile from './ColumnProfile.svelte';

  interface Props {
    table: SchemaTable;
    column: SchemaColumn;
  }
  let { table, column }: Props = $props();

  let shown = $state<{ kind: 'loading' } | { kind: 'ok'; p: TableProfile } | { kind: 'error'; message: string }>({ kind: 'loading' });
  onMount(() => {
    let live = true;
    profileColumn(table, column.name)
      .then((p) => live && (shown = { kind: 'ok', p }))
      .catch((e: Error) => live && (shown = { kind: 'error', message: e.message }));
    return () => {
      live = false;
    };
  });
  const fmt = new Intl.NumberFormat();
  const of = (p: TableProfile) =>
    p.sampled_from !== undefined
      ? `of a sample of ${fmt.format(p.rows)} of its ${fmt.format(p.sampled_from)} rows`
      : `of all ${fmt.format(p.rows)} ${p.rows === 1 ? 'row' : 'rows'}${table.view ? ' of the view' : ''}`;
</script>

<div class="stats" aria-live="polite">
  {#if shown.kind === 'loading'}
    <p class="mute">Profiling {column.name}…</p>
  {:else if shown.kind === 'error'}
    <p class="err">{shown.message}</p>
  {:else}
    <ColumnProfile p={shown.p} {column} of={of(shown.p)} approx />
  {/if}
</div>

<style>
  .stats { padding: 0 2px 0 6px; font-family: Inter, system-ui, sans-serif; }
  p { margin: 2px 0 6px; font-size: 12.5px; padding: 4px 8px; }
  .mute { color: var(--mute); }
  .err { color: var(--err); white-space: pre-wrap; overflow-wrap: anywhere; }
</style>
