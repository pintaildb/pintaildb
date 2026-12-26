<script lang="ts" module>
  /** An input as the panel lists it. */
  export interface PanelInput {
    id: string;
    name: string;
    value: string;
    spec: InputSpec;
    /** the cells it runs when it changes */
    users: number;
  }

  /** What the New input (or Edit) form gives. */
  export interface InputDraft {
    name: string;
    value: string;
    spec: InputSpec;
    /** also a cell among the others */
    asCell: boolean;
    /** the cell it goes before, as a cell */
    before?: string;
  }

  /** The form, opened with these filled in. */
  export interface FormStart {
    name?: string;
    type?: InputSpec['type'];
    /** a cell reads it: as a cell too, it goes before that one */
    before?: string;
  }
</script>

<script lang="ts">
  // The Inputs panel: every named input of the notebook as a card with its control, and a form that makes a new
  // one or changes one. An input lives in a cell of the notebook; one made here is shown in the panel alone unless
  // asked to be a cell too, and the ⋯ of a card moves it between the two.
  import { tick } from 'svelte';
  import type { InputSpec } from './api.svelte';
  import InputControl from './InputControl.svelte';
  import { cellName, outOfRange } from './notebook';

  interface Props {
    inputs: PanelInput[];
    /** whether a changed input runs the cells that read it */
    runOnChange: boolean;
    onrunonchange: (run: boolean) => void;
    nameTaken: (name: string, except?: string) => boolean;
    oncommit: (id: string, value: string) => void;
    onspec: (id: string, spec: InputSpec) => void;
    oncreate: (draft: InputDraft) => void;
    onedit: (id: string, draft: InputDraft) => void;
    ondelete: (id: string) => void;
    /** shows it as a cell among the others (false), or in the panel alone (true) */
    onplace: (id: string, panel: boolean) => void;
    ongoto: (id: string) => void;
    /** the input the pointer or focus is on, whose readers the notebook marks */
    onhover: (id: string | null) => void;
  }
  let { inputs, runOnChange, onrunonchange, nameTaken, oncommit, onspec, oncreate, onedit, ondelete, onplace, ongoto, onhover }: Props = $props();

  const KINDS: { type: InputSpec['type']; label: string }[] = [
    { type: 'text', label: 'Text' },
    { type: 'number', label: 'Number' },
    { type: 'date', label: 'Date' },
    { type: 'boolean', label: 'True / false' },
    { type: 'choice', label: 'Choice' },
  ];
  const kindName = (spec: InputSpec) => (spec.type === 'boolean' ? 'true / false' : spec.type);

  // the form: closed, a new input, or the input `editing`
  let formOpen = $state(false);
  let editing = $state<string | null>(null);
  let fName = $state('');
  let fLabel = $state('');
  let fType = $state<InputSpec['type']>('text');
  let fValue = $state('');
  let fMin = $state('');
  let fMax = $state('');
  let fSql = $state('');
  let fHelp = $state('');
  let fCell = $state(false);
  let fBefore = $state<string | undefined>(undefined);
  let problem = $state<{ field: string; text: string } | null>(null);
  let nameField = $state<HTMLInputElement>();
  let newButton = $state<HTMLButtonElement>();

  /** Opens the form for a new input, with `start` filled in. */
  export async function create(start: FormStart = {}) {
    editing = null;
    fName = start.name ?? '';
    fLabel = '';
    fType = start.type ?? 'text';
    fValue = fType === 'boolean' ? 'false' : '';
    fMin = fMax = fSql = fHelp = '';
    // made for a cell that reads it, it goes in the notebook before that cell, as the cell's hint has it
    fBefore = start.before;
    fCell = !!start.before;
    problem = null;
    formOpen = true;
    await tick();
    nameField?.focus();
    if (start.name) nameField?.select();
  }

  async function edit(input: PanelInput) {
    menu = null;
    editing = input.id;
    fName = input.name;
    fLabel = input.spec.label ?? '';
    fType = input.spec.type;
    fValue = input.value;
    fMin = input.spec.min?.toString() ?? '';
    fMax = input.spec.max?.toString() ?? '';
    fSql = input.spec.sql ?? '';
    fHelp = input.spec.help ?? '';
    fCell = !input.spec.panel;
    fBefore = undefined;
    problem = null;
    formOpen = true;
    await tick();
    nameField?.focus();
  }

  function close() {
    formOpen = false;
    editing = null;
    problem = null;
    tick().then(() => newButton?.focus());
  }

  const NUMBER = /^-?(\d+\.?\d*|\.\d+)$/;
  function submit(e: SubmitEvent) {
    e.preventDefault();
    const name = fName.trim().replace(/^\$/, '');
    const nameProblem = cellName(name) ?? (nameTaken(name, editing ?? undefined) ? 'Another cell has this name' : null);
    if (nameProblem) return fail('name', nameProblem);
    const min = fMin.trim();
    const max = fMax.trim();
    if (fType === 'number') {
      if (min && !NUMBER.test(min)) return fail('range', 'The smallest value is no number');
      if (max && !NUMBER.test(max)) return fail('range', 'The largest value is no number');
      if (min && max && Number(min) > Number(max)) return fail('range', 'The smallest value is larger than the largest');
    }
    const label = fLabel.trim();
    const help = fHelp.trim();
    const old = editing ? inputs.find((i) => i.id === editing) : undefined;
    const spec: InputSpec = {
      type: fType,
      ...(fType === 'choice' ? { sql: fSql.trim(), ...(old?.spec.sql === fSql.trim() && old.spec.of ? { of: old.spec.of } : {}) } : {}),
      ...(label ? { label } : {}),
      ...(help ? { help } : {}),
      ...(fType === 'number' && min ? { min: Number(min) } : {}),
      ...(fType === 'number' && max ? { max: Number(max) } : {}),
      ...(fCell ? {} : { panel: true }),
    };
    const value = fType === 'text' ? fValue : fValue.trim();
    if (fType === 'number' && value && !NUMBER.test(value)) return fail('value', 'Digits, with a - or a . if any');
    const outside = outOfRange(spec, value);
    if (outside) return fail('value', outside);
    if (fType === 'date' && value && !/^\d{4}-\d{2}-\d{2}$/.test(value)) return fail('value', 'A date, as 2026-12-31');
    const draft = { name, value: fType === 'choice' && old?.spec.type !== 'choice' ? '' : value, spec, asCell: fCell, before: fBefore };
    if (editing) onedit(editing, draft);
    else oncreate(draft);
    close();
  }
  function fail(field: string, text: string) {
    problem = { field, text };
  }

  function pickType(type: InputSpec['type']) {
    if (type === fType) return;
    fType = type;
    if (type === 'boolean') fValue = fValue === 'true' ? 'true' : 'false';
    else if (fValue === 'true' || fValue === 'false') fValue = '';
    if (problem?.field === 'value' || problem?.field === 'range') problem = null;
  }

  // the ⋯ menu of a card
  let menu = $state<string | null>(null);
  function closeMenu(e: MouseEvent) {
    if (menu && !(e.target as Element).closest?.('.card-more')) menu = null;
  }
  function menuKeys(e: KeyboardEvent) {
    if (e.key === 'Escape' && menu) {
      e.stopPropagation();
      const id = menu;
      menu = null;
      document.getElementById(`card-more-${id}`)?.focus();
    }
  }
  function fromMenu(f: () => void) {
    menu = null;
    f();
  }
