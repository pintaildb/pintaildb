<script lang="ts">
  // A SQL cell: the editor, Run / Stop, and the result under it (a grid of rows, or the error). The notebook runs it
  // through `run()` too (Run all), and moves on after a run through `onran`.
  import { tableFromIPC, tableToIPC, type Table } from 'apache-arrow';
  import { onDestroy, tick } from 'svelte';
  import Editor, { type RunMode } from './Editor.svelte';
  import ResultGrid from './ResultGrid.svelte';
  import RunButton from './RunButton.svelte';
  import { ApiError, cancel, chartRows, closeResult, explain, exportResult, formatSql, nextPage, refine as refineSql, run as runSql, type ChartBy, type CellView, type Expect, type ExportFormat, type RefineSpec, type SavedOutput, type SqlError } from './api.svelte';
  import type { ChartSpec } from './chart';
  import { SAVED_BYTES, SAVED_ROWS, cellName, cleanView, describeExpect, expectError, shortExpect, fromBase64, newId, toBase64 } from './notebook';
  import { setCellView } from './catalog.svelte';
  import { columnOf } from './format';
  import { busy, inTurn } from './turns';
  import type { Shown } from './report';

  interface Props {
    source: string;
    notebook: string | null;
    autofocus?: boolean;
    /** the run number the notebook gives each run, as [n] */
    nextCount: () => number;
    onchange: (source: string) => void;
    /** after a run from the keyboard: what to do next */
    onran: (mode: RunMode) => void;
    onfocus: () => void;
    onrunning: (running: boolean) => void;
    /** the cursor left the editor up or down, to the cell before or after */
    onleave?: (direction: 'up' | 'down') => void;
    /** the SQL, the result folded away; the notebook keeps them in its file */
    foldSource?: boolean;
    foldOutput?: boolean;
    onfold?: (part: 'source' | 'output', folded: boolean) => void;
    /** the tab and chart picked, as the file keeps them; read when the cell is made */
    view?: CellView;
    onview?: (view: CellView | undefined) => void;
    /** the cell's name, which later cells read its rows by; whether another cell has a name already */
    name?: string;
    onname?: (name: string | undefined) => void;
    nameTaken?: (name: string) => boolean;
    /** what the cell expects of its result, checked on the server as it runs; a result that doesn't hold fails it */
    expect?: Expect;
    onexpect?: (expect: Expect | undefined) => void;
    /** how many cells read this one's name; running them */
    readers?: number;
    onrunreaders?: () => void;
    /** whether a name is another cell's; running that cell, then this one */
    namedCell?: (name: string) => boolean;
    onrunnamed?: (name: string) => void;
    /** adds an input of this name, which the cell reads as `$name` and none has */
    onaddinput?: (name: string) => void;
    /** why the result is out of date ("$region changed"), or null; the notebook works it out from the runs */
    stale?: string | null;
    /** a run starts on the connection; it ended with a result of `sql` (`view`: the cell's view was made), or with
     * none (stopped, or cleared) */
    onstart?: () => void;
    onresult?: (result: { sql: string; view: boolean } | null) => void;
    /** the result the file kept, shown until the cell runs; read when the cell is made */
    output?: SavedOutput | null;
  }
  let { source, notebook, autofocus = false, nextCount, onchange, onran, onfocus, onrunning, onleave, foldSource = false, foldOutput = false, onfold, view, onview, name, onname, nameTaken, expect, onexpect, readers = 0, onrunreaders, namedCell, onrunnamed, onaddinput, stale = null, onstart, onresult, output = null }: Props = $props();
  // svelte-ignore state_referenced_locally
  const opened = cleanView(view);

  type CellState =
    | { kind: 'idle' }
    | { kind: 'queued' }
    | { kind: 'running'; started: number }
    // `sql` is what ran, which Export and Plan use; `query`: the rows are a query's, not a statement's (Count)
    // `refine`: the rows are the query's run again on the server, filtered and sorted so
    // `saved`: the rows the file kept, from the run then (when, and how many rows the result had)
    | { kind: 'rows'; id: number; table: Table; done: boolean; elapsedMs: number; closed: boolean; closedWhy?: string; sql: string; query: boolean; refine?: RefineSpec | null; saved?: { ran: string; rows: number; done: boolean } }
    | { kind: 'error'; error: SqlError; elapsedMs: number; sql: string; saved?: { ran: string; rows: number; done: boolean } }
    | { kind: 'cancelled'; elapsedMs: number | null }
    | { kind: 'failed'; message: string };

  /** The result the file kept, as the cell shows it; null when there is none, or it can't be read. */
  function restore(o: SavedOutput | null, sql: string): CellState | null {
    if (!o || typeof o !== 'object') return null;
    try {
      const ran = typeof o.ran === 'string' ? o.ran : '';
      const ms = Number(o.ms) || 0;
      if ('arrow' in o && typeof o.arrow === 'string') {
        const table = tableFromIPC(fromBase64(o.arrow));
        const rows = Math.max(Number(o.rows) || 0, table.numRows);
        return { kind: 'rows', id: -1, table, done: !!o.done && rows === table.numRows, elapsedMs: ms, closed: true, sql, query: o.query !== false, saved: { ran, rows, done: !!o.done } };
      }
      if ('error' in o && o.error && typeof o.error.message === 'string') {
        return { kind: 'error', error: o.error, elapsedMs: ms, sql, saved: { ran, rows: 0, done: true } };
      }
    } catch {
      // a file written by hand, or by a later version: the cell starts as if it never ran
    }
    return null;
  }
  // svelte-ignore state_referenced_locally
  const restored = restore(output, source);
  // the output as the file had it, given back as it is while the cell shows it (it isn't encoded again)
  // svelte-ignore state_referenced_locally
  const keptOutput: SavedOutput | null = restored ? output : null;
  let cell = $state<CellState>(restored ?? { kind: 'idle' });
  let loadingMore = $state(false);
  let now = $state(Date.now());
  // svelte-ignore state_referenced_locally
  let text = $state(source);
  let count = $state<number | null>(null);
  // when the cell last ran, shown in its header
  let ranAt = $state<number | null>(null);
  let root: HTMLDivElement | undefined = $state();
  let metaLine: HTMLDivElement | undefined = $state();
  let editor: Editor;
  // the grid's height from its handle, kept over a run again; and the columns out of view to its right
  let gridHeight = $state<number | null>(null);
  let hiddenRight = $state(0);
  // later pages grow, so scrolling far into millions of rows takes tens of requests, not thousands
  let pageRows = 5000;

  // the result's tabs, and what the Chart and Plan tabs hold; they stay as they are over a run again
  let tab = $state<'table' | 'chart' | 'plan'>(opened?.tab ?? 'table');
  // ties each tab to its panel
  const uid = Math.random().toString(36).slice(2, 10);
  const tabOrder = ['table', 'chart', 'plan'] as const;
  /** Arrow keys, Home and End move between the tabs, as the ARIA tabs pattern has it. */
  function tabKeys(e: KeyboardEvent) {
    // a statement's result has no Chart tab
    const order: readonly (typeof tab)[] = cell.kind === 'rows' && !cell.query ? ['table', 'plan'] : tabOrder;
    const n = order.length;
    const at = Math.max(0, order.indexOf(tab));
    const next =
      e.key === 'ArrowRight' ? (at + 1) % n : e.key === 'ArrowLeft' ? (at + n - 1) % n : e.key === 'Home' ? 0 : e.key === 'End' ? n - 1 : -1;
    if (next < 0) return;
    e.preventDefault();
    pickTab(order[next]);
  }
  let chartSpec = $state<ChartSpec | null>(opened?.chart ?? null);
  // the table's columns hidden, by name
  let hiddenColumns = $state<string[]>(opened?.hidden ?? []);

  // The name: edited in place in the header. The view the server made for it last, which a new name drops.
  let madeAs: string | null = null;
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
    const draft = nameDraft.trim();
    if (!draft) {
      naming = false;
      if (name) onname?.(undefined);
      return true;
    }
    const problem = cellName(draft) ?? (draft.toLowerCase() !== name?.toLowerCase() && nameTaken?.(draft) ? 'Another cell has this name' : null);
    if (problem) {
      nameProblem = problem;
      return false;
    }
    naming = false;
    if (draft !== name) onname?.(draft);
    return true;
  }
  // The expectation: edited in place in the header; whether the last run's result held to it
  let expecting = $state(false);
  let expectDraft = $state<Expect>({ of: 'rows', op: '=', value: '0' });
  let expectProblem = $state<string | null>(null);
  let checked = $state<{ pass: boolean; text: string } | null>(null);
  async function editExpect() {
    expectDraft = expect ? { ...expect } : { of: 'rows', op: '=', value: '0' };
    expectProblem = null;
    expecting = true;
    await tick();
    document.getElementById(`expect-value-${uid}`)?.focus();
  }
  function commitExpect(next: Expect | undefined) {
    if (next) {
      const problem = expectError(next);
      if (problem) {
        expectProblem = problem;
        return;
      }
    }
    expecting = false;
    const same = JSON.stringify(next ?? null) === JSON.stringify(expect ?? null);
    if (!same) {
      // the result shown was checked against the expectation before
      checked = null;
      onexpect?.(next ? { ...next } : undefined);
    }
  }
  /** Shows a tab, and tells the notebook, which keeps it in the file. */
  function pickTab(next: typeof tab) {
    if (next === tab) return;
    // the tabs move between the table's toolbar and a row of their own: the focus follows the tab picked
    const focused = (document.activeElement as HTMLElement | null)?.getAttribute('role') === 'tab';
    tab = next;
    keepView();
    if (focused) tick().then(() => document.getElementById(`tab-${uid}-${next}`)?.focus());
  }
  function keepView() {
    const v: CellView = { ...(tab !== 'table' ? { tab } : {}), ...(chartSpec ? { chart: chartSpec } : {}), ...(hiddenColumns.length ? { hidden: hiddenColumns } : {}) };
    onview?.(Object.keys(v).length ? v : undefined);
  }
  type PlanState = { kind: 'none' } | { kind: 'loading'; analyze: boolean } | { kind: 'text'; text: string; analyze: boolean; sql: string } | { kind: 'error'; message: string };
  let plan = $state<PlanState>({ kind: 'none' });
  let exporting = $state<ExportFormat | null>(null);
  let exportNote = $state<{ ok: boolean; text: string } | null>(null);
  let exportMenu = $state<HTMLDetailsElement>();
  // the Chart tab and FacetViz are loaded the first time a chart is shown
  const chartView = () => import('./ChartView.svelte');
  // the most rows "Load all rows" reads into the page for a chart
  const LOAD_ALL_LIMIT = 1_000_000;

  const mark = $derived(
    cell.kind === 'error' && cell.error.position !== undefined
      ? { from: cell.error.position, to: cell.error.position + (cell.error.length ?? 1) }
      : null,
  );

  $effect(() => {
    if (cell.kind !== 'running') return;
    const timer = setInterval(() => (now = Date.now()), 100);
    return () => clearInterval(timer);
  });

  export async function focus(at: 'start' | 'end' = 'end') {
    // going into a folded cell unfolds its SQL
    if (foldSource) {
      onfold?.('source', false);
      await tick();
    }
    editor?.focus(at);
  }

  // the first line of the SQL, shown in its place while it is folded
  const firstLine = $derived(text.split('\n').find((l) => l.trim()) ?? '');
  const lineCount = $derived(text.split('\n').length);

  /** What an error suggests instead of a name it doesn't know ("Candidate bindings: …", "Did you mean …?"), and
   * where that name is in the cell: underlined by the error, else the first place the name its message gives is
   * written. Nothing once the SQL changed since it ran, as the place may have moved. */
  const suggestion = $derived.by(() => {
    if (cell.kind !== 'error' || cell.sql !== text) return null;
    const { message, position, length } = cell.error;
    const list = /Candidate bindings:[\s:]*(.+)/.exec(message)?.[1] ?? /Did you mean (.+)/.exec(message)?.[1];
    const names = [...(list ?? '').matchAll(/"([^"]+)"/g)].map((m) => m[1]).slice(0, 3);
    if (!names.length) return null;
    let from = -1;
    let to = -1;
    if (position !== undefined) {
      from = position;
      to = position + (length ?? /^[\p{L}_][\p{L}\p{N}_$]*/u.exec(text.slice(position))?.[0].length ?? 0);
    } else {
      const bad = /(?:column named|column|with name) "?([\p{L}_][\p{L}\p{N}_$]*)"?/u.exec(message)?.[1];
      const at = bad ? new RegExp(`(?<![\\p{L}\\p{N}_$])${bad}(?![\\p{L}\\p{N}_$])`, 'u').exec(text) : null;
      if (at) (from = at.index), (to = at.index + bad!.length);
    }
    if (from < 0 || to <= from) return null;
    // after `t.`, only the column's own name goes in
    const qualified = text[from - 1] === '.';
    const plain = (n: string) => (/^[\p{L}_][\p{L}\p{N}_$]*$/u.test(n) ? n : `"${n.replaceAll('"', '""')}"`);
    return {
      from,
      to,
      names: names.map((n) => {
        const name = qualified ? n.slice(n.lastIndexOf('.') + 1) : n;
        return { name, sql: name.split('.').map(plain).join('.') };
      }),
    };
  });
  /** The name of a cell this one reads but that hasn't run in this session, from the error that says so. */
  // a `$name` with no input of that name: the engine says no value was given for it
  const noInput = $derived.by(() => {
    if (cell.kind !== 'error') return null;
    const m = /Values were not provided for the following parameters: ([A-Za-z_][A-Za-z0-9_]*)/.exec(cell.error.message);
    return m ? m[1] : null;
  });

  const notRun = $derived.by(() => {
    if (cell.kind !== 'error') return null;
    const missing = /(?:Table|View|Table Function) with name "?([A-Za-z_][A-Za-z0-9_]*)"? does not exist/.exec(cell.error.message)?.[1];
    return missing && namedCell?.(missing) ? missing : null;
  });

  function useName(sql: string) {
    if (suggestion) editor?.replace(suggestion.from, suggestion.to, sql);
  }

  export function insert(text: string) {
    editor?.insert(text);
  }

  /** Shows the SQL (unfolded) and selects `from`..`to` of it: a match Find moved to. */
  export async function revealText(from: number, to: number) {
    if (foldSource) {
      onfold?.('source', false);
      await tick();
    }
    editor?.select(from, to);
  }

  /** Puts `replacement` in place of `from`..`to` (Find's Replace); Ctrl/⌘+Z in the cell undoes it. */
  export function replaceText(from: number, to: number, replacement: string) {
    editor?.replace(from, to, replacement, false);
  }

  /** Lays the SQL out (see the server's format); null when done, else why not, which the header says a moment. */
  let formatProblem = $state<string | null>(null);
  export async function format(): Promise<string | null> {
    if (!text.trim()) return null;
    try {
      const sql = await formatSql(text);
      editor?.setText(sql);
      formatProblem = null;
      return null;
    } catch (e) {
      formatProblem = `Not formatted: ${(e as Error).message}`;
      setTimeout(() => (formatProblem = null), 5000);
      return formatProblem;
    }
  }
  function formatKeys(e: KeyboardEvent) {
    // Shift+Alt+F, by the key's place: Alt changes the letter on a Mac
    if (e.shiftKey && e.altKey && !e.metaKey && !e.ctrlKey && e.code === 'KeyF') {
      e.preventDefault();
      format();
    }
  }

  /** Takes the result away (not while it runs): the cell is as if it never ran. */
  export function clear() {
    if (cell.kind === 'running' || cell.kind === 'queued') return;
    release();
    cell = { kind: 'idle' };
    plan = { kind: 'none' };
    exportNote = null;
    count = null;
    ranAt = null;
    onresult?.(null);
  }

  /** Whether the cell shows a result or an error, to clear. */
  /** What the cell shows, for a report of the notebook. */
  export function report(): Shown {
    if (cell.kind === 'rows')
      return {
        kind: 'rows',
        table: cell.table,
        done: cell.done,
        summary: cell.query ? null : statementSummary(cell.table),
        chart: chartSpec,
        chartOpen: tab === 'chart',
        hidden: hiddenColumns,
        expect: checked,
      };
    if (cell.kind === 'error') return { kind: 'error', message: `${cell.error.kind} Error: ${cell.error.message}` };
    if (cell.kind === 'cancelled') return { kind: 'stopped', message: 'Stopped.' };
    if (cell.kind === 'failed') return { kind: 'stopped', message: cell.message };
    return { kind: 'none' };
  }

  export function hasOutput(): boolean {
    return cell.kind !== 'idle' && cell.kind !== 'running' && cell.kind !== 'queued';
  }

  // the run under way (waiting or running), which a second Run joins rather than starts another
  let current: Promise<boolean> | null = null;
  // the server's name for it, to stop it by; and whether Stop was pressed while it waited
  let runId: string | null = null;
  let stopped = false;

  /** Runs the cell; true when it gave a result, false on an error or a stop. */
  export function run(): Promise<boolean> {
    if (current) return current;
    current = runNow().finally(() => (current = null));
    return current;
  }

  async function runNow(): Promise<boolean> {
    // the server keeps the rest of every result until the page lets it go: the one shown now is replaced
    release();
    if (!text.trim()) {
      cell = { kind: 'idle' };
      onresult?.(null);
      return true;
    }
    count = nextCount();
    ranAt = Date.now();
    exportNote = null;
    if (plan.kind === 'text' && plan.sql !== text) plan = { kind: 'none' };
    pageRows = 5000;
    const sql = text;
    const id = newId();
    runId = id;
    stopped = false;
    let started = Date.now();
    now = started;
    cell = busy() ? { kind: 'queued' } : { kind: 'running', started };
    checked = null;
    onrunning(true);
    try {
      const outcome = await inTurn(async () => {
        if (stopped) return null;
        started = Date.now();
        now = started;
        cell = { kind: 'running', started };
        onstart?.();
        return runSql(sql, id, undefined, { view: name, forget: madeAs !== (name ?? null) ? madeAs : null, expect: expect ?? null });
      });
      if (outcome === null) {
        cell = { kind: 'cancelled', elapsedMs: null };
        onresult?.(null);
        return false;
      }
      if (outcome.ok) {
        const p = outcome.page;
        cell = { kind: 'rows', id: p.id, table: p.table, done: p.done, elapsedMs: p.elapsedMs, closed: false, sql, query: p.query };
        onresult?.({ sql, view: !!p.view });
        refineNote = null;
        // the grid filters or sorts on the server: a result it hasn't all of is filtered and sorted there again
        if (wanted && p.query && !p.done) refineRows(wanted);
        // the view the run made, for the editors to complete; or the one dropped as the cell lost its name
        if (p.view || (madeAs && madeAs !== (name ?? null))) {
          const columns = p.view ? p.table.schema.fields.map((f) => ({ name: f.name, type: columnOf(f).type })) : [];
          setCellView(p.view, columns, madeAs);
          madeAs = p.view;
        }
        reveal();
        // a result that doesn't hold to what the cell expects fails it: Run all stops here
        checked = p.expect;
        return !p.expect || p.expect.pass;
      }
      const elapsedMs = Date.now() - started;
      const stoppedHere = outcome.error.kind === 'INTERRUPT';
      cell = stoppedHere ? { kind: 'cancelled', elapsedMs } : { kind: 'error', error: outcome.error, elapsedMs, sql };
      onresult?.(stoppedHere ? null : { sql, view: false });
      reveal();
      return false;
    } catch (e) {
      cell = { kind: 'failed', message: (e as Error).message };
      onresult?.(null);
      return false;
    } finally {
      runId = null;
      onrunning(false);
    }
  }

  // Filtering and sorting on the server, for a result the page hasn't read all of: the cell's query runs again,
  // filtered and sorted, and its rows take the place of those shown. `wanted` is what the grid asked for last.
  let wanted: RefineSpec | null = null;
  let refining = $state(false);
  let refineNote = $state<string | null>(null);
  let refineSeq = 0;
  // the server's name for the one running, stopped when another is asked for
  let refineRun: string | null = null;
  async function refineRows(spec: RefineSpec | null) {
    wanted = spec;
    if (cell.kind !== 'rows' || !cell.query) return;
    const base = cell;
    // no filter or sort, and the rows are the result's own: nothing to do
    if (!spec && !base.refine) return;
    const seq = ++refineSeq;
    refining = true;
    refineNote = null;
    // the one asked for before is of no use now: stopped if it runs, and skipped if it waits
    if (refineRun) cancel(refineRun);
    try {
      const outcome = await inTurn(async () => {
        if (seq !== refineSeq) return null;
        const id = newId();
        refineRun = id;
        try {
          return await refineSql(base.sql, spec ?? { filter: null, sort: null }, id);
        } finally {
          if (refineRun === id) refineRun = null;
        }
      });
      const now = cell;
      if (outcome === null || seq !== refineSeq || now.kind !== 'rows' || now.sql !== base.sql) {
        if (outcome?.ok && !outcome.page.done) closeResult(outcome.page.id);
        return;
      }
      if (outcome.ok) {
        const p = outcome.page;
        release(now);
        cell = { ...now, id: p.id, table: p.table, done: p.done, elapsedMs: p.elapsedMs, closed: false, refine: spec };
        pageRows = 5000;
      } else {
        refineNote = `${outcome.error.kind} Error: ${outcome.error.message}`;
      }
    } catch (e) {
      if (seq === refineSeq) refineNote = (e as Error).message;
    } finally {
      if (seq === refineSeq) refining = false;
    }
  }

  // The result as the file keeps it, for a notebook that keeps results: the first rows as Arrow, fewer when they
  // are wide; worked out again only when the rows change. A result filtered or sorted on the server isn't kept: its
  // rows are what the grid's filter asked for, which the file doesn't keep.
  let encodedFor: Table | null = null;
  let encoded: SavedOutput | null = null;
  export function saved(): SavedOutput | null {
    const ran = new Date(ranAt ?? Date.now()).toISOString();
    if (cell.kind === 'error') {
      if (cell.saved) return keptOutput;
      return { error: $state.snapshot(cell.error), ms: cell.elapsedMs, ran };
    }
    if (cell.kind !== 'rows' || cell.refine) return null;
    if (cell.saved) return keptOutput;
    if (encodedFor === cell.table && encoded) return encoded;
    const table = cell.table;
    let n = Math.min(table.numRows, SAVED_ROWS);
    let bytes = tableToIPC(table.slice(0, n), 'stream');
    while (bytes.length > SAVED_BYTES && n > 0) {
      n = Math.floor(n / 2);
      bytes = tableToIPC(table.slice(0, n), 'stream');
    }
    encoded = { arrow: toBase64(bytes), rows: table.numRows, done: cell.done, query: cell.query, ms: cell.elapsedMs, ran };
    encodedFor = table;
    return encoded;
  }

  /** What stopped the cell's last run, for Run all to say: "Binder Error", "Stopped", or null when it gave rows. */
  export function problem(): string | null {
    if (cell.kind === 'error') return `${cell.error.kind} Error`;
    if (cell.kind === 'cancelled') return 'Stopped';
    if (cell.kind === 'failed') return cell.message;
    if (cell.kind === 'rows' && checked && !checked.pass) return 'not as expected';
    return null;
  }

  /** Brings the start of the result into view when the run ends, if you are still in this cell (a run near the
   * bottom of the page would land out of sight); not when you have moved on to another. */
  async function reveal() {
    await tick();
    if (metaLine && root?.contains(document.activeElement)) metaLine.scrollIntoView({ block: 'nearest' });
  }

  /** Stops this cell's run: takes it out of the line while it waits, or stops its query. */
  export function stop() {
    if (cell.kind === 'queued') {
      stopped = true;
      cell = { kind: 'cancelled', elapsedMs: null };
    } else if (runId) {
      cancel(runId);
    }
  }

  async function runFromKeys(mode: RunMode) {
    const running = run();
    // move on at once, as Jupyter does; the result lands in this cell when it comes
    onran(mode);
    await running;
  }

  async function more() {
    if (cell.kind !== 'rows' || cell.done || cell.closed || loadingMore) return;
    const current = cell;
    loadingMore = true;
    try {
      const outcome = await nextPage(current.id, pageRows);
      pageRows = Math.min(pageRows * 2, 100000);
      if (cell !== current) return;
      if (outcome.ok) {
        // the time is the run's, up to the rows read now
        cell = { ...current, table: current.table.concat(outcome.page.table), done: outcome.page.done, elapsedMs: outcome.page.elapsedMs };
      } else {
        cell = { kind: 'error', error: outcome.error, elapsedMs: current.elapsedMs, sql: current.sql };
      }
    } catch (e) {
      if (cell !== current) return;
      if (e instanceof ApiError && e.status === 410) cell = { ...current, closed: true, closedWhy: e.message };
      else cell = { kind: 'failed', message: (e as Error).message };
    } finally {
      loadingMore = false;
    }
  }

  // the Export menu closes on a click elsewhere or Escape
  $effect(() => {
    const menu = exportMenu;
    if (!menu) return;
    const away = (e: Event) => {
      if (menu.open && !menu.contains(e.target as Node)) menu.open = false;
    };
    const key = (e: KeyboardEvent) => {
      if (e.key === 'Escape' && menu.open) menu.open = false;
    };
    window.addEventListener('pointerdown', away);
    menu.addEventListener('keydown', key);
    return () => {
      window.removeEventListener('pointerdown', away);
      menu.removeEventListener('keydown', key);
    };
  });

  async function loadAll() {
    while (cell.kind === 'rows' && !cell.done && !cell.closed && cell.table.numRows < LOAD_ALL_LIMIT) {
      const before = cell.table.numRows;
      await more();
      if (cell.kind !== 'rows' || cell.table.numRows === before) break;
    }
  }

  // a chart of every row of a result the page hasn't all of, worked out on the server: the last one asked for goes on
  let chartRun: string | null = null;
  function chartOfAll(sql: string, spec: RefineSpec | null, chart: ChartBy) {
    if (chartRun) cancel(chartRun);
    const id = newId();
    chartRun = id;
    return inTurn(async () => {
      try {
        return await chartRows(sql, spec, chart, id);
      } finally {
        if (chartRun === id) chartRun = null;
      }
    });
  }
  // a result read to its end is charted in the page; a saved one isn't run again just to chart it
  const chartServer = $derived(
    cell.kind === 'rows' && cell.query && !cell.done && !cell.saved
      ? ((sql: string, spec: RefineSpec | null) => (chart: ChartBy) => chartOfAll(sql, spec, chart))(cell.sql, cell.refine ?? null)
      : undefined,
  );
  const chartOf = $derived(cell.kind === 'rows' ? JSON.stringify([cell.sql, cell.refine ?? null, cell.refine ? 0 : cell.id]) : '');

  // the server keeps the rows of a result the page hasn't read yet, past other runs, until the page lets it go
  function release(of: CellState = cell) {
    if (of.kind === 'rows' && !of.done && !of.closed && of.id >= 0) closeResult(of.id);
  }
  onDestroy(() => release());

  // the SQL that made the result on screen, which the plan and the export are of; the editor may have moved on
  const ranSql = $derived(cell.kind === 'rows' ? cell.sql : null);
  const edited = $derived((cell.kind === 'rows' || cell.kind === 'error') && cell.sql !== text);

  async function showPlan(analyze: boolean) {
    const sql = ranSql ?? text;
    if (!sql.trim()) return;
    plan = { kind: 'loading', analyze };
    onrunning(true);
    try {
      const outcome = await inTurn(() => explain(sql, analyze));
      plan = outcome.ok
        ? { kind: 'text', text: outcome.plan, analyze, sql }
        : { kind: 'error', message: `${outcome.error.kind} Error: ${outcome.error.message}` };
    } catch (e) {
      plan = { kind: 'error', message: (e as Error).message };
    } finally {
      onrunning(false);
    }
  }

  async function download(format: ExportFormat) {
    if (exportMenu) exportMenu.open = false;
    if (!ranSql) return;
    const sql = ranSql;
    exporting = format;
    exportNote = null;
    onrunning(true);
    try {
      const stem = (notebook ?? 'result').replace(/\.pnb$/, '').split('/').pop() ?? 'result';
      const name = count === null ? stem : `${stem}-${count}`;
      const outcome = await inTurn(() => exportResult(sql, format, name));
      if (!outcome.ok) {
        exportNote = { ok: false, text: `${outcome.error.kind} Error: ${outcome.error.message}` };
        return;
      }
      const link = document.createElement('a');
      link.href = outcome.url;
      link.rel = 'noopener';
      link.download = '';
      document.body.append(link);
      link.click();
      link.remove();
      exportNote = { ok: true, text: `Exported ${format.toUpperCase()} · ${size(outcome.bytes)}` };
    } catch (e) {
      exportNote = { ok: false, text: (e as Error).message };
    } finally {
      exporting = null;
      onrunning(false);
    }
  }

  /** What a statement's result says, when it is a count of rows changed or a success, not rows to show. */
  function statementSummary(table: Table): string | null {
    if (table.numCols === 0) return 'Done';
    if (table.numCols !== 1 || table.numRows > 1) return null;
    const field = table.schema.fields[0];
    if (field.name === 'Count') {
      const n = table.numRows ? Number(table.getChildAt(0)?.get(0) ?? 0) : 0;
      return `Done · ${fmt.format(n)} ${n === 1 ? 'row' : 'rows'} changed`;
    }
    if (field.name === 'Success') return 'Done';
    return null;
  }

  const size = (n: number) => (n < 1024 ? `${n} B` : n < 1048576 ? `${(n / 1024).toFixed(1)} KB` : `${(n / 1048576).toFixed(1)} MB`);
  const fmt = new Intl.NumberFormat();
  const clockTime = new Intl.DateTimeFormat(undefined, { hour: '2-digit', minute: '2-digit' });
  const savedFormat = new Intl.DateTimeFormat(undefined, { dateStyle: 'medium', timeStyle: 'short' });
  /** When a kept result ran, as the meta line says it: "Dec 9, 2026, 6:50 AM". */
  function savedTime(ran: string): string {
    const at = Date.parse(ran);
    return Number.isNaN(at) ? 'earlier' : savedFormat.format(at);
  }
  const ms = (n: number) => (n < 1000 ? `${n} ms` : `${(n / 1000).toFixed(n < 10000 ? 2 : 1)} s`);
