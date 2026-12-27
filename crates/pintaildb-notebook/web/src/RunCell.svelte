<script lang="ts">
  // A run cell: runs another notebook of the folder, its SQL cells in order, on this notebook's connection, so the
  // views its named cells make (and its tables) are there for the cells after this one. Its inputs keep the values
  // saved in it, unless this cell gives others; a value written $name is this notebook's input of that name.
  import { onMount } from 'svelte';
  import { cancel, readNotebook, runNotebook, type NotebookRun } from './api.svelte';
  import { newId, paramsOf } from './notebook';
  import RunButton from './RunButton.svelte';

  interface Props {
    /** the notebook to run, as a path in the folder; '' when none is picked yet */
    path: string;
    args: Record<string, string>;
    /** the notebooks of the folder */
    notebooks: string[];
    /** this notebook's path; null for Untitled */
    current: string | null;
    autofocus?: boolean;
    onpath: (path: string) => void;
    onargs: (args: Record<string, string>) => void;
    onopen: (path: string) => void;
    onfocus: () => void;
    onrunning: (running: boolean) => void;
    onleave?: (direction: 'up' | 'down') => void;
  }
  let { path, args, notebooks, current, autofocus = false, onpath, onargs, onopen, onfocus, onrunning, onleave }: Props = $props();

  const uid = Math.random().toString(36).slice(2, 8);
  let picker = $state<HTMLSelectElement>();
  // the inputs of the notebook picked, with their saved values; null while read, or when it can't be
  let inputs = $state<{ name: string; type: string; value: string | null }[] | null>(null);
  let readProblem = $state<string | null>(null);
  let outcome = $state<NotebookRun | null>(null);
  let failed = $state<string | null>(null);
  let running = $state(false);
  let ranAt = $state<number | null>(null);
  const clockTime = new Intl.DateTimeFormat(undefined, { hour: '2-digit', minute: '2-digit' });
  let runId: string | null = null;

  export function focus() {
    picker?.focus();
  }
  onMount(() => {
    if (autofocus) focus();
  });

  // the inputs of the notebook picked, read again when another is picked
  $effect(() => {
    const target = path;
    inputs = null;
    readProblem = null;
    if (!target) return;
    readNotebook(target)
      .then((read) => {
        if (target !== path) return;
        if (!read) readProblem = `There is no notebook ${target}.`;
        else inputs = paramsOf(read.notebook.cells);
      })
      .catch((e) => {
        if (target === path) readProblem = e instanceof Error ? e.message : String(e);
      });
  });

  const others = $derived(notebooks.filter((p) => p !== current));
  const ran = $derived(outcome ? outcome.steps.filter((s) => s.kind !== 'notebook') : []);
  const views = $derived(outcome ? outcome.steps.filter((s) => s.view && s.depth === 0).map((s) => s.view!) : []);
  const total = $derived(outcome ? outcome.steps.filter((s) => s.depth === 0).reduce((n, s) => n + s.ms, 0) : 0);

  function setArg(name: string, value: string) {
    const next = { ...args };
    if (value === '') delete next[name];
    else next[name] = value;
    onargs(next);
  }

  /** Runs the notebook; true when every cell of it ran. */
  export async function run(): Promise<boolean> {
    if (!path) {
      failed = 'Pick the notebook to run.';
      outcome = null;
      return false;
    }
    if (running) return false;
    const id = newId();
    runId = id;
    running = true;
    failed = null;
    onrunning(true);
    try {
      const answer = await runNotebook(path, args, current, id);
      outcome = answer;
      return !answer.error;
    } catch (e) {
      outcome = null;
      failed = e instanceof Error ? e.message : String(e);
      return false;
    } finally {
      runId = null;
      running = false;
      ranAt = Date.now();
      onrunning(false);
    }
  }
  export function stop() {
    if (runId) cancel(runId);
  }
  /** Why the last run failed, in a few words. */
  export function problem(): string | null {
    if (failed) return failed;
    const e = outcome?.error;
    if (!e) return null;
    return e.kind === 'INTERRUPT' ? 'Stopped' : e.cell ? `cell ${e.cell} of ${e.path}` : e.message;
  }
  export function hasOutput(): boolean {
    return !!outcome || !!failed;
  }
  export function clear() {
    outcome = null;
    failed = null;
    ranAt = null;
  }

  function keys(e: KeyboardEvent) {
    if (e.key === 'Enter' && (e.shiftKey || e.ctrlKey || e.metaKey) && !e.altKey) {
      e.preventDefault();
      run();
    } else if ((e.key === 'ArrowUp' || e.key === 'ArrowDown') && e.altKey && onleave) {
      e.preventDefault();
      onleave(e.key === 'ArrowUp' ? 'up' : 'down');
    }
  }
  const cellsText = (n: number) => (n === 1 ? '1 cell' : `${n} cells`);
  const where = (e: NonNullable<NotebookRun['error']>) =>
    e.cell ? `cell ${e.cell} of ${e.path}${e.line ? `, line ${e.line}${e.column ? `, column ${e.column}` : ''}` : ''}` : e.path;
