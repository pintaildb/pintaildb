<script lang="ts">
  // The Trash dialog: the notebooks deleted, each to put back or to remove for good (asked twice).
  import { onMount } from 'svelte';
  import { listTrash, removeTrashed, type Trashed } from './api.svelte';

  interface Props {
    /** puts it back and opens it; throws when it can't */
    onrestore: (id: number) => Promise<void>;
    onclose: () => void;
  }
  let { onrestore, onclose }: Props = $props();

  let trash = $state<Trashed[] | null>(null);
  let days = $state(0);
  let error = $state('');
  // the one whose Delete forever was pressed once
  let sure = $state<number | null>(null);
  let busy = $state(false);

  async function read() {
    ({ trash, days } = await listTrash());
  }
  async function attempt(work: () => Promise<void>) {
    busy = true;
    error = '';
    try {
      await work();
    } catch (e) {
      error = (e as Error).message;
    }
    busy = false;
  }
  onMount(() => void attempt(read));

  function remove(id: number) {
    if (sure !== id) {
      sure = id;
      return;
    }
    sure = null;
    void attempt(async () => {
      await removeTrashed(id);
      await read();
    });
  }
  const full = new Intl.DateTimeFormat(undefined, { dateStyle: 'medium', timeStyle: 'short' });
</script>

<h2 id="dialog-title">Trash</h2>
{#if trash && !trash.length}
  <p>No deleted notebooks.</p>
{:else if trash}
  <p>Deleted notebooks stay here for {days} days, with their earlier versions, and are then removed for good.</p>
  <ul>
    {#each trash as t (t.id)}
      <li>
        <span class="what"><b>{t.path}</b><span class="when">{full.format(t.id)}</span></span>
        <button class="btn" type="button" disabled={busy} onclick={() => attempt(() => onrestore(t.id))} aria-label="Restore {t.path}">Restore</button>
        <button class="btn forever" class:sure={sure === t.id} type="button" disabled={busy} onclick={() => remove(t.id)} aria-label={sure === t.id ? `Really delete ${t.path} forever` : `Delete ${t.path} forever`}
          >{sure === t.id ? 'Really delete?' : 'Delete forever'}</button>
      </li>
    {/each}
  </ul>
{/if}
{#if error}<p class="formerr" role="alert">{error}</p>{/if}
<div class="actions"><button class="btn" type="button" onclick={onclose}>Close</button></div>

<style>
  ul { list-style: none; margin: 12px 0 0; padding: 0; max-height: 50vh; overflow-y: auto; }
  li { display: flex; align-items: center; gap: 8px; padding: 8px 2px; border-top: 1px solid var(--line); }
  .what { flex: 1; min-width: 0; font-size: 14px; overflow-wrap: anywhere; }
  .when { display: block; color: var(--mute); font-size: 12.5px; }
  .forever { min-width: 118px; }
  .forever.sure { color: var(--err); border-color: var(--err); }
</style>
