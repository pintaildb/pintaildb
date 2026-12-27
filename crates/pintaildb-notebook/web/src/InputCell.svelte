<script lang="ts">
  // An input cell: a value SQL cells read as `$name`. Text, a number, a date, true or false, or one of the values of
  // a query. Changing it runs the cells that read it again (the page does, through `oncommit`).
  import { onMount, tick } from 'svelte';
  import type { InputSpec } from './api.svelte';
  import InputControl from './InputControl.svelte';
  import { cellName } from './notebook';

  interface Props {
    name: string | undefined;
    value: string;
    spec: InputSpec;
    /** the cells that read `$name`, and theirs */
    users: number;
    autofocus?: boolean;
    /** with autofocus: the name, made up, opens to be changed */
    nameFirst?: boolean;
    nameTaken: (name: string) => boolean;
    onname: (name: string) => void;
    onspec: (spec: InputSpec) => void;
    /** a new value, to keep and to run the cells that read it with */
    oncommit: (value: string) => void;
    onfocus: () => void;
    onleave?: (direction: 'up' | 'down') => void;
  }
  let { name, value, spec, users, autofocus = false, nameFirst = false, nameTaken, onname, onspec, oncommit, onfocus, onleave }: Props = $props();

  const uid = Math.random().toString(36).slice(2, 8);

  export function focus() {
    inputControl?.focus();
  }

  // the name, edited in place as a SQL cell's
  let naming = $state(false);
  let nameDraft = $state('');
  let nameProblem = $state<string | null>(null);
  let nameInput = $state<HTMLInputElement>();
  async function editName() {
    nameDraft = name ?? '';
    nameProblem = null;
    naming = true;
    await tick();
    nameInput?.select();
  }
  function commitName(): boolean {
    const draft = nameDraft.trim().replace(/^\$/, '');
    const problem = cellName(draft) ?? (draft.toLowerCase() !== name?.toLowerCase() && nameTaken(draft) ? 'Another cell has this name' : null);
    if (problem) {
      nameProblem = problem;
      return false;
    }
    naming = false;
    if (draft !== name) onname(draft);
    return true;
  }

  function setType(type: InputSpec['type']) {
    // the label, help and place stay; a range is a number's, the query a choice's
    const { label, help, panel, min, max } = spec;
    const next: InputSpec = {
      type,
      ...(type === 'choice' ? { sql: spec.sql ?? '' } : {}),
      ...(label ? { label } : {}),
      ...(help ? { help } : {}),
      ...(panel ? { panel } : {}),
      ...(type === 'number' && min !== undefined ? { min } : {}),
      ...(type === 'number' && max !== undefined ? { max } : {}),
    };
    onspec(next);
    // a value of the old kind would be refused as one of the new
    if (type === 'number' && value !== '' && !NUMBER.test(value)) oncommit('');
    else if (type === 'date' && value !== '' && !/^\d{4}-\d{2}-\d{2}$/.test(value)) oncommit('');
    else if (type === 'boolean' && value !== 'true' && value !== 'false') oncommit('false');
    if (type === 'choice' && spec.sql) inputControl?.load(spec.sql);
  }
  const NUMBER = /^-?(\d+\.?\d*|\.\d+)$/;

  let inputControl = $state<InputControl>();
  let choiceProblem = $state<string | null>(null);
  let loading = $state(false);
  // svelte-ignore state_referenced_locally
  let sqlDraft = $state(spec.sql ?? '');

  onMount(() => {
    if (autofocus) {
      if (!name || nameFirst) editName();
      else focus();
    }
  });

  function leave(e: KeyboardEvent) {
    if ((e.key === 'ArrowUp' || e.key === 'ArrowDown') && e.altKey) {
      e.preventDefault();
      onleave?.(e.key === 'ArrowUp' ? 'up' : 'down');
    }
  }

  const label = $derived(name ? `$${name}` : 'Input');
</script>