</script>

<!-- svelte-ignore a11y_no_static_element_interactions -->
<div class="sql" bind:this={root} onkeydown={formatKeys}>
  <div class="chead">
    {#if cell.kind === 'running' || cell.kind === 'queued'}
      <RunButton busy onclick={stop} label={cell.kind === 'queued' ? 'Take the cell out of the queue' : 'Stop the query'} title={cell.kind === 'running' ? `Stop · running ${ms(now - cell.started)}` : 'Stop · queued'} />
    {:else}
      <RunButton busy={false} onclick={() => run()} label="Run cell" title="Run (Shift+Enter)" />
    {/if}
    <button
      type="button"
      class="fold"
      aria-expanded={!foldSource}
      aria-label={foldSource ? 'Show the SQL' : 'Fold the SQL'}
      title={foldSource ? 'Show the SQL' : 'Fold the SQL away'}
      onclick={() => onfold?.('source', !foldSource)}><svg class="chev" class:shut={foldSource} viewBox="0 0 10 10" width="10" height="10" aria-hidden="true"><path d="M2 3.5 5 6.5 8 3.5" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" /></svg>SQL</button>
    {#if cell.kind !== 'idle' || foldOutput}
      <button
        type="button"
        class="fold"
        aria-expanded={!foldOutput}
        aria-label={foldOutput ? 'Show the result' : 'Fold the result'}
        title={foldOutput ? 'Show the result' : 'Fold the result away (the line of rows and time stays)'}
        onclick={() => onfold?.('output', !foldOutput)}><svg class="chev" class:shut={foldOutput} viewBox="0 0 10 10" width="10" height="10" aria-hidden="true"><path d="M2 3.5 5 6.5 8 3.5" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" /></svg>Result</button>
    {/if}
    {#if naming}
      <span class="naming">
        <input
          bind:this={nameInput}
          bind:value={nameDraft}
          class:bad={!!nameProblem}
          aria-label="Name of the cell's result"
          aria-invalid={!!nameProblem}
          aria-describedby={nameProblem ? `name-problem-${uid}` : undefined}
          placeholder="name"
          spellcheck="false"
          autocomplete="off"
          oninput={() => (nameProblem = null)}
          onkeydown={(e) => {
            if (e.key === 'Enter') {
              e.preventDefault();
              commitName();
            } else if (e.key === 'Escape') {
              e.preventDefault();
              e.stopPropagation();
              naming = false;
            }
          }}
          onblur={() => {
            if (!commitName()) naming = false;
          }} />
        {#if nameProblem}<span class="problem" id="name-problem-{uid}" role="alert">{nameProblem}</span>{/if}
      </span>
    {:else}
      <button
        type="button"
        class="name"
        class:set={!!name}
        onclick={editName}
        aria-label={name ? `Rename ${name}` : 'Name the result'}
        title={name ? `Later cells read this result with FROM ${name} (a temporary view of its last query). Click to rename; empty takes the name away` : 'Name the result, so later cells read it with FROM name'}>{#if name}<span class="as">as</span> {name}{:else}+ name{/if}</button>
    {/if}
    {#if expecting}
      <span class="expecting" role="group" aria-label="What the result should be">
        <select bind:value={expectDraft.of} aria-label="What to check">
          <option value="rows">rows</option>
          <option value="value">first value</option>
        </select>
        <select bind:value={expectDraft.op} aria-label="How it compares">
          <option value="=">=</option>
          <option value="!=">≠</option>
          <option value="<">&lt;</option>
          <option value="<=">≤</option>
          <option value=">">&gt;</option>
          <option value=">=">≥</option>
        </select>
        <input
          id="expect-value-{uid}"
          bind:value={expectDraft.value}
          class:bad={!!expectProblem}
          aria-label="Expected"
          aria-invalid={!!expectProblem}
          placeholder={expectDraft.of === 'rows' ? '0' : '1000'}
          spellcheck="false"
          autocomplete="off"
          oninput={() => (expectProblem = null)}
          onkeydown={(e) => {
            if (e.key === 'Enter') {
              e.preventDefault();
              commitExpect(expectDraft);
            } else if (e.key === 'Escape') {
              e.preventDefault();
              e.stopPropagation();
              expecting = false;
            }
          }} />
        <button type="button" class="name set" onclick={() => commitExpect(expectDraft)}>Set</button>
        {#if expect}<button type="button" class="name" onclick={() => commitExpect(undefined)}>Remove</button>{/if}
        <button type="button" class="name" onclick={() => (expecting = false)}>Cancel</button>
        {#if expectProblem}<span class="problem" role="alert">{expectProblem}</span>{/if}
      </span>
    {:else}
      <button
        type="button"
        class="name expect"
        class:set={!!expect}
        onclick={editExpect}
        aria-label={expect ? `Expect ${describeExpect(expect)}; change` : 'Expect something of the result'}
        title={expect ? 'The cell fails when its result doesn\'t hold to this: Run all and a run from the command line stop here. Click to change or remove' : 'Expect something of the result (no rows, at least so many, a value): the cell fails when it doesn\'t hold'}>{#if expect}<span class="as">expect</span> {shortExpect(expect)}{:else}+ expect{/if}</button>
    {/if}
    {#if name && readers > 0 && cell.kind === 'rows' && cell.query}
      <button type="button" class="readers" onclick={() => onrunreaders?.()} title="Run the cells that read {name}, and those that read them, each after the cells it reads">{readers === 1 ? 'Run the cell that reads it' : `Run the ${readers} cells that read it`}</button>
    {/if}
    {#if formatProblem}<span class="formatted" role="status">{formatProblem}</span>{/if}
    {#if count !== null && ranAt !== null}
      <span class="count" title="Run {count} of this page">Ran {clockTime.format(ranAt)}</span>
    {/if}
  </div>

  {#if foldSource}
    <button type="button" class="folded" onclick={() => focus('start')} title="Show the SQL">
      <span class="first">{firstLine || 'empty'}</span>{#if lineCount > 1}<span class="lines">{lineCount} lines</span>{/if}
    </button>
  {/if}
  <div class="query" hidden={foldSource}>
    <Editor bind:this={editor} value={source} onchange={(v) => ((text = v), onchange(v))} onrun={runFromKeys} {onfocus} {mark} {autofocus} {onleave} />
  </div>

  {#if checked && cell.kind === 'rows'}
    <p class="checked" class:fail={!checked.pass} role={checked.pass ? 'status' : 'alert'}>{checked.pass ? '✓' : '✗'} {checked.text}</p>
  {/if}
  {#if cell.kind !== 'idle'}
    <!-- edited here, at once; else what the notebook says (something the cell reads changed since) -->
    {@const outdated = cell.kind === 'rows' || cell.kind === 'error' ? (edited ? 'edited since it ran' : stale) : null}
    <div class="result" class:dated={!!outdated}>
      <div class="meta" aria-live="polite" bind:this={metaLine}>
        {#if cell.kind === 'queued'}
          <span class="spin"></span> Queued: waits for the cell running before it
        {:else if cell.kind === 'running'}
          <span class="spin"></span> Running · {ms(now - cell.started)}
        {:else if cell.kind === 'rows'}
          {@const summary = cell.query ? null : statementSummary(cell.table)}
          {#if summary}
            {summary} · {ms(cell.elapsedMs)}
          {:else}
            {#if cell.done || cell.saved}
              {fmt.format(cell.table.numRows)} {cell.table.numRows === 1 ? 'row' : 'rows'}
            {:else}
              <span title="The result has more rows; they load as you scroll">{fmt.format(cell.table.numRows)} rows so far</span>
            {/if}
            · {cell.table.numCols} {cell.table.numCols === 1 ? 'column' : 'columns'}{#if tab === 'table' && hiddenRight > 0}&nbsp;<span class="scroll" title="{hiddenRight} {hiddenRight === 1 ? 'column is' : 'columns are'} to the right">(scroll →)</span>{/if} · {ms(cell.elapsedMs)}
            {#if loadingMore}<span>· loading more…</span>{/if}
            {#if cell.saved}<span class="kept" title="Kept in the notebook file from the run then; run the cell for the rows now">· saved {savedTime(cell.saved.ran)}{cell.table.numRows < cell.saved.rows ? `: the first ${fmt.format(cell.table.numRows)} of ${cell.saved.done ? '' : 'the '}${fmt.format(cell.saved.rows)} rows${cell.saved.done ? '' : ' loaded then'}` : cell.saved.done ? '' : ': the rows loaded then'}</span>
            {:else if cell.closed}<span>· {cell.closedWhy ?? 'closed; run the cell again for the rest'}</span>{/if}
          {/if}
        {:else if cell.kind === 'error'}
          {#if cell.error.line}Error at line {cell.error.line}, column {cell.error.column}{:else}Error{/if}
          · {ms(cell.elapsedMs)}
          {#if cell.saved}<span class="kept" title="Kept in the notebook file from the run then">· saved {savedTime(cell.saved.ran)}</span>{/if}
        {:else if cell.kind === 'cancelled'}
          {cell.elapsedMs === null ? 'Stopped before it ran' : `Stopped after ${ms(cell.elapsedMs)}`}
        {/if}
        {#if outdated}
          <span class="outdated" title="The rows, the plan and an export are of the SQL that ran, with what it read then"
            ><svg viewBox="0 0 16 16" width="13" height="13" aria-hidden="true"><circle cx="8" cy="8" r="6.2" fill="none" stroke="currentColor" stroke-width="1.5" /><path d="M8 4.6V8l2.4 1.6" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" /></svg>Out of date: {outdated}</span>
          <button type="button" class="rerun" onclick={() => run()}>Run again</button>
        {/if}
      </div>
      {#if foldOutput}
        <!-- folded: the line above says what is there -->
      {:else if cell.kind === 'rows' && cell.table.numCols > 0 && !(!cell.query && statementSummary(cell.table))}
        {@const tabsShown = cell.query ? tabOrder : (['table', 'plan'] as const)}
        {@const gridTab = tab === 'table' || (tab === 'chart' && !cell.query)}
        {@const query = cell.query}
        {@const allRows = cell.done ? cell.table.numRows : null}
        {#snippet tabsBar()}
          <div role="tablist" aria-label="Result">
            {#each tabsShown.map((t) => [t, t === 'table' ? 'Table' : t === 'chart' ? 'Chart' : 'Plan']) as [id, label] (id)}
              <button
                type="button"
                role="tab"
                id="tab-{uid}-{id}"
                aria-selected={tab === id}
                aria-controls="panel-{uid}"
                tabindex={tab === id ? 0 : -1}
                class:on={tab === id}
                onclick={() => pickTab(id as typeof tab)}
                onkeydown={tabKeys}>{label}</button>
            {/each}
          </div>
        {/snippet}
        {#snippet exportButton()}
          {#if query}
            <details class="export" bind:this={exportMenu}>
              <summary class="tool"
                ><svg viewBox="0 0 16 16" width="15" height="15" aria-hidden="true"><path d="M8 2.5v8M4.5 7 8 10.5 11.5 7M3 13.5h10" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round" /></svg>{exporting ? `Exporting ${exporting.toUpperCase()}…` : 'Export'}<svg class="caret" viewBox="0 0 10 10" width="9" height="9" aria-hidden="true"><path d="M2 3.5 5 6.5 8 3.5" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" /></svg></summary>
              <div class="menu">
                {#each [['csv', 'CSV'], ['parquet', 'Parquet'], ['json', 'JSON lines']] as [format, label] (format)}
                  <button type="button" disabled={!!exporting} onclick={() => download(format as ExportFormat)}>{label}</button>
                {/each}
                <p>The whole result{allRows !== null ? `, all ${fmt.format(allRows)} rows` : ''}: the query runs again with COPY, so rows that change (random(), now(), a LIMIT without ORDER BY) may differ from these.</p>
              </div>
            </details>
          {/if}
        {/snippet}
        {#if !gridTab}
          <div class="tabs">
            {@render tabsBar()}
            <span class="sp"></span>
            {@render exportButton()}
          </div>
        {/if}
        {#if exportNote}<p class="exported" class:bad={!exportNote.ok}>{exportNote.text}</p>{/if}
        <div role="tabpanel" id="panel-{uid}" aria-labelledby="tab-{uid}-{tab}">
        {#if gridTab}
          <ResultGrid lead={tabsBar} trail={exportButton} table={cell.table} done={cell.done || cell.closed} loading={loadingMore} onmore={more} onrefine={cell.query ? refineRows : undefined} refined={!!cell.refine} {refining} {refineNote} bind:height={gridHeight} bind:hiddenRight hidden={hiddenColumns} onhidden={(names) => ((hiddenColumns = names), keepView())} />
          {#if cell.done && cell.table.numRows === 0}<p class="hint none">No rows.</p>{/if}
        {:else if tab === 'chart'}
          {#await chartView()}
            <p class="hint">Loading the chart…</p>
          {:then { default: ChartView }}
            <ChartView table={cell.table} done={cell.done || cell.closed} loading={loadingMore} spec={chartSpec} onspec={(s) => ((chartSpec = s), keepView())} onloadall={loadAll} server={chartServer} serverOf={chartOf} />
          {:catch e}
            <pre class="err">Can't load the chart: {(e as Error).message}</pre>
          {/await}
        {:else}
          <div class="plan">
            <div class="planbar">
              <button type="button" class="btn" onclick={() => showPlan(false)} disabled={plan.kind === 'loading'}>Explain</button>
              <button
                type="button"
                class="btn"
                onclick={() => showPlan(true)}
                disabled={plan.kind === 'loading' || !cell.query}
                title={cell.query ? 'EXPLAIN ANALYZE runs the last statement again' : 'Explain analyze would run the statement again (insert again, create again): it is for queries only'}>Explain analyze</button>
              <span class="hint">
                {#if plan.kind === 'loading'}{plan.analyze ? 'Running with timings…' : 'Planning…'}
                {:else if plan.kind === 'text'}{plan.analyze ? 'Run with timings (EXPLAIN ANALYZE)' : 'Plan (EXPLAIN)'} of the last statement
                {:else}The plan of the cell's last statement. Explain analyze runs it again and times each step.{/if}
              </span>
            </div>
            {#if plan.kind === 'text'}
              <!-- a long plan scrolls: it takes focus so the keyboard can scroll it -->
              <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
              <pre class="tree" tabindex="0" aria-label="Query plan">{plan.text}</pre>
            {:else if plan.kind === 'error'}
              <pre class="err">{plan.message}</pre>
            {/if}
          </div>
        {/if}
        </div>
      {:else if cell.kind === 'error'}
        <pre class="err"><b>{cell.error.kind} Error</b>: {cell.error.message}</pre>
        {#if noInput}
          <p class="notrun">
            No input is named <code>${noInput}</code>.
            <button type="button" class="btn" onclick={() => onaddinput?.(noInput)}>Add an input ${noInput}</button>
          </p>
        {/if}
        {#if notRun}
          <p class="notrun">
            <code>{notRun}</code> is the name of a cell that hasn't run since the notebook started.
            <button type="button" class="btn" onclick={() => onrunnamed?.(notRun)}>Run it, then this cell</button>
          </p>
        {/if}
        {#if suggestion}
          <div class="use" role="group" aria-label="Suggested names">
            {#each suggestion.names as n (n.sql)}
              <button type="button" class="btn" onclick={() => useName(n.sql)} title="Put {n.sql} in place of {text.slice(suggestion.from, suggestion.to)}">Use <code>{n.sql}</code></button>
            {/each}
          </div>
        {/if}
      {:else if cell.kind === 'failed'}
        <pre class="err">{cell.message}</pre>
      {/if}
    </div>
  {/if}
</div>

<style>
  .chead { display: flex; align-items: center; gap: 8px; padding: 6px 10px; font-size: 13px; color: var(--mute); }
  /* the query area: the SQL in a box of its own, a step off the cell */
  .query, .folded { margin: 0 10px 10px; width: auto; background: var(--code); border: 1px solid var(--code-line); border-radius: 8px; }
  .query[hidden] { display: none; }
  .name { border: 1px dashed var(--line); background: none; color: var(--mute); font: 12px var(--mono); padding: 1px 8px; border-radius: 999px; cursor: pointer; }
  .name:hover { color: var(--ink); border-color: var(--mute); }
  .name.set { border-style: solid; color: var(--ink); background: var(--panel); }
  .name .as { color: var(--mute); font-family: Inter, system-ui, sans-serif; }
  .expecting { display: inline-flex; align-items: center; gap: 6px; flex-wrap: wrap; }
  .expecting select, .expecting input { font: 12px var(--mono); padding: 2px 6px; border: 1px solid var(--line); border-radius: 6px; background: var(--bg); color: var(--ink); }
  .expecting input { width: 12ch; }
  .expecting input.bad { border-color: var(--err); }
  .expecting .problem { color: var(--err); font-size: 12px; }
  .checked { margin: 6px 12px 0; font-size: 13px; font-weight: 600; color: var(--ok, #1f7a4d); }
  .checked.fail { color: var(--err); }
  .name:focus-visible, .naming input:focus-visible { outline: 2px solid var(--kw); outline-offset: 1px; }
  .naming { display: inline-flex; align-items: center; gap: 6px; }
  .naming input { font: 12px var(--mono); width: 14ch; padding: 2px 8px; border: 1px solid var(--line); border-radius: 999px; background: var(--bg); color: var(--ink); }
  .naming input.bad { border-color: var(--err); }
  .naming .problem { color: var(--err); font-size: 12px; }
  .readers { border: 0; background: none; color: var(--kw); font: 12px Inter, system-ui, sans-serif; padding: 1px 4px; cursor: pointer; text-decoration: underline; text-underline-offset: 2px; }
  .readers:focus-visible { outline: 2px solid var(--kw); outline-offset: 1px; border-radius: 4px; }
  .notrun { display: flex; flex-wrap: wrap; align-items: center; gap: 8px; margin: 8px 0 0; font-size: 13px; color: var(--ink); }
  .notrun code { font: 12.5px var(--mono); background: var(--panel); padding: 1px 6px; border-radius: 4px; }
  .formatted { color: var(--err); font-size: 12px; }
  .count { font-variant-numeric: tabular-nums; font-size: 12px; }
  .result { --line: var(--result-line); border-top: 1px solid var(--cell-line); border-radius: 0 0 9px 9px; padding: 8px 10px 10px; background: var(--result); }
  /* a result older than what it reads: dimmed under its line, which says why */
  .result.dated > :not(.meta) { opacity: 0.55; transition: opacity 0.15s; }
  .result.dated:hover > :not(.meta), .result.dated:focus-within > :not(.meta) { opacity: 0.85; }
  .outdated { display: inline-flex; align-items: center; gap: 5px; color: var(--warn); font-weight: 500; }
  .outdated svg { flex: none; }
  .rerun { border: 1px solid var(--line); background: var(--bg); color: var(--ink); font: 500 12px Inter, system-ui, sans-serif; padding: 1px 8px; border-radius: 999px; cursor: pointer; }
  .rerun:hover { border-color: var(--warn); }
  .rerun:focus-visible { outline: 2px solid var(--kw); outline-offset: 1px; }
  /* scrolled to after a run with a few rows of the result under it */
  .meta { scroll-margin-bottom: 160px; scroll-margin-top: 64px; font-size: 13px; color: var(--mute); padding: 0 2px 8px; display: flex; align-items: center; gap: 6px; flex-wrap: wrap; }
  .spin { width: 12px; height: 12px; border: 2px solid var(--line); border-top-color: var(--ink); border-radius: 50%; animation: spin 0.8s linear infinite; }
  @keyframes spin { to { transform: rotate(360deg); } }
  @media (prefers-reduced-motion: reduce) { .spin { animation: none; } }
  .tabs { display: flex; align-items: center; gap: 8px; margin: -2px 0 8px; font-size: 13px; flex-wrap: wrap; }
  [role='tablist'], .export { flex: none; }
  summary { white-space: nowrap; }
  .exported { margin: -2px 2px 8px; font-size: 13px; overflow-wrap: anywhere; }
  .fold:focus-visible, .folded:focus-visible { outline: 2px solid var(--kw); outline-offset: 1px; }
  .fold { border: 0; background: none; color: var(--mute); font: 12px Inter, system-ui, sans-serif; padding: 2px 6px; border-radius: 6px; cursor: pointer; display: inline-flex; align-items: center; gap: 3px; }
  .fold:hover { color: var(--ink); background: var(--panel); }
  .chev { flex: none; transition: transform 0.12s; }
  .chev.shut { transform: rotate(-90deg); }
  @media (prefers-reduced-motion: reduce) { .chev { transition: none; } }
  .folded { display: flex; gap: 12px; align-items: baseline; text-align: left; padding: 8px 12px; cursor: pointer; color: var(--mute); font: 13px var(--mono); }
  .folded .first { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; min-width: 0; }
  .folded .lines { flex: none; font: 12px Inter, system-ui, sans-serif; }
  .folded:hover .first { color: var(--ink); }
  .use { display: flex; flex-wrap: wrap; gap: 6px; margin-top: 8px; }
  .use code { font: 12.5px var(--mono); }
  .none { margin: 6px 2px 0; }
  [role='tablist'] { display: flex; border: 1px solid var(--line); border-radius: 8px; padding: 2px; gap: 2px; }
  [role='tab'] { border: 0; background: none; color: var(--mute); font: 500 13px Inter, system-ui, sans-serif; padding: 3px 12px; border-radius: 6px; cursor: pointer; }
  [role='tab'].on { background: var(--panel); color: var(--ink); box-shadow: 0 0 0 1px var(--line); }
  [role='tab']:not(.on):hover { color: var(--ink); background: var(--panel); }
  [role='tab']:focus-visible, .menu button:focus-visible { outline: 2px solid var(--kw); outline-offset: 1px; }
  .sp { flex: 1; }
  .exported { color: var(--mute); }
  .exported.bad { color: var(--err); }
  .export { position: relative; }
  .export[open] { z-index: 6; }
  .menu { position: absolute; right: 0; top: calc(100% + 4px); z-index: 5; width: 260px; max-width: 80vw; background: var(--bg); border: 1px solid var(--line); border-radius: 10px; padding: 4px; box-shadow: 0 8px 28px rgb(0 0 0 / 0.12); }
  .menu button { display: block; width: 100%; text-align: left; border: 0; background: none; color: var(--ink); font: 13px Inter, system-ui, sans-serif; padding: 8px 10px; border-radius: 6px; cursor: pointer; }
  .menu button:hover:not(:disabled) { background: var(--active); }
  .menu p { margin: 4px 10px 4px; font-size: 11.5px; color: var(--mute); }
  .planbar { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; margin-bottom: 8px; }
  .btn { font: 500 13px Inter, system-ui, sans-serif; border: 1px solid var(--line); background: var(--bg); color: var(--ink); border-radius: 6px; padding: 3px 10px; cursor: pointer; }
  .btn:hover:not(:disabled) { border-color: var(--ink); }
  .hint { color: var(--mute); font-size: 12.5px; }
  .tree:focus-visible { outline: 2px solid var(--kw); outline-offset: 1px; }
  .tree { margin: 0; font: 12px/1.15 var(--mono); background: var(--panel); border: 1px solid var(--line); border-radius: 8px; padding: 10px 12px; overflow: auto; max-height: 520px; }
  .err { margin: 0; background: var(--errbg); color: var(--err); border-radius: 8px; padding: 10px 12px; font: 13px/1.5 var(--mono); white-space: pre-wrap; overflow-wrap: anywhere; }
</style>
