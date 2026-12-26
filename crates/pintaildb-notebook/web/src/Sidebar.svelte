<script lang="ts">
  // The notebooks in the folder and the outline of the open one. Each section folds by its heading; the page keeps
  // which are folded. (The tables are in a panel of their own, on the right, or in the sidebar's Data pane.)
  import { onMount } from 'svelte';
  import type { Listed } from './api.svelte';
  import { store } from './notebook';
  import Connections from './Connections.svelte';

  import type { OutlineItem } from './notebook';

  interface Props {
    /** all of it; or the notebooks and outline, or the connections (the two panes, with the data in the sidebar) */
    part: 'all' | 'files' | 'connections';
    dir: string;
    notebooks: Listed[];
    current: string | null;
    /** list the Untitled notebook: it is open, or this browser keeps cells of it */
    untitled: boolean;
    onuntitled: () => void;
    onopen: (path: string) => void;
    onnew: () => void;
    /** read the folder's notebooks again */
    onrefresh: () => void;
    /** show the notebooks deleted */
    ontrash: () => void;
    /** the Markdown headings and named cells, in order; the one in view; going to one */
    outline: OutlineItem[];
    inView: string | null;
    onjump: (id: string) => void;
    /** the connections the open notebook uses, by name; whether it can name some (it has a file) */
    connections: string[];
    canUse: boolean;
    onconnections: (names: string[]) => void;
    /** a shared server's connections are its operator's: no section */
    withConnections?: boolean;
  }
  let { part, dir, notebooks, current, untitled, onuntitled, onopen, onnew, onrefresh, ontrash, outline, inView, onjump, connections, canUse, onconnections, withConnections = true }: Props = $props();
  let panel = $state<Connections>();

  const FOLDED = 'pintaildb-notebook-folded';
  type Section = 'notebooks' | 'outline' | 'connections';
  let folded = $state<Record<Section, boolean>>({ notebooks: false, outline: false, connections: false, ...store.get(FOLDED, {}) });
  function fold(section: Section) {
    folded[section] = !folded[section];
    store.set(FOLDED, $state.snapshot(folded));
  }

  // a notebook is its name; its folder follows, muted, and is cut first; how long ago it changed is on the right
  const folderName = $derived(dir.split(/[\\/]/).filter(Boolean).pop() ?? dir);
  function parts(path: string): { name: string; folder: string } {
    const at = path.lastIndexOf('/');
    return { name: path.slice(at + 1).replace(/\.pnb$/, ''), folder: at < 0 ? '' : path.slice(0, at) };
  }
  let now = $state(Date.now());
  onMount(() => {
    const tick = setInterval(() => (now = Date.now()), 60_000);
    return () => clearInterval(tick);
  });
  const day = new Intl.DateTimeFormat(undefined, { month: 'short', day: 'numeric' });
  const dayYear = new Intl.DateTimeFormat(undefined, { month: 'short', day: 'numeric', year: 'numeric' });
  const full = new Intl.DateTimeFormat(undefined, { dateStyle: 'medium', timeStyle: 'short' });
  function age(seconds: number): string {
    if (!seconds) return '';
    const ms = seconds * 1000;
    const minutes = Math.floor((now - ms) / 60_000);
    if (minutes < 1) return 'now';
    if (minutes < 60) return `${minutes} min`;
    if (minutes < 24 * 60) return `${Math.floor(minutes / 60)} h`;
    return new Date(ms).getFullYear() === new Date(now).getFullYear() ? day.format(ms) : dayYear.format(ms);
  }
</script>