</script>

<svelte:window onclick={closeMenu} />

<div class="inputs">
  <div class="top">
    <p class="lead">The values SQL reads as <code>$name</code></p>
    <button bind:this={newButton} class="small" type="button" onclick={() => create()} disabled={formOpen && !editing} aria-expanded={formOpen && !editing}>+ New input</button>
  </div>

  {#if formOpen}
    <form class="form" onsubmit={submit} aria-label={editing ? `Change $${fName}` : 'New input'}>
      <strong>{editing ? 'Change the input' : 'New input'}</strong>
      <div class="field">
        <label for="in-name">Name, as SQL reads it</label>
        <span class="dollar-box" class:bad={problem?.field === 'name'}>
          <span aria-hidden="true">$</span>
          <input
            id="in-name"
            bind:this={nameField}
            bind:value={fName}
            placeholder="region"
            spellcheck="false"
            autocomplete="off"
            aria-invalid={problem?.field === 'name'}
            aria-describedby={problem?.field === 'name' ? 'in-problem' : undefined}
            oninput={() => problem?.field === 'name' && (problem = null)} />
        </span>
      </div>
      <div class="field">
        <label for="in-label">Label <span class="opt">(optional)</span></label>
        <input id="in-label" bind:value={fLabel} placeholder="Region" autocomplete="off" />
      </div>
      <fieldset class="field">
        <legend>Kind</legend>
        <div class="kinds">
          {#each KINDS as k (k.type)}
            <button type="button" class="kind" aria-pressed={fType === k.type} onclick={() => pickType(k.type)}>{k.label}</button>
          {/each}
        </div>
      </fieldset>
      {#if fType === 'choice'}
        <div class="field">
          <label for="in-sql">Values of the query</label>
          <input id="in-sql" class="mono" bind:value={fSql} placeholder="SELECT DISTINCT region FROM sales ORDER BY 1" spellcheck="false" autocomplete="off" />
          <span class="note">Its first column gives the values; pick one in the card.</span>
        </div>
      {:else}
        <div class="row">
          <div class="field grow">
            <label for="in-value">Value</label>
            {#if fType === 'boolean'}
              <label class="check"><input id="in-value" type="checkbox" checked={fValue === 'true'} onchange={(e) => (fValue = String((e.currentTarget as HTMLInputElement).checked))} />{fValue}</label>
            {:else}
              <input
                id="in-value"
                class="mono"
                type={fType === 'date' ? 'date' : 'text'}
                inputmode={fType === 'number' ? 'decimal' : undefined}
                bind:value={fValue}
                spellcheck="false"
                autocomplete="off"
                aria-invalid={problem?.field === 'value'}
                aria-describedby={problem?.field === 'value' ? 'in-problem' : undefined} />
            {/if}
          </div>
          {#if fType === 'number'}
            <fieldset class="field grow">
              <legend>Between <span class="opt">(optional)</span></legend>
              <span class="range">
                <input class="mono" aria-label="Smallest value" bind:value={fMin} inputmode="decimal" autocomplete="off" aria-invalid={problem?.field === 'range'} />
                <span aria-hidden="true">–</span>
                <input class="mono" aria-label="Largest value" bind:value={fMax} inputmode="decimal" autocomplete="off" aria-invalid={problem?.field === 'range'} />
              </span>
            </fieldset>
          {/if}
        </div>
      {/if}
      <div class="field">
        <label for="in-help">Help <span class="opt">(optional, shown under it)</span></label>
        <textarea id="in-help" rows="2" bind:value={fHelp}></textarea>
      </div>
      {#if !editing}
        <label class="check"><input type="checkbox" bind:checked={fCell} />Also show it as a cell in the notebook{fBefore ? ', before the cell that reads it' : ''}</label>
      {/if}
      {#if problem}<p class="problem" id="in-problem" role="alert">{problem.text}</p>{/if}
      {#if fName.trim() && !cellName(fName.trim().replace(/^\$/, ''))}
        <p class="note">Write <code>${fName.trim().replace(/^\$/, '')}</code> in a SQL cell to read it; <code>--set {fName.trim().replace(/^\$/, '')}=…</code> sets it for a run.</p>
      {/if}
      <div class="buttons">
        <button class="small" type="button" onclick={close}>Cancel</button>
        <button class="small primary" type="submit">{editing ? 'Save' : 'Create input'}</button>
      </div>
    </form>
  {/if}

  {#if inputs.length === 0 && !formOpen}
    <div class="empty">
      <strong>No inputs yet</strong>
      <span>An input is a value SQL reads as <code>$name</code>: a region to filter by, a date to start from.</span>
    </div>
  {/if}

  <ul class="cards" aria-label="Inputs">
    {#each inputs as input (input.id)}
      <li
        class="card"
        class:editing={editing === input.id}
        onmouseenter={() => onhover(input.id)}
        onmouseleave={() => onhover(null)}
        onfocusin={() => onhover(input.id)}
        onfocusout={() => onhover(null)}>
        <div class="card-head">
          <label class="label" for="panel-{input.id}">{input.spec.label ?? `$${input.name}`}</label>
          {#if input.spec.label}<code class="name">${input.name}</code>{/if}
          <span class="kind-name">{kindName(input.spec)}</span>
          <span class="card-more">
            <button
              id="card-more-{input.id}"
              class="more"
              type="button"
              aria-label="More for ${input.name}"
              aria-haspopup="menu"
              aria-expanded={menu === input.id}
              onclick={() => (menu = menu === input.id ? null : input.id)}>⋯</button>
            {#if menu === input.id}
              <!-- svelte-ignore a11y_interactive_supports_focus -->
              <div class="menu" role="menu" aria-label="${input.name}" onkeydown={menuKeys}>
                <button type="button" role="menuitem" onclick={() => edit(input)}>Change…</button>
                {#if input.spec.panel}
                  <button type="button" role="menuitem" onclick={() => fromMenu(() => onplace(input.id, false))}>Show as a cell in the notebook</button>
                {:else}
                  <button type="button" role="menuitem" onclick={() => fromMenu(() => ongoto(input.id))}>Go to its cell</button>
                  <button type="button" role="menuitem" onclick={() => fromMenu(() => onplace(input.id, true))}>Show in the Inputs panel only</button>
                {/if}
                <button type="button" role="menuitem" class="danger" onclick={() => fromMenu(() => ondelete(input.id))}>Delete input</button>
              </div>
            {/if}
          </span>
        </div>
        <InputControl
          id="panel-{input.id}"
          wide
          value={input.value}
          spec={input.spec}
          label={input.spec.label ?? `$${input.name}`}
          oncommit={(v) => oncommit(input.id, v)}
          onspec={(s) => onspec(input.id, s)} />
        {#if input.spec.help}<p class="help">{input.spec.help}</p>{/if}
        <p class="users">{input.users === 0 ? `No cell reads $${input.name} yet` : input.users === 1 ? 'Runs 1 cell when it changes' : `Runs ${input.users} cells when it changes`}</p>
      </li>
    {/each}
  </ul>

  {#if inputs.length}
    <label class="check foot"><input type="checkbox" checked={runOnChange} onchange={(e) => onrunonchange((e.currentTarget as HTMLInputElement).checked)} />Run the cells that read a changed input</label>
  {/if}
</div>

<style>
  .inputs { display: flex; flex-direction: column; gap: 10px; font-size: 13px; }
  .top { display: flex; align-items: center; gap: 8px; }
  .lead { flex: 1; margin: 0; color: var(--mute); font-size: 12.5px; }
  code { font: 12px var(--mono); }
  .small { font: 500 13px Inter, sans-serif; border: 1px solid var(--line); background: var(--bg); color: var(--ink); border-radius: 6px; padding: 4px 10px; cursor: pointer; white-space: nowrap; }
  .small:hover:not(:disabled) { border-color: var(--ink); }
  .small:disabled { opacity: 0.6; cursor: default; }
  .small.primary { background: var(--acc); border-color: var(--acc); color: var(--on-accent); }
  .form { display: flex; flex-direction: column; gap: 10px; padding: 12px; border: 1px solid var(--acc); border-radius: 10px; background: var(--panel); }
  .field { display: flex; flex-direction: column; gap: 4px; border: 0; margin: 0; padding: 0; min-width: 0; }
  .field > label, legend { color: var(--mute); font-size: 12px; padding: 0; }
  .opt { color: var(--mute); font-weight: 400; }
  .form input:not([type='checkbox']), textarea { font: 13px Inter, system-ui, sans-serif; border: 1px solid var(--line); border-radius: 6px; background: var(--bg); color: var(--ink); padding: 5px 8px; min-width: 0; }
  .form input.mono { font: 13px var(--mono); }
  .form input[aria-invalid='true'], .dollar-box.bad { border-color: var(--err); }
  textarea { resize: vertical; }
  .dollar-box { display: flex; align-items: center; gap: 2px; border: 1px solid var(--line); border-radius: 6px; background: var(--bg); padding-left: 8px; font: 13px var(--mono); color: var(--type); }
  .form .dollar-box input { border: 0; background: none; flex: 1; font: 13px var(--mono); padding-left: 0; outline: none; }
  .dollar-box:focus-within { outline: 2px solid var(--acc); outline-offset: 1px; }
  .kinds { display: flex; flex-wrap: wrap; gap: 6px; }
  .kind { font: 12.5px Inter, sans-serif; border: 1px solid var(--line); background: var(--bg); color: var(--ink); border-radius: 6px; padding: 4px 9px; cursor: pointer; }
  .kind[aria-pressed='true'] { border-color: var(--acc); background: var(--acc); color: var(--on-accent); }
  .row { display: flex; gap: 10px; flex-wrap: wrap; }
  .grow { flex: 1 1 110px; }
  .range { display: flex; align-items: center; gap: 4px; color: var(--mute); }
  .range input { width: 100%; }
  .check { display: flex; align-items: center; gap: 8px; cursor: pointer; }
  .check input { accent-color: var(--acc); margin: 0; }
  .note { margin: 0; color: var(--mute); font-size: 12px; }
  .problem { margin: 0; color: var(--err); font-size: 12px; }
  .buttons { display: flex; justify-content: flex-end; gap: 8px; }
  .empty { display: flex; flex-direction: column; gap: 6px; padding: 14px; border: 1px dashed var(--line); border-radius: 10px; color: var(--mute); }
  .empty strong { color: var(--ink); }
  .cards { list-style: none; margin: 0; padding: 0; display: flex; flex-direction: column; gap: 8px; }
  .card { display: flex; flex-direction: column; gap: 6px; padding: 10px; border: 1px solid var(--line); border-radius: 8px; background: var(--panel); }
  .card:hover, .card:focus-within { border-color: var(--acc); }
  .card.editing { opacity: 0.6; }
  .card-head { display: flex; align-items: center; gap: 6px; min-width: 0; }
  .label { font-weight: 600; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; min-width: 0; }
  .name { flex: none; color: var(--type); }
  .kind-name { margin-left: auto; flex: none; white-space: nowrap; font-size: 11.5px; color: var(--mute); }
  .card-more { position: relative; }
  .more { border: 1px solid transparent; background: none; color: var(--mute); border-radius: 6px; padding: 0 6px; cursor: pointer; font-size: 14px; line-height: 22px; }
  .more:hover, .more[aria-expanded='true'] { border-color: var(--line); color: var(--ink); }
  .menu { position: absolute; right: 0; top: calc(100% + 4px); z-index: 20; min-width: 220px; display: flex; flex-direction: column; padding: 4px; border: 1px solid var(--line); border-radius: 8px; background: var(--bg); box-shadow: 0 8px 24px rgb(0 0 0 / 0.25); }
  .menu button { text-align: left; border: 0; background: none; color: var(--ink); font: 13px Inter, sans-serif; padding: 7px 10px; border-radius: 6px; cursor: pointer; }
  .menu button:hover, .menu button:focus-visible { background: var(--panel); outline: none; }
  .menu .danger { color: var(--err); }
  .help { margin: 0; font-size: 12px; color: var(--ink); opacity: 0.85; }
  .users { margin: 0; font-size: 12px; color: var(--mute); }
  .foot { padding-top: 10px; border-top: 1px solid var(--line); font-size: 12.5px; }
</style>