<!-- svelte-ignore a11y_no_static_element_interactions -->
<div class="input" onfocusin={onfocus} onkeydown={leave}>
  <div class="bar">
    <svg class="icon" viewBox="0 0 16 16" width="15" height="15" aria-hidden="true"><path d="M2.5 4.5h4M10 4.5h3.5M2.5 11.5h7M13 11.5h.5" fill="none" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" /><circle cx="8.25" cy="4.5" r="1.75" fill="none" stroke="currentColor" stroke-width="1.3" /><circle cx="11.25" cy="11.5" r="1.75" fill="none" stroke="currentColor" stroke-width="1.3" /></svg>
    {#if naming}
      <span class="naming">
        <span class="dollar" aria-hidden="true">$</span>
        <input
          bind:this={nameInput}
          bind:value={nameDraft}
          class:bad={!!nameProblem}
          aria-label="Name of the input"
          aria-invalid={!!nameProblem}
          aria-describedby={nameProblem ? `name-problem-${uid}` : undefined}
          placeholder="name"
          spellcheck="false"
          autocomplete="off"
          oninput={() => (nameProblem = null)}
          onkeydown={(e) => {
            if (e.key === 'Enter') {
              e.preventDefault();
              if (commitName()) focus();
            } else if (e.key === 'Escape') {
              e.preventDefault();
              e.stopPropagation();
              if (name) naming = false;
            }
          }}
          onblur={() => {
            if (!commitName() && name) naming = false;
          }} />
      </span>
    {:else}
      <button
        type="button"
        class="name"
        class:set={!!name}
        onclick={editName}
        aria-label={name ? `Rename $${name}` : 'Name the input'}
        title={name ? `SQL cells read this value as $${name}. Click to rename` : 'Name the input, so SQL cells read it as $name'}>{name ? `$${name}` : '+ name'}</button>
    {/if}
    <span class="eq" aria-hidden="true">=</span>
    <InputControl bind:this={inputControl} {value} {spec} {label} {oncommit} {onspec} bind:loading bind:choiceProblem />
    <span class="users" title="SQL cells that read {label}, and the cells that read theirs: they run again when it changes">
      {#if !name}{:else if users === 0}No cell reads ${name} yet{:else}{users === 1 ? 'Runs 1 cell' : `Runs ${users} cells`} when it changes{/if}
    </span>
    <label class="type">
      <span class="sr">Kind of {label}</span>
      <select value={spec.type} onchange={(e) => setType((e.currentTarget as HTMLSelectElement).value as InputSpec['type'])}>
        <option value="text">Text</option>
        <option value="number">Number</option>
        <option value="date">Date</option>
        <option value="boolean">True or false</option>
        <option value="choice">Choice from a query</option>
      </select>
    </label>
  </div>
  {#if nameProblem}<p class="problem" id="name-problem-{uid}" role="alert">{nameProblem}</p>{/if}
  {#if spec.type === 'choice'}
    <div class="from">
      <label for="choices-{uid}">Values of</label>
      <input
        id="choices-{uid}"
        class="sql"
        bind:value={sqlDraft}
        placeholder="SELECT DISTINCT region FROM sales ORDER BY 1"
        spellcheck="false"
        autocomplete="off"
        onkeydown={(e) => {
          if (e.key === 'Enter') {
            e.preventDefault();
            inputControl?.load(sqlDraft);
          }
        }}
        onchange={() => inputControl?.load(sqlDraft)} />
      <button type="button" class="btn" onclick={() => inputControl?.load(sqlDraft)} disabled={loading || !sqlDraft.trim()} title="Read the values again">{loading ? 'Reading…' : 'Read'}</button>
    </div>
    {#if choiceProblem}<p class="problem" role="alert">{choiceProblem}</p>{/if}
  {/if}
</div>

<style>
  .input { font-size: 13px; }
  /* the right end stays clear of the cell's toolbar, which shows over it on hover */
  .bar { display: flex; align-items: center; gap: 8px; padding: 6px 100px 6px 10px; flex-wrap: wrap; min-height: 44px; box-sizing: border-box; }
  /* as wide as a run button, so the text of the cells starts in one line down the page */
  .icon { flex: none; width: 32px; color: var(--mute); }
  .name { border: 1px dashed var(--line); background: none; color: var(--mute); font: 12.5px var(--mono); padding: 2px 10px; border-radius: 999px; cursor: pointer; }
  .name:hover { color: var(--ink); border-color: var(--mute); }
  .name.set { border-style: solid; border-color: var(--line); color: var(--type); background: var(--panel); }
  .name:focus-visible, .naming input:focus-visible, select:focus-visible, .sql:focus-visible { outline: 2px solid var(--acc); outline-offset: 1px; }
  .naming { display: inline-flex; align-items: center; gap: 4px; }
  .naming .dollar { font: 12.5px var(--mono); color: var(--ink); }
  .naming input { font: 12.5px var(--mono); width: 14ch; padding: 2px 8px; border: 1px solid var(--line); border-radius: 999px; background: var(--bg); color: var(--ink); }
  .naming input.bad { border-color: var(--err); }
  .eq { font: 13px var(--mono); color: var(--mute); }
  .users { font-size: 12px; color: var(--mute); }
  .type select { field-sizing: content; font: 12px Inter, system-ui, sans-serif; border: 1px solid transparent; border-radius: 6px; background: none; color: var(--mute); padding: 2px 4px; cursor: pointer; }
  .type select:hover { border-color: var(--line); color: var(--ink); }
  .problem { color: var(--err); font-size: 12px; margin: 0; padding: 0 12px 8px 50px; }
  /* the query of the choices, in a box as an SQL cell's */
  .from { display: flex; align-items: center; gap: 8px; margin: 0 10px 10px; padding: 5px 6px 5px 12px; background: var(--code); border: 1px solid var(--code-line); border-radius: 8px; color: var(--mute); font-size: 12px; }
  .sql { flex: 1; font: 13px var(--mono); border: 0; border-radius: 6px; background: none; color: var(--ink); padding: 3px 8px; min-width: 0; }
  .btn { font: 500 12px Inter, system-ui, sans-serif; border: 1px solid var(--line); background: var(--bg); color: var(--ink); border-radius: 6px; padding: 2px 10px; cursor: pointer; }
  .btn:disabled { opacity: 0.5; cursor: default; }
  .sr { position: absolute; width: 1px; height: 1px; overflow: hidden; clip-path: inset(50%); white-space: nowrap; }
</style>