{#snippet chevron(shut: boolean)}
  <svg class="chev" class:shut viewBox="0 0 10 10" width="10" height="10" aria-hidden="true"><path d="M2 3.5 5 6.5 8 3.5" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" /></svg>
{/snippet}

<aside class="side">
  {#if part !== 'connections'}
  <section>
    <div class="head">
      <h2>
        <button class="fold" type="button" onclick={() => fold('notebooks')} aria-expanded={!folded.notebooks} aria-controls="side-notebooks">{@render chevron(folded.notebooks)}Notebooks</button>
      </h2>
      <span class="tools">
        <button class="small icon" type="button" onclick={onrefresh} aria-label="Read the notebook list again" title="Read the folder again (it is also read when you come back to the page)">↻</button>
        <button class="small" type="button" onclick={onnew}>New</button>
      </span>
    </div>
    {#if !folded.notebooks}
      <div id="side-notebooks">
        <p class="dir" title={dir}>in <span>{folderName}</span></p>
        <ul class="list nb">
          {#if untitled}
            <li>
              <button type="button" class:active={current === null} onclick={onuntitled} title="Kept in this browser, not in a file">
                <span class="name">Untitled</span> <span class="folder">(unsaved)</span>
              </button>
            </li>
          {/if}
          {#each notebooks as n (n.path)}
            {@const p = parts(n.path)}
            <li>
              <button
                type="button"
                class:active={n.path === current}
                onclick={() => onopen(n.path)}
                title="{n.path}{n.modified ? `\nChanged ${full.format(n.modified * 1000)}` : ''}">
                <span class="name">{p.name}</span> <span class="folder">{p.folder}</span> <span class="age">{age(n.modified)}</span>
              </button>
            </li>
          {:else}
            {#if !untitled}<li class="empty">No notebooks here yet.</li>{/if}
          {/each}
        </ul>
        <button class="trash" type="button" onclick={ontrash}>Trash</button>
      </div>
    {/if}
  </section>

  <section>
    <div class="head">
      <h2>
        <button class="fold" type="button" onclick={() => fold('outline')} aria-expanded={!folded.outline} aria-controls="side-outline">{@render chevron(folded.outline)}Outline</button>
      </h2>
    </div>
    {#if !folded.outline}
      <nav id="side-outline" aria-label="Outline">
        <ul class="list outline">
          {#each outline as item, i (item.id + i)}
            <li>
              <button
                type="button"
                class:active={item.id === inView}
                aria-current={item.id === inView ? 'location' : undefined}
                style:padding-left="{8 + (item.level - 1) * 12}px"
                onclick={() => onjump(item.id)}
                title={item.named ? `The cell named ${item.text}` : item.text}>
                {#if item.named}<span class="as">as</span> <span class="named">{item.text}</span>{:else}<span class:top={item.level === 1}>{item.text}</span>{/if}
              </button>
            </li>
          {:else}
            <li class="empty">Headings of Markdown cells and named cells show here.</li>
          {/each}
        </ul>
      </nav>
    {/if}
  </section>

  {/if}

  {#if part !== 'files' && withConnections}
  <section>
    <div class="head">
      <h2>
        <button class="fold" type="button" onclick={() => fold('connections')} aria-expanded={!folded.connections} aria-controls="side-connections">{@render chevron(folded.connections)}Connections</button>
      </h2>
      <span class="tools">
        <button class="small" type="button" onclick={() => panel?.add()} aria-label="Add a connection">Add</button>
      </span>
    </div>
    <div hidden={folded.connections}>
      <Connections bind:this={panel} used={connections} onused={onconnections} {canUse} />
    </div>
  </section>
  {/if}
</aside>

<style>
  .side { border-right: 1px solid var(--line); background: var(--panel); padding: 14px 12px; overflow-y: auto; font-size: 14px; }
  section { margin-bottom: 14px; }
  .head { display: flex; align-items: center; justify-content: space-between; margin: 4px 0 6px; }
  h2 { font: 600 13px Inter, system-ui, sans-serif; color: var(--mute); margin: 0; }
  /* the heading folds its section */
  .fold { display: flex; align-items: center; gap: 6px; border: 0; background: none; color: inherit; font: inherit; padding: 2px 4px 2px 2px; margin-left: -2px; border-radius: 4px; cursor: pointer; }
  .fold:hover { color: var(--ink); }
  .fold:focus-visible { outline: 2px solid var(--acc); }
  .chev { flex: none; transition: transform 0.12s; }
  .chev.shut { transform: rotate(-90deg); }
  .dir { font-size: 12px; color: var(--mute); margin: 0 0 6px 18px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .dir span { font-family: var(--mono); font-size: 11.5px; }
  .list { list-style: none; margin: 0 0 4px; padding: 0; }
  .list button { width: 100%; text-align: left; border: 0; background: none; color: var(--ink); font: inherit; padding: 6px 8px; border-radius: 6px; cursor: pointer; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; display: block; }
  .list button:hover { background: var(--active); }
  .list button:focus-visible { outline: 2px solid var(--acc); }
  /* the open notebook: the blue tint of the selected cell */
  .list button.active { background: var(--cell-on-cursor-line); }
  .nb button { display: flex; align-items: baseline; gap: 6px; }
  /* the name takes what it needs; the folder gets what is left, so it is cut first */
  .nb .name { flex: 0 1 auto; overflow: hidden; text-overflow: ellipsis; }
  .nb .folder { flex: 1 1 0; overflow: hidden; text-overflow: ellipsis; color: var(--mute); font-size: 12px; }
  /* a long name still leaves the start of its folder in view */
  .nb .folder:not(:empty) { min-width: 4.5em; }
  .nb .age { flex: none; color: var(--mute); font-size: 11.5px; font-variant-numeric: tabular-nums; }
  .trash { border: 0; background: none; color: var(--mute); font: 13px Inter, system-ui, sans-serif; padding: 4px 8px; border-radius: 6px; cursor: pointer; }
  .trash:hover { color: var(--ink); background: var(--active); }
  .trash:focus-visible { outline: 2px solid var(--acc); }
  .empty { color: var(--mute); font-size: 13px; padding: 4px 8px; }
  .outline button { padding-top: 4px; padding-bottom: 4px; font-size: 13.5px; }
  .outline .top { font-weight: 600; }
  .outline .as { color: var(--mute); font-size: 12px; }
  .outline .named { font: 12.5px var(--mono); }
  /* × shows on the entry under the pointer or with the focus */
  .small { font: 500 13px Inter, sans-serif; border: 1px solid var(--line); background: var(--bg); color: var(--ink); border-radius: 6px; padding: 3px 10px; cursor: pointer; }
  .small:hover { border-color: var(--ink); }
  .tools { display: flex; gap: 4px; }
  .small.icon { padding: 3px 7px; }
</style>
