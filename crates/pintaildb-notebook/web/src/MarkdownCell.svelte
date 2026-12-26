<script lang="ts">
  // A Markdown cell: shown rendered; double-click or Enter to edit, Shift+Enter or Escape to show it again.
  import { tick } from 'svelte';
  import Editor, { type RunMode } from './Editor.svelte';
  import { renderMarkdown } from './markdown';

  interface Props {
    source: string;
    autofocus?: boolean;
    onchange: (source: string) => void;
    onran: (mode: RunMode) => void;
    onfocus: () => void;
    /** the cursor went up from the first line or down from the last */
    onleave?: (direction: 'up' | 'down') => void;
  }
  let { source, autofocus = false, onchange, onran, onfocus, onleave }: Props = $props();

  // svelte-ignore state_referenced_locally
  let editing = $state(autofocus || !source.trim());
  // svelte-ignore state_referenced_locally
  let text = $state(source);
  let editor: Editor | undefined = $state();
  let shown: HTMLDivElement | undefined = $state();
  const html = $derived(renderMarkdown(text));

  export function focus(at: 'start' | 'end' = 'end') {
    if (editing) editor?.focus(at);
    else shown?.focus();
  }

  /** Opens the cell to edit and selects `from`..`to` of its text (a match Find moved to). */
  export async function revealText(from: number, to: number) {
    if (!editing) {
      editing = true;
      await tick();
    }
    editor?.select(from, to);
  }

  /** Puts `replacement` in place of `from`..`to` (Find's Replace). */
  export function replaceText(from: number, to: number, replacement: string) {
    if (editing && editor) editor.replace(from, to, replacement, false);
    else {
      text = text.slice(0, from) + replacement + text.slice(to);
      onchange(text);
    }
  }

  function finish(mode?: RunMode) {
    if (text.trim()) editing = false;
    if (mode) onran(mode);
  }

  function edit() {
    editing = true;
    queueMicrotask(() => editor?.focus());
  }
</script>

<div class="md">
  {#if editing}
    <div class="chead"><span class="tag">Markdown</span><span class="hint">Shift+Enter to show</span></div>
    <Editor
      bind:this={editor}
      value={text}
      language="markdown"
      autofocus
      onchange={(v) => ((text = v), onchange(v))}
      onrun={(mode) => finish(mode)}
      onescape={() => finish()}
      {onfocus}
      {onleave}
    />
  {:else}
    <!-- svelte-ignore a11y_no_noninteractive_tabindex, a11y_no_noninteractive_element_interactions -->
    <div
      class="shown"
      bind:this={shown}
      tabindex="0"
      role="article"
      aria-label="Markdown cell; press Enter to edit"
      ondblclick={edit}
      onfocus={onfocus}
      onkeydown={(e) => {
        if (e.key === 'Enter' && !e.shiftKey) {
          e.preventDefault();
          edit();
        } else if ((e.key === 'ArrowUp' || e.key === 'ArrowDown') && onleave) {
          e.preventDefault();
          onleave(e.key === 'ArrowUp' ? 'up' : 'down');
        }
      }}
    >
      {@html html}
    </div>
  {/if}
</div>

<style>
  .chead { display: flex; align-items: center; gap: 8px; padding: 6px 10px; border-bottom: 1px solid var(--line); font-size: 13px; color: var(--mute); }
  .tag { border: 1px solid var(--line); border-radius: 6px; padding: 0 7px; }
  .hint { font-size: 12px; }
  .shown { padding: 12px 18px; outline: none; cursor: text; max-width: 75ch; }
  .shown:focus-visible { box-shadow: inset 0 0 0 2px var(--acc); }
  .shown :global(h1), .shown :global(h2), .shown :global(h3) { font-family: 'Space Grotesk', Inter, system-ui, sans-serif; letter-spacing: -0.02em; line-height: 1.15; margin: 0.4em 0 0.3em; }
  .shown :global(h1) { font-size: 26px; }
  .shown :global(h2) { font-size: 21px; }
  .shown :global(h3) { font-size: 17px; }
  .shown :global(p) { margin: 0.4em 0; }
  .shown :global(code) { background: var(--active); padding: 1px 5px; border-radius: 4px; }
  .shown :global(pre) { background: var(--active); padding: 10px 12px; border-radius: 8px; overflow-x: auto; }
  .shown :global(pre code) { background: none; padding: 0; }
  .shown :global(a) { color: var(--acc); }
  .shown :global(table) { border-collapse: collapse; }
  .shown :global(th), .shown :global(td) { border: 1px solid var(--line); padding: 4px 8px; }
  .shown :global(img) { max-width: 100%; }
</style>
