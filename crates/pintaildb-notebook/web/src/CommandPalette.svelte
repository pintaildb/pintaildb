<script lang="ts" module>
  /** An action the palette runs: its words, the group it shows under, its keys if it has some. */
  export interface Command {
    id: string;
    label: string;
    group: string;
    keys?: string;
    run: () => void;
  }

  /** How well `query` names `c`: every word of it in the label or the group, earlier and at a word's start better;
   * null when a word is missing. */
  export function score(c: Command, query: string): number | null {
    const text = `${c.label} ${c.group}`.toLowerCase();
    let total = 0;
    for (const word of query.toLowerCase().split(/\s+/).filter(Boolean)) {
      const at = text.indexOf(word);
      if (at < 0) return null;
      const start = at === 0 || /\W/.test(text[at - 1]);
      total += at + (start ? 0 : 50) + (at >= c.label.length ? 100 : 0);
    }
    return total;
  }
</script>

<script lang="ts">
  // Ctrl/⌘+K: every action of the page by name, the notebooks to open and the places to go to. Type to narrow,
  // ↑ ↓ to move, Enter to run, Escape to close. A combobox with a list box, as the ARIA pattern has it.
  import { onMount, tick } from 'svelte';

  interface Props {
    commands: Command[];
    onclose: () => void;
  }
  let { commands, onclose }: Props = $props();

  let query = $state('');
  let at = $state(0);
  let input = $state<HTMLInputElement>();
  let list = $state<HTMLUListElement>();
  // whatever had the focus before, to give it back when nothing ran
  const before = document.activeElement as HTMLElement | null;

  const shown = $derived.by(() => {
    if (!query.trim()) return commands.slice(0, 80);
    return commands
      .map((c, i) => ({ c, s: score(c, query.trim()), i }))
      .filter((x) => x.s !== null)
      .sort((a, b) => a.s! - b.s! || a.i - b.i)
      .slice(0, 80)
      .map((x) => x.c);
  });
  $effect(() => {
    void query;
    at = 0;
  });

  onMount(() => {
    input?.focus();
  });

  function close(ran = false) {
    onclose();
    if (!ran) before?.focus?.();
  }
  async function choose(c: Command | undefined) {
    if (!c) return;
    close(true);
    await tick();
    c.run();
  }
  async function move(to: number) {
    if (!shown.length) return;
    at = (to + shown.length) % shown.length;
    await tick();
    list?.querySelector(`#cmd-${at}`)?.scrollIntoView({ block: 'nearest' });
  }
  function keys(e: KeyboardEvent) {
    if (e.key === 'ArrowDown') (e.preventDefault(), move(at + 1));
    else if (e.key === 'ArrowUp') (e.preventDefault(), move(at - 1));
    else if (e.key === 'Enter') (e.preventDefault(), choose(shown[at]));
    else if (e.key === 'Escape') (e.preventDefault(), e.stopPropagation(), close());
    else if (e.key === 'Tab') e.preventDefault();
  }
</script>

<!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_static_element_interactions -->
<div class="scrim" onclick={() => close()}>
  <!-- svelte-ignore a11y_click_events_have_key_events -->
  <div class="palette" role="dialog" aria-modal="true" aria-label="Commands" tabindex="-1" onclick={(e) => e.stopPropagation()}>
    <input
      bind:this={input}
      bind:value={query}
      role="combobox"
      aria-expanded="true"
      aria-controls="cmd-list"
      aria-activedescendant={shown.length ? `cmd-${at}` : undefined}
      aria-autocomplete="list"
      aria-label="Command"
      placeholder="Run a command, open a notebook, go to a heading…"
      spellcheck="false"
      autocomplete="off"
      onkeydown={keys} />
    <ul id="cmd-list" role="listbox" aria-label="Commands" bind:this={list}>
      {#each shown as c, i (c.id)}
        {#if i === 0 || shown[i - 1].group !== c.group}
          <li class="group" role="presentation">{c.group}</li>
        {/if}
        <li id="cmd-{i}" role="option" aria-selected={i === at} class:on={i === at} onclick={() => choose(c)} onpointermove={() => (at = i)}>
          <span class="label">{c.label}</span>{#if c.keys}<kbd>{c.keys}</kbd>{/if}
        </li>
      {:else}
        <li class="none" role="presentation">No command matches.</li>
      {/each}
    </ul>
  </div>
</div>

<style>
  .scrim { position: fixed; inset: 0; z-index: 50; background: rgb(0 0 0 / 0.25); display: flex; justify-content: center; align-items: flex-start; padding-top: 12vh; }
  .palette { width: min(560px, calc(100vw - 24px)); background: var(--bg); border: 1px solid var(--line); border-radius: 12px; box-shadow: 0 16px 48px rgb(0 0 0 / 0.25); overflow: hidden; display: flex; flex-direction: column; max-height: 70vh; }
  input { border: 0; border-bottom: 1px solid var(--line); padding: 14px 16px; font: 15px Inter, system-ui, sans-serif; background: var(--bg); color: var(--ink); outline: none; }
  ul { list-style: none; margin: 0; padding: 6px; overflow: auto; }
  li[role='option'] { display: flex; align-items: center; gap: 12px; padding: 7px 10px; border-radius: 7px; cursor: pointer; font-size: 14px; }
  li.on { background: var(--cell-on-cursor-line); }
  .label { flex: 1; min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  kbd { font: 11.5px var(--mono); color: var(--mute); border: 1px solid var(--line); border-radius: 4px; padding: 1px 6px; background: var(--panel); flex: none; }
  .group { font: 600 11.5px Inter, system-ui, sans-serif; color: var(--mute); padding: 8px 10px 3px; }
  .none { color: var(--mute); padding: 12px 10px; font-size: 13.5px; }
</style>