</script>

<!-- svelte-ignore a11y_no_static_element_interactions -->
<div class="runcell" onfocusin={onfocus} onkeydown={keys}>
  <div class="chead">
    {#if running}
      <RunButton busy onclick={stop} label="Stop the notebook" title="Stop" />
    {:else}
      <RunButton busy={false} onclick={run} disabled={!path} label="Run the notebook" title={path ? 'Run its cells in order (Shift+Enter)' : 'Pick the notebook to run'} />
    {/if}
    <span class="kind">Notebook</span>
    <label class="pick" class:empty={!path}>
      <span class="sr">Notebook to run</span>
      <select bind:this={picker} value={path} onchange={(e) => onpath((e.currentTarget as HTMLSelectElement).value)}>
        <option value="">{others.length ? 'Pick a notebook…' : 'No other notebook in the folder'}</option>
        {#if path && !others.includes(path)}<option value={path}>{path} (not found)</option>{/if}
        {#each others as p (p)}<option value={p}>{p}</option>{/each}
      </select>
    </label>
    {#if path && others.includes(path)}
      <button type="button" class="icon" onclick={() => onopen(path)} aria-label="Open the notebook" title="Open {path} in place of this notebook"
        ><svg viewBox="0 0 16 16" width="14" height="14" aria-hidden="true"><path d="M9 2.75h4.25V7M13.25 2.75 7.5 8.5M11.5 9.5v3a.75.75 0 0 1-.75.75h-7.5a.75.75 0 0 1-.75-.75v-7.5a.75.75 0 0 1 .75-.75h3" fill="none" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" stroke-linejoin="round" /></svg></button>
    {/if}
    {#if running}
      <span class="spin" aria-hidden="true"></span><span class="count">Running…</span>
    {:else if ranAt !== null}
      <span class="count">Ran {clockTime.format(ranAt)}</span>
    {/if}
  </div>
  {#if path}
    {#if readProblem}
      <p class="note problem" role="alert">{readProblem}</p>
    {:else if inputs && (inputs.length || Object.keys(args).length)}
      <div class="inputs">
      <table class="args" aria-describedby="args-{uid}">
        <caption class="sr" id="args-{uid}">Its inputs: leave one empty to keep the value saved in it, or write $name for an input of this notebook.</caption>
        <tbody>
          {#each inputs as input (input.name)}
            <tr>
              <th scope="row" class="argname">${input.name}</th>
              <td class="argval">
                <input
                  type="text"
                  class:given={(args[input.name] ?? '') !== ''}
                  value={args[input.name] ?? ''}
                  placeholder={input.value === null ? 'NULL' : input.value || "''"}
                  aria-label="Value for ${input.name}"
                  spellcheck="false"
                  autocomplete="off"
                  onchange={(e) => setArg(input.name, (e.currentTarget as HTMLInputElement).value)} />
              </td>
              <td class="saved">
                {#if (args[input.name] ?? '') === ''}<span class="keeps">keeps</span>{:else}saved{/if}
                <code>{input.value === null ? 'NULL' : input.value || "''"}</code>
                <span class="argtype">{input.type}</span>
              </td>
            </tr>
          {/each}
          {#each Object.keys(args).filter((a) => !inputs!.some((i) => i.name === a)) as gone (gone)}
            <tr>
              <th scope="row" class="argname gone">${gone}</th>
              <td colspan="2" class="problem">is no input of {path} <button type="button" class="link" onclick={() => setArg(gone, '')}>Remove</button></td>
            </tr>
          {/each}
        </tbody>
      </table>
      {#if inputs.length}<p class="hint">Empty keeps the saved value; <code>$name</code> passes this notebook's input.</p>{/if}
      </div>
    {/if}
  {/if}
  {#if failed}
    <p class="out bad problem" role="alert">{failed}</p>
  {:else if outcome}
    <div class="out" class:bad={!!outcome.error} role="status">
      {#if outcome.error}
        <p class="line problem">
          <svg class="mark" viewBox="0 0 16 16" width="14" height="14" aria-hidden="true"><circle cx="8" cy="8" r="6.25" fill="none" stroke="currentColor" stroke-width="1.4" /><path d="M8 4.75v4M8 11v.25" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" /></svg>
          <span>
            {outcome.error.kind === 'INTERRUPT' ? 'Stopped' : 'Failed'} at {where(outcome.error)}: {outcome.error.message}
            {#if outcome.error.cell && outcome.error.path !== current}
              <button type="button" class="link" onclick={() => onopen(outcome!.error!.path)}>Open {outcome.error.path}</button>
            {/if}
          </span>
        </p>
      {:else}
        <p class="line">
          <svg class="mark ok" viewBox="0 0 16 16" width="14" height="14" aria-hidden="true"><path d="M3.5 8.5 6.5 11.5 12.5 4.75" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" /></svg>
          <span>
            Ran {cellsText(ran.length)} of {path} <span class="ms">in {total} ms</span>{#if views.length}; the cells below can read{#each views as v, i (v)}{i ? ', ' : ' '}<code class="view">{v}</code>{/each}{/if}.
          </span>
        </p>
      {/if}
      {#if outcome.steps.length}
        <details>
          <summary><svg class="chev" viewBox="0 0 10 10" width="10" height="10" aria-hidden="true"><path d="M2 3.5 5 6.5 8 3.5" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" /></svg>The cells it ran</summary>
          <ol class="steps">
            {#each outcome.steps as s, i (i)}
              <li style:padding-left="{s.depth * 16}px">
                <span class="where">{s.path} · cell {s.cell}</span>
                <span>{s.kind === 'notebook' ? 'runs a notebook' : s.kind === 'query' ? 'a query' : 'a statement'}{#if s.view}, view <code class="view">{s.view}</code>{/if}</span>
                <span class="ms">{s.ms} ms</span>
              </li>
            {/each}
          </ol>
        </details>
      {/if}
    </div>
  {/if}
</div>

<style>
  .runcell { font-size: 13px; }
  /* laid out as an SQL cell: the run button, what it runs, a box of its inputs, then what came of it. The right end
     stays clear of the cell's toolbar */
  .chead { display: flex; align-items: center; gap: 8px; padding: 6px 100px 6px 10px; color: var(--mute); }
  @media (max-width: 640px) { .chead { flex-wrap: wrap; padding-right: 10px; } }
  .kind, .count { flex: none; font-size: 12px; }
  .kind { padding-left: 6px; }
  .count { font-variant-numeric: tabular-nums; }
  .pick { min-width: 0; }
  .pick select { field-sizing: content; font: 12.5px var(--mono); border: 1px solid var(--line); border-radius: 999px; background: var(--panel); color: var(--ink); padding: 3px 10px; max-width: min(44ch, 100%); text-overflow: ellipsis; cursor: pointer; }
  .pick.empty select { background: var(--bg); color: var(--mute); border-style: dashed; }
  .icon { flex: none; display: inline-flex; align-items: center; justify-content: center; width: 24px; height: 24px; border: 0; border-radius: 6px; background: none; color: var(--mute); cursor: pointer; }
  .icon:hover { background: var(--active); color: var(--ink); }
  select:focus-visible, .argval input:focus-visible, .link:focus-visible, .icon:focus-visible { outline: 2px solid var(--acc); outline-offset: 1px; }
  .spin { width: 12px; height: 12px; border: 2px solid var(--line); border-top-color: var(--ink); border-radius: 50%; animation: spin 0.8s linear infinite; }
  @keyframes spin { to { transform: rotate(360deg); } }
  @media (prefers-reduced-motion: reduce) { .spin { animation: none; } }
  .link { border: 0; background: none; color: var(--acc); font: 500 12.5px Inter, system-ui, sans-serif; padding: 2px 4px; cursor: pointer; }
  .link:hover { text-decoration: underline; }
  .note { margin: 0; padding: 0 12px 10px; }
  .inputs { --line: var(--code-line); margin: 0 10px 10px; background: var(--code); border: 1px solid var(--line); border-radius: 8px; }
  .args { width: 100%; border-collapse: collapse; }
  .args tr + tr th, .args tr + tr td { border-top: 1px solid var(--line); }
  .argname { width: 1%; white-space: nowrap; text-align: left; font: 400 12.5px var(--mono); color: var(--ink); padding: 5px 12px; }
  .argname.gone { color: var(--err); text-decoration: line-through; }
  .argval { width: 1%; padding: 4px 6px; }
  .argval input { font: 13px var(--mono); border: 1px solid var(--line); border-radius: 6px; background: var(--bg); color: var(--ink); padding: 3px 8px; width: 20ch; }
  .argval input.given { border-color: var(--acc); }
  .argval input::placeholder { color: var(--mute); opacity: 0.7; }
  .saved { padding: 4px 12px; color: var(--mute); font-size: 12px; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; max-width: 0; width: 100%; }
  .keeps { color: var(--ink); }
  .argtype { font: 11px var(--mono); color: var(--mute); margin-left: 6px; }
  .hint { margin: 0; padding: 4px 12px 8px; color: var(--mute); font-size: 11.5px; }
  .out { --line: var(--result-line); margin: 0; padding: 8px 12px 10px; border-top: 1px solid var(--cell-line); border-radius: 0 0 9px 9px; display: flex; flex-direction: column; gap: 6px; background: var(--result); }
  .out.bad { background: var(--errbg); }
  .out p { margin: 0; }
  .line { display: flex; gap: 8px; align-items: baseline; }
  .mark { flex: none; position: relative; top: 2px; }
  .mark.ok { color: var(--ok); }
  .problem { color: var(--err); font-size: 12.5px; }
  code { font: 12px var(--mono); background: var(--panel); padding: 0 4px; border-radius: 4px; }
  code.view { background: var(--sel); color: var(--ink); padding: 1px 7px; border-radius: 999px; }
  summary { display: inline-flex; align-items: center; gap: 4px; list-style: none; cursor: pointer; color: var(--mute); font-size: 12.5px; border-radius: 4px; }
  summary::-webkit-details-marker { display: none; }
  summary:hover { color: var(--ink); }
  summary:focus-visible { outline: 2px solid var(--acc); outline-offset: 1px; }
  .chev { flex: none; transform: rotate(-90deg); }
  details[open] .chev { transform: none; }
  .steps { margin: 6px 0 0; padding: 0; list-style: none; display: flex; flex-direction: column; gap: 2px; font-size: 12.5px; }
  .steps li { display: flex; gap: 10px; }
  .where { font-family: var(--mono); color: var(--ink); min-width: 18ch; }
  .ms { margin-left: auto; color: var(--mute); font-variant-numeric: tabular-nums; }
  .line .ms { margin-left: 0; }
  .sr { position: absolute; width: 1px; height: 1px; overflow: hidden; clip-path: inset(50%); white-space: nowrap; }
</style>
