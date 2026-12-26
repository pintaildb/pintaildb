<script lang="ts">
  // The History dialog: the open notebook's earlier versions, what changed since the one picked, and going back to it.
  import { onMount } from 'svelte';
  import { listVersions, versionChanges, type ChangeLine } from './api.svelte';

  interface Props {
    path: string;
    /** makes the notebook what it was then; throws when it can't */
    onrestore: (id: number) => Promise<void>;
    onclose: () => void;
  }
  let { path, onrestore, onclose }: Props = $props();

  let versions = $state<number[] | null>(null);
  let picked = $state<number | null>(null);
  let changes = $state<ChangeLine[] | null>(null);
  let error = $state('');
  let busy = $state(false);

  onMount(async () => {
    try {
      versions = await listVersions(path);
      if (versions.length) await pick(versions[0]);
    } catch (e) {
      error = (e as Error).message;
    }
  });

  async function pick(id: number) {
    picked = id;
    changes = null;
    error = '';
    try {
      const found = await versionChanges(path, id);
      // another was picked meanwhile
      if (picked === id) changes = found;
    } catch (e) {
      if (picked === id) error = (e as Error).message;
    }
  }

  async function restore() {
    if (picked === null) return;
    busy = true;
    error = '';
    try {
      await onrestore(picked);
    } catch (e) {
      error = (e as Error).message;
      busy = false;
    }
  }

  const time = new Intl.DateTimeFormat(undefined, { hour: '2-digit', minute: '2-digit' });
  const day = new Intl.DateTimeFormat(undefined, { weekday: 'long', month: 'short', day: 'numeric', year: 'numeric' });
  const full = new Intl.DateTimeFormat(undefined, { dateStyle: 'medium', timeStyle: 'short' });
  /** the versions by day, the newest first */
  const days = $derived.by(() => {
    const out: { name: string; ids: number[] }[] = [];
    const today = day.format(Date.now());
    for (const id of versions ?? []) {
      const name = day.format(id) === today ? 'Today' : day.format(id);
      if (out.at(-1)?.name === name) out.at(-1)!.ids.push(id);
      else out.push({ name, ids: [id] });
    }
    return out;
  });
</script>

<h2 id="dialog-title">Earlier versions of {path}</h2>
{#if versions && !versions.length}
  <p>None yet. One is kept every few minutes while you edit, and before a cell is dropped.</p>
{:else if versions}
  <div class="history">
    <div class="versions" role="group" aria-label="Versions">
      {#each days as d (d.name)}
        <h3>{d.name}</h3>
        {#each d.ids as id (id)}
          <button type="button" aria-pressed={picked === id} onclick={() => pick(id)} title={full.format(id)}>{time.format(id)}</button>
        {/each}
      {/each}
    </div>
    <div class="since">
      <h3>{picked === null ? '' : `Changed since ${full.format(picked)}`}</h3>
      <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
      <div class="lines" role="region" aria-label="What changed since then" tabindex="0">
        {#if changes?.length}
          {#each changes as line, i (i)}<div class={line.kind}>{line.text}</div>{/each}
        {:else if changes}
          <p>Nothing: the notebook is as it was then.</p>
        {/if}
      </div>
    </div>
  </div>
  <p class="hint">Restoring takes these changes back. The notebook as it is now is kept as a version too. Results aren't kept in versions.</p>
{/if}
{#if error}<p class="formerr" role="alert">{error}</p>{/if}
<div class="actions">
  <button class="btn" type="button" onclick={onclose}>Close</button>
  {#if versions?.length}
    <button class="btn pri" type="button" onclick={restore} disabled={busy || !changes?.length}>{busy ? 'Restoring…' : 'Restore this version'}</button>
  {/if}
</div>

<style>
  h3 { font: 600 12.5px Inter, system-ui, sans-serif; color: var(--mute); margin: 0 0 6px; }
  .history { display: grid; grid-template-columns: 170px minmax(0, 1fr); gap: 16px; height: min(52vh, 460px); }
  .versions { overflow-y: auto; border-right: 1px solid var(--line); padding: 2px 10px 2px 2px; }
  .versions button { display: block; width: 100%; text-align: left; border: 0; background: none; color: var(--ink); font: 14px Inter, system-ui, sans-serif; font-variant-numeric: tabular-nums; padding: 5px 8px; border-radius: 6px; cursor: pointer; }
  .versions button:hover { background: var(--active); }
  .versions button:focus-visible, .lines:focus-visible { outline: 2px solid var(--acc); outline-offset: -2px; }
  .versions button[aria-pressed='true'] { background: var(--cell-on-cursor-line); }
  .versions button + h3 { margin-top: 12px; }
  .since { display: flex; flex-direction: column; min-width: 0; min-height: 0; }
  .lines { flex: 1; overflow: auto; border: 1px solid var(--line); border-radius: 8px; padding: 8px 10px; font: 12.5px/1.5 var(--mono); }
  .lines div { white-space: pre-wrap; overflow-wrap: anywhere; min-height: 1.5em; }
  .lines p { font: 14px Inter, system-ui, sans-serif; color: var(--mute); margin: 0; }
  .lines .head { font-weight: 700; }
  .lines .head:not(:first-child) { margin-top: 10px; }
  .lines .added { color: var(--ok); }
  .lines .removed { color: var(--err); }
  .lines .hunk { color: var(--mute); }
  .hint { color: var(--mute); font-size: 13px; margin: 10px 0 0; }
  @media (max-width: 760px) {
    .history { grid-template-columns: 1fr; grid-template-rows: 120px minmax(0, 1fr); }
    .versions { border-right: 0; border-bottom: 1px solid var(--line); }
  }
</style>
