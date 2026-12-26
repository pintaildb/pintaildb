<script lang="ts">
  // The control that sets an input's value, as its cell and the Inputs panel show it: a text, number or date field,
  // a switch, or the values of a query (pills when they are few and short, a list otherwise). A number outside the
  // input's range, or that is no number, is not kept.
  import { onMount } from 'svelte';
  import { closeResult, readChoices, run, type InputSpec } from './api.svelte';
  import { columnOf } from './format';
  import { outOfRange } from './notebook';

  interface Props {
    value: string;
    spec: InputSpec;
    /** what the control is called to a screen reader: "Value of <label>" */
    label: string;
    /** the field's id, for a label outside */
    id?: string;
    /** a new value, to keep and to run the cells that read it with */
    oncommit: (value: string) => void;
    /** a choice's kind of values, found when they are read */
    onspec: (spec: InputSpec) => void;
    /** a choice's values are being read */
    loading?: boolean;
    /** why a choice's values couldn't be read */
    choiceProblem?: string | null;
    /** a field as wide as its box, as the Inputs panel has it */
    wide?: boolean;
  }
  let { value, spec, label, id, oncommit, onspec, loading = $bindable(false), choiceProblem = $bindable(null), wide = false }: Props = $props();

  const uid = Math.random().toString(36).slice(2, 8);
  let control = $state<HTMLInputElement | HTMLSelectElement>();
  // svelte-ignore state_referenced_locally
  let draft = $state(value);
  $effect(() => {
    draft = value;
  });

  export function focus() {
    control?.focus();
  }

  function commit(next: string) {
    if (next === value) return;
    oncommit(next);
  }

  const NUMBER = /^-?(\d+\.?\d*|\.\d+)$/;
  const badNumber = $derived(spec.type === 'number' && draft.trim() !== '' && !NUMBER.test(draft.trim()));
  const outside = $derived(badNumber ? null : outOfRange(spec, draft));
  /** Keeps what is typed, unless it is no number where one is wanted, or one out of range. */
  function commitDraft() {
    if (badNumber || outside) return;
    commit(spec.type === 'text' ? draft : draft.trim());
  }

  // a choice: the values of the first column of a query, read on the notebook's connection
  let choices = $state<string[] | null>(null);
  // the query has more values than are listed
  let more = $state(false);
  const NUMERIC = /^(TINYINT|SMALLINT|INTEGER|BIGINT|HUGEINT|UTINYINT|USMALLINT|UINTEGER|UBIGINT|UHUGEINT|FLOAT|REAL|DOUBLE|DECIMAL.*)$/;
  const LIMIT = 1000;
  /** Reads the values of a choice from `sql`; its kind of values goes to the spec. */
  export async function load(sql: string) {
    if (!sql.trim()) {
      choices = null;
      choiceProblem = null;
      return;
    }
    loading = true;
    try {
      // on a connection of their own, so a cell's open result stays open; a query of the notebook's temporary tables
      // or views (which only its connection sees) runs there instead
      const aside = await readChoices(sql);
      if (aside.ok || !/does not exist/.test(aside.error.message)) {
        if (!aside.ok) {
          choiceProblem = aside.error.error;
          choices = null;
          return;
        }
        choices = aside.values;
        more = aside.more;
        choiceProblem = null;
        const of: InputSpec['of'] = aside.type === 'DATE' ? 'date' : NUMERIC.test(aside.type) ? 'number' : 'text';
        if (of !== spec.of || sql !== spec.sql) onspec({ ...spec, type: 'choice', sql, of });
        return;
      }
      const outcome = await run(sql, `choices-${uid}-${Date.now()}`, LIMIT);
      if (!outcome.ok) {
        choiceProblem = outcome.error.error;
        choices = null;
        return;
      }
      const { table, done, id } = outcome.page;
      if (!done) closeResult(id);
      const field = table.schema.fields[0];
      if (!field) {
        choiceProblem = 'The query gives no column';
        choices = null;
        return;
      }
      const column = columnOf(field);
      const values = new Set<string>();
      for (const batch of table.batches) {
        const data = batch.data.children[0];
        for (let i = 0; i < batch.numRows; i++) {
          const text = (column.full ?? column.text)(data, i);
          if (text !== null) values.add(text);
        }
      }
      choices = [...values];
      more = !done;
      choiceProblem = null;
      const of: InputSpec['of'] = /^DATE$/.test(column.type) ? 'date' : column.numeric && !/E/i.test(choices.join('')) ? 'number' : 'text';
      if (of !== spec.of || sql !== spec.sql) onspec({ ...spec, type: 'choice', sql, of });
    } catch (e) {
      choiceProblem = e instanceof Error ? e.message : String(e);
    } finally {
      loading = false;
    }
  }

  onMount(() => {
    if (spec.type === 'choice' && spec.sql) load(spec.sql);
  });

  // a few short values are shown as pills; more, or a value not among them, as a list
  const pills = $derived(
    !!choices && choices.length > 0 && choices.length <= 8 && !more && choices.every((c) => c.length <= 24) && (draft === '' || choices.includes(draft)),
  );
</script>

<span class="control" class:wide>
  {#if spec.type === 'choice'}
    {#if pills}
      <span class="pills" role="radiogroup" aria-label="Value of {label}">
        {#each choices ?? [] as c (c)}
          <button type="button" role="radio" class="pill" aria-checked={draft === c} title={draft === c ? 'Click again to clear' : undefined} onclick={() => commit(draft === c ? '' : c)}
            >{c}</button>
        {/each}
      </span>
    {:else}
      <select
        bind:this={control}
        {id}
        class="value"
        aria-label="Value of {label}"
        value={draft}
        disabled={!choices}
        onchange={(e) => commit((e.currentTarget as HTMLSelectElement).value)}>
        <option value="">{choices ? '(none)' : loading ? 'Reading the values…' : 'Write the query, then pick a value'}</option>
        {#if draft && choices && !choices.includes(draft)}<option value={draft}>{draft} (not among the values)</option>{/if}
        {#each choices ?? [] as c (c)}<option value={c}>{c}</option>{/each}
      </select>
      {#if choices && more}<span class="mute">the first {choices.length} values</span>{/if}
    {/if}
  {:else if spec.type === 'boolean'}
    <label class="switchwrap">
      <input
        bind:this={control}
        {id}
        type="checkbox"
        role="switch"
        class="switch"
        aria-label="Value of {label}"
        checked={draft === 'true'}
        onchange={(e) => commit(String((e.currentTarget as HTMLInputElement).checked))} />
      <span class="mono">{draft === 'true' ? 'true' : 'false'}</span>
    </label>
  {:else}
    <input
      bind:this={control}
      {id}
      class="value"
      class:num={spec.type === 'number'}
      type={spec.type === 'number' ? 'text' : spec.type}
      inputmode={spec.type === 'number' ? 'decimal' : undefined}
      aria-label="Value of {label}"
      aria-invalid={badNumber || !!outside}
      aria-describedby={badNumber || outside ? `value-problem-${uid}` : undefined}
      placeholder={spec.type === 'number' ? (spec.min !== undefined && spec.max !== undefined ? `${spec.min} to ${spec.max}` : 'a number') : spec.type === 'text' ? 'a value' : undefined}
      spellcheck="false"
      autocomplete="off"
      bind:value={draft}
      onkeydown={(e) => {
        if (e.key === 'Enter') {
          e.preventDefault();
          commitDraft();
        } else if (e.key === 'Escape') {
          draft = value;
        }
      }}
      onchange={commitDraft} />
  {/if}
</span>
{#if badNumber}<p class="problem" id="value-problem-{uid}" role="alert">Digits, with a - or a . if any</p>
{:else if outside}<p class="problem" id="value-problem-{uid}" role="alert">{outside}</p>{/if}

<style>
  .control { display: inline-flex; align-items: center; gap: 8px; min-width: 0; flex-wrap: wrap; }
  .control.wide { display: flex; }
  .value { font: 13px var(--mono); border: 1px solid var(--line); border-radius: 6px; background: var(--bg); color: var(--ink); padding: 3px 8px; min-width: 14ch; max-width: 100%; }
  .value.num { text-align: right; width: 14ch; }
  .wide .value { flex: 1; min-width: 0; padding: 5px 8px; }
  .wide .value.num { width: auto; }
  .value[aria-invalid='true'] { border-color: var(--err); }
  .value:focus-visible, .pill:focus-visible, .switch:focus-visible { outline: 2px solid var(--acc); outline-offset: 1px; }
  .pills { display: inline-flex; flex-wrap: wrap; gap: 6px; }
  .pill { font: 12.5px var(--mono); border: 1px solid var(--line); background: var(--bg); color: var(--ink); border-radius: 999px; padding: 2px 11px; cursor: pointer; }
  .pill:hover { border-color: var(--mute); }
  .pill[aria-checked='true'] { background: var(--cell-on-bar); color: var(--on-accent); border-color: var(--cell-on-bar); }
  .switchwrap { display: inline-flex; align-items: center; gap: 8px; cursor: pointer; }
  .switch { appearance: none; margin: 0; width: 30px; height: 17px; border-radius: 999px; background: var(--line); position: relative; cursor: pointer; transition: background 0.12s; }
  .switch::after { content: ''; position: absolute; top: 2px; left: 2px; width: 13px; height: 13px; border-radius: 50%; background: var(--bg); transition: transform 0.12s; }
  .switch:checked { background: var(--acc); }
  .switch:checked::after { transform: translateX(13px); }
  .mono { font: 12.5px var(--mono); color: var(--ink); }
  .mute { color: var(--mute); font-size: 12px; }
  .problem { color: var(--err); font-size: 12px; margin: 0; }
</style>
