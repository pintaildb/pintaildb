<script lang="ts">
  // The notebook: its cells, the file it is saved in, and the sidebar of notebooks, outline and tables.
  import { onMount, tick, untrack } from 'svelte';
  import {
    ApiError,
    Conflict,
    DATA_FILES,
    addFile,
    cancelOnLeave,
    connection,
    deleteNotebook,
    info,
    listNotebooks,
    readNotebook,
    renameNotebook,
    restartSession,
    restoreTrashed,
    restoreVersion,
    run,
    closeResult,
    saveNotebook,
    setInputs,
    stopServer,
    useLink,
    type CellKind,
    type Info,
    type Listed,
    type NotebookCell,
    type SavedOutput,
  } from './api.svelte';
  import type { RunMode } from './Editor.svelte';
  import { flushUntitled, keepUntitled, loadUntitled, untitledOnLeave } from './untitled';
  import MarkdownCell from './MarkdownCell.svelte';
  import { SAVED_TOTAL_BYTES, cellName, cleanInput, cleanPath, guessKind, newCell, newId, outlineOf, paramsOf, readersOf, runOrder, scheduleError, sourcesOf, store, toFile, usersOf } from './notebook';
  import InputCell from './InputCell.svelte';
  import RunCell from './RunCell.svelte';
  import { reportHtml, reportMarkdown, type ReportCell, type Shown } from './report';
  import FindBar from './FindBar.svelte';
  import History from './History.svelte';
  import Trash from './Trash.svelte';
  import CommandPalette, { type Command } from './CommandPalette.svelte';
  import SchemaTree from './SchemaTree.svelte';
  import InputsPanel, { type InputDraft, type PanelInput } from './InputsPanel.svelte';
  import Sidebar from './Sidebar.svelte';
  import { catalog, forgetCellViews, refreshCatalog } from './catalog.svelte';
  import { inTurn } from './turns';
  import { choosePalette, chooseTheme, paletteName, palettes, theme, type Palette, type ThemeChoice } from './theme.svelte';
  import SqlCell from './SqlCell.svelte';

  type Refs = {
    run?: () => Promise<boolean>;
    stop?: () => void;
    problem?: () => string | null;
    focus: (at?: 'start' | 'end') => void;
    insert?: (text: string) => void;
    clear?: () => void;
    hasOutput?: () => boolean;
    format?: () => Promise<string | null>;
    revealText?: (from: number, to: number) => Promise<void>;
    replaceText?: (from: number, to: number, text: string) => void;
    report?: () => Shown;
    saved?: () => SavedOutput | null;
  };
  type Dialog =
    | { kind: 'new' | 'save-as' | 'rename'; name: string; error: string; inputs?: { id: string; name: string; value: string; type: string }[] }
    | { kind: 'delete'; error: string }
    | { kind: 'leave'; error: string }
    | { kind: 'stop'; busy: boolean; error: string }
    | { kind: 'restart'; busy: boolean; error: string }
    | { kind: 'keys' }
    | { kind: 'trash' }
    | { kind: 'history'; path: string }
    | { kind: 'schedule'; line: string; error: string }
    | { kind: 'export'; format: 'html' | 'md'; code: boolean; rows: number; runFirst: boolean; busy: boolean; error: string };

  let conn = $state<{ kind: 'loading' } | { kind: 'ready'; info: Info } | { kind: 'error'; message: string }>({ kind: 'loading' });
  let cells = $state<NotebookCell[]>([]);
  let path = $state<string | null>(null);
  let version = $state<string | null>(null);
  // the database the notebook was saved with, which saves keep; null: the one open now
  let recordedDb: string | null = null;
  // when `pintaildb notebook schedule` runs the notebook: a cron line in UTC, kept in its file
  let schedule = $state<string | null>(null);
  // the connections the notebook reads with, by name, kept in its file (their credentials are the engine's)
  let usedConnections = $state<string[]>([]);
  // set when that isn't the database open now: a banner says so
  let otherDb = $state<string | null>(null);
  let saveState = $state<'saved' | 'unsaved' | 'saving' | 'error' | 'conflict'>('saved');
  let saveError = $state('');
  let conflictVersion = $state<string | null>(null);
  // cells this browser kept of an earlier visit to the open notebook that never reached the file
  let restorable = $state<NotebookCell[] | null>(null);
  let notebooks = $state<Listed[]>([]);
  let focused = $state<string | null>(null);
  let autofocusId = $state<string | null>(null);
  let runAll = $state<{ at: number; total: number } | null>(null);
  let runQueue: string[] = [];
  let stopAll = false;
  let dialog = $state<Dialog | null>(null);
  let dialogEl: HTMLDivElement | undefined = $state();
  // the new link pasted after the server started again with a new token, and what was wrong with it
  let newLink = $state('');
  let newLinkError = $state('');
  let menuOpen = $state(false);
  // the file changed or went on disk: the header's save state opens the choices
  let diskOpen = $state(false);
  // a cell began a transaction and none has ended it: the header says so, and opens its ends
  let transactionOpen = $state(false);
  let transactionBusy = $state(false);
  let transactionError = $state('');
  // how the cells here and the file's differ: cells only here, cells only in the file
  let diskDiff = $state<{ mine: number; theirs: number } | null>(null);
  // the title being edited in place (the name without .pnb), and what was wrong with it
  let titleName = $state<string | null>(null);
  let titleError = $state('');
  let titleInput: HTMLInputElement | undefined = $state();
  let toast = $state<{ message: string; undo?: () => void } | null>(null);
  const narrowQuery = window.matchMedia('(max-width: 760px)');
  let narrow = $state(narrowQuery.matches);
  let sidebarOpen = $state(!narrowQuery.matches && store.get('pintaildb-notebook-sidebar', true));
  const PANE = 'pintaildb-notebook-pane';
  // the sidebar's two panes: the notebooks and outline, or the inputs, tables and connections
  let pane = $state<'files' | 'data'>(store.get<string>(PANE, 'files') === 'data' ? 'data' : 'files');
  function pickPane(next: 'files' | 'data') {
    pane = next;
    store.set(PANE, next);
  }
  // Where the inputs and tables are (the menu's Layout): in a panel of their own on the right, beside the cells in a
  // wide window and else a drawer over them; or in the sidebar, as its Data pane.
  type Layout = 'right' | 'sidebar';
  const LAYOUT = 'pintaildb-notebook-layout';
  const layouts: Layout[] = ['right', 'sidebar'];
  const layoutName = { right: 'Data on the right', sidebar: 'Data in the sidebar' };
  let layout = $state<Layout>(store.get<string>(LAYOUT, 'right') === 'sidebar' ? 'sidebar' : 'right');
  const DATA = 'pintaildb-notebook-tables';
  const dockQuery = window.matchMedia('(min-width: 1100px)');
  let docked = $state(dockQuery.matches);
  let dataOpen = $state(dockQuery.matches && store.get(DATA, true));
  function pickLayout(next: Layout) {
    layout = next;
    store.set(LAYOUT, next);
    dataOpen = docked && store.get(DATA, true);
    menuOpen = false;
  }
  // the data's tab: the notebook's inputs, or the tables
  const SIDE_TAB = 'pintaildb-notebook-side-tab';
  let sideTab = $state<'inputs' | 'tables'>(store.get<string>(SIDE_TAB, 'tables') === 'inputs' ? 'inputs' : 'tables');
  // a changed input runs the cells that read it, unless turned off in the Inputs panel
  const RUN_ON_CHANGE = 'pintaildb-notebook-run-on-change';
  let runOnChange = $state(store.get<boolean>(RUN_ON_CHANGE, true) !== false);
  // the input whose card the pointer is on: the cells that read it are marked
  let hoveredInput = $state<string | null>(null);
  let inputsPanel = $state<InputsPanel>();
  let loaded = $state(false);
  // the Untitled notebook has cells kept in this browser, so the sidebar lists it
  let scratchKept = $state(false);
  // the browser refused to keep the Untitled notebook (its storage is full, and no server keeps it)
  let scratchLost = false;
  // the Untitled notebook's cells as last kept (by the server, or this browser)
  let untitledCells: NotebookCell[] | null = null;
  // goes up on every open or reload: the cells are built anew, as their editors read their text once
  let generation = $state(0);
  const refs: Record<string, Refs> = $state({});
  // the cells whose query runs (or waits to), whose bar pulses; and the cell whose ⋯ menu is open
  let runningCells = $state<Record<string, boolean>>({});
  let cellMenu = $state<string | null>(null);

  // Out-of-date results. Each run takes a tick of the page's clock when it starts on the connection. A result
  // remembers its tick and the SQL it ran; a named cell's view, and an input's value, remember the tick they last
  // changed at. A result is out of date when its SQL was edited since, or when something it reads changed after it
  // ran. A named cell run again with the same SQL changes nothing: its view reads the tables when it is read.
  let clock = 0;
  const started: Record<string, number> = {};
  let ranWith = $state<Record<string, { at: number; sql: string } | null>>({});
  let changedAt = $state<Record<string, number>>({});
  let viewSql: Record<string, string> = {};
  // when the session was last restarted: results from before it are out of date
  let restartedAt = $state(0);
  // a notebook opened (or read again) starts with no results
  $effect.pre(() => {
    void generation;
    ranWith = {};
    changedAt = {};
    viewSql = {};
    restartedAt = 0;
  });
  // Whether the file keeps each SQL cell's result; then a run is a change to save, as an edit is.
  let keepResults = $state(false);
  /** Each SQL cell's result as the file keeps it, by cell id; past SAVED_TOTAL_BYTES the later ones are left out. */
  function outputs(): Record<string, SavedOutput | null> {
    const out: Record<string, SavedOutput | null> = {};
    let total = 0;
    for (const c of cells) {
      if (c.kind !== 'sql') continue;
      const o = refs[c.id]?.saved?.() ?? null;
      const size = o ? ('arrow' in o ? o.arrow.length : o.error.message.length) : 0;
      if (!o || total + size > SAVED_TOTAL_BYTES) continue;
      total += size;
      out[c.id] = o;
    }
    return out;
  }
  function scheduleDialog() {
    menuOpen = false;
    dialog = { kind: 'schedule', line: schedule ?? '0 6 * * 1-5', error: '' };
  }
  function setSchedule(line: string | null) {
    const text = line?.trim() || null;
    const wrong = text ? scheduleError(text) : null;
    if (wrong) {
      if (dialog?.kind === 'schedule') dialog.error = wrong;
      return;
    }
    schedule = text;
    dialog = null;
    changed();
    showToast(text ? `Scheduled at ${text} (UTC): pintaildb notebook schedule runs it.` : 'The notebook has no schedule now.');
  }
  function toggleResults() {
    menuOpen = false;
    keepResults = !keepResults;
    changed();
    showToast(keepResults ? 'The file keeps the results now, as they show.' : 'The file keeps no results now.');
  }
  function cellResult(id: string, result: { sql: string; view: boolean } | null) {
    if (keepResults && path) changed();
    if (!result) {
      ranWith[id] = null;
      return;
    }
    const at = started[id] ?? ++clock;
    ranWith[id] = { at, sql: result.sql };
    if (result.view && viewSql[id] !== result.sql) {
      viewSql[id] = result.sql;
      changedAt[id] = at;
    }
  }
  /** Why cell `cell`'s result is out of date, or null. */
  function staleWhy(cell: NotebookCell): string | null {
    const ran = ranWith[cell.id];
    if (!ran) return null;
    if (ran.sql !== cell.source) return 'edited since it ran';
    if (ran.at < restartedAt) return 'ran before the session was restarted';
    for (const source of sourcesOf(cells, cell.id)) {
      const at = changedAt[source.id];
      if (at !== undefined && at > ran.at) return source.kind === 'input' ? `$${source.name} changed since it ran` : `${source.name} changed since it ran`;
    }
    return null;
  }
  const staleCells = $derived(cells.filter((c) => c.kind === 'sql' && staleWhy(c) !== null));
  // deleted cells, newest last; they belong to the notebook open at `generation`
  let undos: { generation: number; undo: () => void }[] = [];
  let counter = 0;
  let edits = 0;
  let saveTimer: ReturnType<typeof setTimeout> | undefined;
  let toastTimer: ReturnType<typeof setTimeout> | undefined;
  // the save under way, and whether another was asked for meanwhile
  let inFlight: Promise<void> | null = null;
  let again = false;
  // after a failed save, the wait before the next try; it doubles up to 30 s
  let retryMs = 2000;
  // answers the Leave dialog
  let leaveAnswer: ((ok: boolean) => void) | null = null;

  const LAST = 'pintaildb-notebook-last';
  const UNSAVED = 'pintaildb-notebook-unsaved:';
  const sample = 'SELECT range AS n, n * n AS square\nFROM range(10);';

  onMount(() => {
    start();
    const keys = (e: KeyboardEvent) => {
      const mod = e.metaKey || e.ctrlKey;
      if (mod && e.key.toLowerCase() === 's') {
        e.preventDefault();
        save();
      } else if (mod && !e.shiftKey && !e.altKey && e.key.toLowerCase() === 'k' && !dialog) {
        e.preventDefault();
        paletteOpen = !paletteOpen;
      } else if (mod && e.shiftKey && e.code === 'KeyF' && !dialog) {
        e.preventDefault();
        openFind();
      } else if (mod && e.shiftKey && e.key === 'Enter') {
        e.preventDefault();
        runCells(0);
      } else if (e.key === 'Escape' && dialog) {
        e.preventDefault();
        closeDialog();
      } else if (e.key === 'Escape' && (menuOpen || diskOpen || transactionOpen)) {
        menuOpen = diskOpen = transactionOpen = false;
      } else if (e.key === 'Escape' && cellMenu) {
        const id = cellMenu;
        cellMenu = null;
        document.getElementById(`more-${id}`)?.focus();
      } else if (e.key === 'Escape' && narrow && sidebarOpen && !document.querySelector('.peek')) {
        // (a table's first rows, open over the drawer, close first)
        sidebarOpen = false;
      } else if (e.key === 'Escape' && layout === 'right' && !docked && dataOpen && !document.querySelector('.peek')) {
        dataOpen = false;
      } else if (mod && !e.shiftKey && e.key.toLowerCase() === 'z' && !dialog && !editable(e.target) && undos.length) {
        e.preventDefault();
        undoDelete();
      } else if (e.key === '?' && !mod && !dialog && !editable(e.target)) {
        e.preventDefault();
        dialog = { kind: 'keys' };
      }
    };
    const leaving = (e: BeforeUnloadEvent) => {
      if ((path && saveState !== 'saved') || (!path && scratchLost)) e.preventDefault();
    };
    const narrowed = () => {
      narrow = narrowQuery.matches;
      sidebarOpen = !narrow && store.get('pintaildb-notebook-sidebar', true);
    };
    const docking = () => {
      docked = dockQuery.matches;
      dataOpen = docked && store.get(DATA, true);
    };
    const closeMenu = (e: MouseEvent) => {
      const inside = (wrap: string) => !!(e.target as Element).closest?.(wrap);
      if (menuOpen && !inside('.menu-wrap.notebook')) menuOpen = false;
      if (diskOpen && !inside('.menu-wrap.disk')) diskOpen = false;
      if (transactionOpen && !inside('.menu-wrap.transaction')) transactionOpen = false;
      if (cellMenu && !(e.target as Element).closest?.('.more')) cellMenu = null;
    };
    window.addEventListener('keydown', keys, true);
    window.addEventListener('beforeunload', leaving);
    // a reload or a closed tab stops this page's queries, so the next page doesn't wait behind them
    window.addEventListener('pagehide', cancelOnLeave);
    window.addEventListener('pagehide', untitledOnLeave);
    window.addEventListener('click', closeMenu);
    // capture: a file dropped on an editor would else go into its text
    window.addEventListener('dragenter', dragEnter, true);
    window.addEventListener('dragover', dragOver, true);
    window.addEventListener('dragleave', dragLeave, true);
    window.addEventListener('drop', dropFiles, true);
    narrowQuery.addEventListener('change', narrowed);
    dockQuery.addEventListener('change', docking);
    // notebooks made or deleted outside the page (another editor, git pull) show when you come back to it, and every
    // half minute while it is in view
    const relist = (unattended = false) => {
      if (document.visibilityState === 'visible' && conn.kind === 'ready' && connection.online && !connection.refused && !connection.stopped) {
        refreshList(unattended);
      }
    };
    const back = () => relist();
    window.addEventListener('focus', back);
    document.addEventListener('visibilitychange', back);
    // a page that is only open doesn't keep a server going that stops when nobody uses it (--stop-after)
    let used = true;
    const uses = ['pointermove', 'pointerdown', 'wheel', 'keydown'];
    const using = () => (used = true);
    for (const use of uses) window.addEventListener(use, using, { capture: true, passive: true });
    const relistTimer = setInterval(() => {
      relist(!used);
      used = false;
    }, 30_000);
    return () => {
      window.removeEventListener('focus', back);
      for (const use of uses) window.removeEventListener(use, using, { capture: true });
      document.removeEventListener('visibilitychange', back);
      clearInterval(relistTimer);
      window.removeEventListener('keydown', keys, true);
      window.removeEventListener('beforeunload', leaving);
      window.removeEventListener('pagehide', cancelOnLeave);
      window.removeEventListener('pagehide', untitledOnLeave);
      window.removeEventListener('click', closeMenu);
      window.removeEventListener('dragenter', dragEnter, true);
      window.removeEventListener('dragover', dragOver, true);
      window.removeEventListener('dragleave', dragLeave, true);
      window.removeEventListener('drop', dropFiles, true);
      narrowQuery.removeEventListener('change', narrowed);
      dockQuery.removeEventListener('change', docking);
    };
  });

  const editable = (target: EventTarget | null) =>
    target instanceof Element && !!target.closest('input, textarea, select, [contenteditable="true"], .cm-editor');

  async function start() {
    try {
      const i = await info();
      conn = { kind: 'ready', info: i };
    } catch (e) {
      conn = { kind: 'error', message: (e as Error).message };
      return;
    }
    refreshCatalog();
    await refreshList();
    // the queries an older page kept in this browser, for a History the notebook no longer has
    store.remove('pintaildb-notebook-history');
    // the Untitled notebook: kept by the server for every notebook this user runs, when it can
    untitledCells = (await loadUntitled(!!conn.info.keeps_state))?.cells ?? null;
    scratchKept = hasScratch();
    const last = store.get<string | null>(LAST, null);
    const first = conn.info.notebook ?? (last && notebooks.some((n) => n.path === last) ? last : null);
    if (!first || !(await open(first, false))) {
      // a notebook that can't be read leaves the Untitled one open, not an empty page; the toast says why
      if (first === last) store.remove(LAST);
      openScratch();
    }
  }

  /** Goes on with the link the terminal printed after a restart: the page keeps its cells, and saves them. */
  async function connectWithLink(e: SubmitEvent) {
    e.preventDefault();
    const taken = useLink(newLink);
    if (!taken.ok) {
      newLinkError = taken.why;
      return;
    }
    newLink = '';
    newLinkError = '';
    if (conn.kind === 'ready') await reconnect();
    else await start();
    if (connection.refused) newLinkError = 'The server refused that link too: copy the last one the terminal printed.';
  }

  /** Retries the server after it stopped answering, and a save that failed meanwhile. */
  async function reconnect() {
    try {
      const i = await info();
      if (conn.kind !== 'ready') {
        conn = { kind: 'ready', info: i };
        await start();
        return;
      }
      refreshCatalog();
      await refreshList();
      if (path && (saveState === 'error' || saveState === 'unsaved')) await save();
    } catch {
      // the banner stays
    }
  }

  const transaction = $derived(catalog.schema.transaction);

  /** Ends the open transaction: its changes are kept, or undone. */
  async function endTransaction(how: 'COMMIT' | 'ROLLBACK') {
    transactionBusy = true;
    transactionError = '';
    try {
      const out = await inTurn(() => run(how, newId()));
      if (out.ok) {
        closeResult(out.page.id).catch(() => {});
        transactionOpen = false;
        showToast(how === 'COMMIT' ? 'Committed the transaction.' : 'Rolled the transaction back.');
      } else transactionError = out.error.message;
    } catch (e) {
      transactionError = (e as Error).message;
    }
    // a COMMIT that fails ends the transaction too
    await refreshCatalog();
    transactionBusy = false;
  }

  function restartDialog() {
    menuOpen = false;
    dialog = { kind: 'restart', busy: false, error: '' };
  }

  /** Starts the session again; with `run`, runs every cell in it. */
  async function restartNow(run: boolean) {
    if (dialog?.kind !== 'restart') return;
    dialog.busy = true;
    const gen = generation;
    try {
      // what runs here ends by its own Stop, and what waits is taken out of the line: none goes on in the new session
      stopRunning();
      waiting = [];
      for (const id of Object.keys(runningCells)) if (runningCells[id]) refs[id]?.stop?.();
      await restartSession();
      while (runAll || Object.values(runningCells).some(Boolean)) await new Promise((r) => setTimeout(r, 20));
    } catch (e) {
      dialog = { kind: 'restart', busy: false, error: (e as Error).message };
      return;
    }
    dialog = null;
    restartedAt = ++clock;
    viewSql = {};
    forgetCellViews();
    refreshCatalog();
    if (!run) showToast('The session was restarted.');
    else if (gen === generation) await runCells(0);
  }

  function stopDialog() {
    menuOpen = false;
    dialog = { kind: 'stop', busy: false, error: '' };
  }

  /** Stops the server, once the open notebook is saved (or its edits given up). */
  async function stopNow() {
    if (dialog?.kind !== 'stop') return;
    dialog.busy = true;
    // edits that can't be saved ask first, in a dialog in place of this one; Cancel there leaves the server running
    if (!(await canLeave())) return;
    await flushUntitled();
    try {
      await stopServer();
      dialog = null;
    } catch (e) {
      dialog = { kind: 'stop', busy: false, error: (e as Error).message };
    }
  }

  async function refreshList(unattended = false) {
    try {
      notebooks = await listNotebooks(unattended);
    } catch {
      // the list stays as it was
    }
  }

  function hasScratch(): boolean {
    return !!untitledCells?.some((c) => c.source.trim());
  }

  /** A new set of cells is shown: what was undoable or toasted was about the last. */
  function fresh() {
    generation += 1;
    undos = [];
    clearTimeout(toastTimer);
    toast = null;
    focused = null;
  }

  function openScratch() {
    // Phase 1 kept one cell's text in this browser under another key
    const old = store.get<string | null>('pintaildb-notebook-draft', null);
    cells = untitledCells?.length ? untitledCells : [newCell('sql', typeof old === 'string' ? old : sample)];
    path = null;
    version = null;
    recordedDb = null;
    schedule = null;
    usedConnections = [];
    otherDb = null;
    restorable = null;
    saveState = 'saved';
    scratchKept = true;
    fresh();
    loaded = true;
  }

  /** Waits for the open notebook to be saved; when it can't be, asks whether to leave it anyway. */
  async function canLeave(): Promise<boolean> {
    await flushSave();
    if (!path || saveState === 'saved') return true;
    return new Promise((resolve) => {
      leaveAnswer = resolve;
      dialog = { kind: 'leave', error: '' };
    });
  }

  async function answerLeave(choice: 'keep' | 'discard') {
    if (choice === 'keep') {
      if (saveState === 'conflict') await keepMine();
      else await save();
      if (saveState !== 'saved') {
        if (dialog?.kind === 'leave') dialog.error = saveState === 'conflict' ? 'It changed on disk again.' : `Still not saved: ${saveError}`;
        return;
      }
    } else if (path) {
      clearTimeout(saveTimer);
      store.remove(UNSAVED + path);
    }
    const answer = leaveAnswer;
    leaveAnswer = null;
    dialog = null;
    answer?.(true);
  }

  function closeDialog() {
    const answer = leaveAnswer;
    leaveAnswer = null;
    dialog = null;
    answer?.(false);
  }

  function afterChoice() {
    if (narrow) sidebarOpen = false;
    if (!docked) dataOpen = false;
  }

  /** Opens notebook `target`; false when it couldn't be read (a toast says why). */
  async function open(target: string, leave = true): Promise<boolean> {
    if (leave && !(await canLeave())) return false;
    try {
      const read = await readNotebook(target);
      cells = read?.notebook.cells.length ? read.notebook.cells : [newCell()];
      keepResults = !!read?.notebook.results;
      schedule = read?.notebook.schedule ?? null;
      usedConnections = read?.notebook.connections ?? [];
      version = read?.version ?? null;
      recordedDb = read?.notebook.database ?? null;
      otherDb = read?.other_database ?? null;
      path = target;
      saveState = read ? 'saved' : 'unsaved';
      const kept = store.get<NotebookCell[] | null>(UNSAVED + target, null);
      restorable = kept && JSON.stringify(kept) !== JSON.stringify(cells) ? kept : null;
      if (kept && !restorable) store.remove(UNSAVED + target);
      store.set(LAST, target);
      fresh();
      loaded = true;
      if (!read) scheduleSave();
      return true;
    } catch (e) {
      showToast(`Couldn't open ${target}: ${(e as Error).message}`);
      return false;
    }
  }

  function changed() {
    edits += 1;
    if (path) {
      if (saveState === 'conflict') {
        // nothing is saved over the other change until the banner is answered; this browser keeps the cells
        store.set(UNSAVED + path, $state.snapshot(cells));
        return;
      }
      saveState = 'unsaved';
      scheduleSave();
    } else {
      untitledCells = $state.snapshot(cells);
      const ok = keepUntitled(untitledCells);
      scratchKept = true;
      if (!ok && !scratchLost) showToast("This browser's storage is full, so the Untitled notebook isn't kept. Save it as a file.");
      scratchLost = !ok;
    }
  }

  function scheduleSave(ms = 1000) {
    clearTimeout(saveTimer);
    saveTimer = setTimeout(save, ms);
  }

  async function flushSave() {
    clearTimeout(saveTimer);
    if (inFlight) await inFlight;
    if (path && (saveState === 'unsaved' || saveState === 'error')) await save();
  }

  /** Saves the notebook; one save at a time, and a save asked for during one runs after it. */
  async function save(base?: string | null) {
    clearTimeout(saveTimer);
    if (!path) {
      dialog = { kind: 'save-as', name: 'untitled', error: '' };
      return;
    }
    if (inFlight) {
      again = true;
      return inFlight;
    }
    inFlight = (async () => {
      let from = base;
      do {
        again = false;
        await saveOnce(from === undefined ? version : from);
        from = undefined;
      } while (again && saveState === 'unsaved');
    })();
    try {
      await inFlight;
    } finally {
      inFlight = null;
    }
  }

  async function saveOnce(base: string | null) {
    if (!path || (saveState === 'conflict' && base === version)) return;
    const at = edits;
    const target = path;
    saveState = 'saving';
    try {
      const saved = await saveNotebook(target, toFile(cells, recordedDb, keepResults ? outputs() : null, schedule, usedConnections), base);
      if (path !== target) return;
      version = saved;
      retryMs = 2000;
      store.remove(UNSAVED + target);
      saveState = edits === at ? 'saved' : 'unsaved';
      if (saveState === 'unsaved') scheduleSave();
      if (!notebooks.some((n) => n.path === target)) refreshList();
    } catch (e) {
      if (path !== target) return;
      store.set(UNSAVED + target, $state.snapshot(cells));
      if (e instanceof Conflict) {
        conflictVersion = e.version;
        saveState = 'conflict';
        // the choices open over the page, which doesn't move; a click anywhere else closes them
        showDisk();
      } else {
        saveState = 'error';
        saveError = (e as Error).message;
        // a refused token doesn't get better by trying again: the banner asks for the new link
        if (!(e instanceof ApiError && e.status === 401)) {
          scheduleSave(retryMs);
          retryMs = Math.min(retryMs * 2, 30000);
        }
      }
    }
  }

  async function showDisk() {
    diskOpen = true;
    diskDiff = null;
    if (!path || conflictVersion === null) return;
    const target = path;
    try {
      const read = await readNotebook(target);
      if (!read || path !== target) return;
      const key = (c: NotebookCell) => `${c.kind}\u0000${c.source}`;
      const left = new Map<string, number>();
      for (const c of read.notebook.cells) left.set(key(c), (left.get(key(c)) ?? 0) + 1);
      let mine = 0;
      for (const c of cells) {
        const n = left.get(key(c)) ?? 0;
        if (n) left.set(key(c), n - 1);
        else mine++;
      }
      let theirs = 0;
      for (const n of left.values()) theirs += n;
      diskDiff = { mine, theirs };
    } catch {
      // the choices stay, without the counts
    }
  }

  async function keepMine() {
    diskOpen = false;
    saveState = 'unsaved';
    await save(conflictVersion);
  }

  async function reload() {
    diskOpen = false;
    if (!path) return;
    store.remove(UNSAVED + path);
    await open(path, false);
  }

  function restore() {
    if (!restorable) return;
    cells = restorable;
    restorable = null;
    fresh();
    changed();
  }

  function dropRestorable() {
    if (path) store.remove(UNSAVED + path);
    restorable = null;
  }

  /** The notebook goes on with the database open now: its file will name that one. */
  function useThisDatabase() {
    recordedDb = null;
    otherDb = null;
    changed();
  }

  function nameDialog(kind: 'new' | 'save-as' | 'rename') {
    menuOpen = false;
    // the name without .pnb, which the dialog shows after the field: typing replaces the name, not the extension
    const stem = path?.replace(/\.pnb$/, '') ?? 'untitled';
    const name = kind === 'new' ? '' : kind === 'rename' ? stem : path ? `${stem}-copy` : stem;
    // a copy can have other values in its inputs: a "north" and a "south" of one notebook
    const inputs =
      kind === 'save-as'
        ? cells
            .filter((c) => c.kind === 'input' && c.name)
            .map((c) => ({ id: c.id, name: c.name!, value: c.source, type: cleanInput(c.input).type }))
        : [];
    dialog = { kind, name, error: '', ...(inputs.length ? { inputs } : {}) };
  }

  function nameError(message: string) {
    if (dialog && (dialog.kind === 'new' || dialog.kind === 'save-as' || dialog.kind === 'rename')) dialog.error = message;
    else if (titleName !== null) titleError = message;
  }

  /** The title turns into a field with the name, selected; Enter renames (or saves Untitled), Escape leaves it. */
  async function editTitle() {
    if (!loaded) return;
    titleName = path?.replace(/\.pnb$/, '') ?? 'untitled';
    titleError = '';
    await tick();
    titleInput?.focus();
    titleInput?.select();
  }
  async function commitTitle(e: SubmitEvent) {
    e.preventDefault();
    if (titleName === null) return;
    titleError = '';
    const before = path;
    if (path) await renameTo(titleName);
    else await createAt(titleName, 'save-as');
    if (!titleError || path !== before) leaveTitle();
  }
  function leaveTitle() {
    titleName = null;
    titleError = '';
  }

  async function createAt(name: string, kind: 'new' | 'save-as') {
    const target = cleanPath(name);
    if (!target) {
      nameError('A name like checks, or reports/q1 for a folder, inside the notebook folder.');
      return;
    }
    if (kind === 'new') {
      // the notebook open now is left behind: saved first, or after asking
      const shown = dialog;
      const ok = await canLeave();
      dialog = shown;
      if (!ok) return;
    }
    const content = kind === 'new' ? [newCell()] : $state.snapshot(cells);
    // the values given for the copy's inputs
    const given = kind === 'save-as' && dialog?.kind === 'save-as' ? (dialog.inputs ?? []) : [];
    let inputsChanged = false;
    for (const g of given) {
      const c = content.find((c) => c.id === g.id);
      if (c && c.source !== g.value) {
        c.source = g.value;
        inputsChanged = true;
      }
    }
    const database = kind === 'new' ? null : recordedDb;
    try {
      // a copy keeps the results as this notebook does; a new notebook has none. Neither has a schedule: the notebook
      // scheduled stays so, and a copy doesn't run beside it
      const keep = kind !== 'new' && keepResults;
      // a copy reads with the same connections
      const uses = kind === 'new' ? [] : usedConnections;
      const saved = await saveNotebook(target, toFile(content, database, keep ? outputs() : null, null, uses), null);
      if (kind === 'save-as' && !path) {
        untitledCells = null;
        keepUntitled(null);
        scratchKept = false;
      }
      // saved as a copy because the file changed on disk: the edits kept for the old file are in the copy now
      if (kind === 'save-as' && path && saveState === 'conflict') store.remove(UNSAVED + path);
      cells = content;
      path = target;
      version = saved;
      recordedDb = database;
      schedule = null;
      usedConnections = uses;
      if (kind === 'new') otherDb = null;
      restorable = null;
      saveState = 'saved';
      store.set(LAST, target);
      dialog = null;
      fresh();
      afterChoice();
      await refreshList();
      if (kind === 'new') focusCell(cells[0].id);
      // the results shown were of the old values
      if (inputsChanged) {
        await tick();
        runInputUsers();
      }
    } catch (e) {
      nameError(e instanceof Conflict ? `${target} already exists; open it from the list, or pick another name.` : (e as Error).message);
    }
  }

  async function renameTo(name: string) {
    const target = cleanPath(name);
    if (!target) {
      nameError('A name like checks, or reports/q1 for a folder, inside the notebook folder.');
      return;
    }
    if (!path || target === path) {
      dialog = null;
      return;
    }
    await flushSave();
    if (saveState !== 'saved' || !version) {
      nameError("Save the notebook first: it isn't saved to its file now.");
      return;
    }
    const from = path;
    try {
      const saved = await renameNotebook(from, target, version);
      path = target;
      version = saved;
      store.set(LAST, target);
      store.remove(UNSAVED + from);
      dialog = null;
      await refreshList();
    } catch (e) {
      nameError(e instanceof Conflict ? `${from} changed on disk; reload it first.` : (e as Error).message);
    }
  }

  async function deleteOpen() {
    if (!path) return;
    clearTimeout(saveTimer);
    if (inFlight) await inFlight;
    const target = path;
    try {
      const trashed = version ? await deleteNotebook(target, version) : null;
      store.remove(UNSAVED + target);
      if (store.get(LAST, null) === target) store.remove(LAST);
      dialog = null;
      await refreshList();
      openScratch();
      if (trashed === null) showToast(`Deleted ${target}.`);
      else showToast(`Moved ${target} to the trash.`, () => undelete(trashed));
    } catch (e) {
      if (dialog?.kind === 'delete') {
        dialog.error = e instanceof Conflict ? `${target} changed on disk since it was opened; reload it first.` : (e as Error).message;
      }
    }
  }

  /** Puts a deleted notebook back and opens it. */
  async function restoreDeleted(id: number) {
    const back = await restoreTrashed(id);
    await refreshList();
    dialog = null;
    await open(back);
  }

  async function undelete(id: number) {
    try {
      await restoreDeleted(id);
    } catch (e) {
      showToast(`Couldn't restore it: ${(e as Error).message}`);
    }
  }

  /** The earlier versions of the open notebook, once its edits are in its file: they are compared with that. */
  async function showHistory() {
    menuOpen = false;
    if (!path || !(await canLeave())) return;
    if (saveState !== 'saved') {
      // its edits were given up: the cells are the file's again
      await reload();
    }
    if (path) dialog = { kind: 'history', path };
  }

  async function restoreTo(id: number) {
    if (!path || !version) return;
    const target = path;
    try {
      await restoreVersion(target, id, version);
    } catch (e) {
      throw e instanceof Conflict ? new Error(`${target} changed on disk since it was opened; reload it first.`) : e;
    }
    dialog = null;
    if (await open(target, false)) {
      showToast(`Restored the version of ${new Date(id).toLocaleString(undefined, { dateStyle: 'medium', timeStyle: 'short' })}.`);
    }
    await refreshList();
  }

  async function goUntitled() {
    afterChoice();
    if (path === null) return;
    if (await canLeave()) openScratch();
  }

  async function focusCell(id: string, at: 'start' | 'end' = 'end') {
    await tick();
    refs[id]?.focus(at);
  }

  function focusNext(id: string, direction: 'up' | 'down') {
    const step = direction === 'up' ? -1 : 1;
    let index = cells.findIndex((c) => c.id === id) + step;
    // an input shown in the panel alone is no cell to move to
    while (index >= 0 && index < cells.length && inPanelOnly(cells[index])) index += step;
    if (index >= 0 && index < cells.length) focusCell(cells[index].id, direction === 'up' ? 'end' : 'start');
  }

  function addCell(index: number, kind: CellKind = 'sql', source = '', name?: string) {
    const cell = newCell(kind, source);
    if (kind === 'input') {
      cell.input = { type: 'text' };
      cell.name = name ?? freeInputName();
      // a name made up is there to be changed: it opens selected
      nameFirst = name ? null : cell.id;
    }
    cells.splice(index, 0, cell);
    autofocusId = cell.id;
    changed();
    focusCell(cell.id);
    return cell;
  }

  function removeCell(id: string) {
    const index = cells.findIndex((c) => c.id === id);
    if (index < 0) return;
    const [removed] = cells.splice(index, 1);
    if (!cells.length) cells.push(newCell());
    changed();
    undos.push({
      generation,
      undo: () => {
        cells.splice(Math.min(index, cells.length), 0, removed);
        changed();
        focusCell(removed.id);
      },
    });
    deletedToast();
  }

  function deletedToast() {
    const n = undos.length;
    showToast(n === 1 ? 'Cell deleted' : `${n} cells deleted`, undoDelete);
  }

  /** Puts back the cell deleted last, if it is of the notebook open now. */
  function undoDelete() {
    const last = undos.pop();
    if (!last || last.generation !== generation) {
      undos = [];
      toast = null;
      return;
    }
    last.undo();
    if (undos.length) deletedToast();
    else toast = null;
  }

  function moveCell(id: string, by: -1 | 1) {
    const index = cells.findIndex((c) => c.id === id);
    const to = index + by;
    if (index < 0 || to < 0 || to >= cells.length) return;
    const [cell] = cells.splice(index, 1);
    cells.splice(to, 0, cell);
    changed();
    focusCell(id);
  }

  function duplicateCell(id: string) {
    const index = cells.findIndex((c) => c.id === id);
    if (index < 0) return;
    const copy = addCell(index + 1, cells[index].kind, cells[index].source);
    if (copy.kind === 'input') copy.input = cleanInput(cells[index].input);
    if (copy.kind === 'run' && cells[index].args) copy.args = { ...cells[index].args };
  }

  /** Opens a cell's ⋯ menu with its first item focused; arrows move in it, as the ARIA menu pattern has it. */
  async function openCellMenu(id: string) {
    cellMenu = cellMenu === id ? null : id;
    if (cellMenu) {
      await tick();
      document.querySelector<HTMLElement>(`#menu-${id} [role="menuitem"]:not(:disabled)`)?.focus();
    }
  }
  function cellMenuKeys(e: KeyboardEvent) {
    const items = [...(e.currentTarget as HTMLElement).querySelectorAll<HTMLElement>('[role="menuitem"]:not(:disabled)')];
    const at = items.indexOf(document.activeElement as HTMLElement);
    const next = e.key === 'ArrowDown' ? (at + 1) % items.length : e.key === 'ArrowUp' ? (at + items.length - 1) % items.length : e.key === 'Home' ? 0 : e.key === 'End' ? items.length - 1 : -1;
    if (next < 0) return;
    e.preventDefault();
    items[next]?.focus();
  }
  /** Does what a menu item says, after closing the menu. */
  function fromMenu(act: () => void) {
    cellMenu = null;
    act();
  }

  function toggleKind(id: string) {
    const cell = cells.find((c) => c.id === id);
    if (!cell) return;
    // a new id gives the cell a fresh component of the other kind
    const index = cells.indexOf(cell);
    cells[index] = { ...newCell(cell.kind === 'sql' ? 'markdown' : 'sql', cell.source) };
    changed();
    focusCell(cells[index].id);
  }

  function afterRun(id: string, mode: RunMode) {
    const index = cells.findIndex((c) => c.id === id);
    if (mode === 'insert') addCell(index + 1);
    else if (mode === 'next') {
      if (index + 1 < cells.length) focusCell(cells[index + 1].id, 'start');
      else addCell(index + 1);
    }
  }

  /** Runs the SQL cells from `from` up to (not including) `to`, in order; stops at the first that fails. A cell
   * running already is waited for: the runs queue. */
  async function runCells(from: number, to = cells.length) {
    await runList(cells.slice(from, to).filter((c) => c.kind === 'sql' || c.kind === 'run'));
  }

  // The notebook's inputs go with every run, plan and export: a cell reads them as `$name`
  setInputs(() => paramsOf(cells));

  let nameFirst = $state<string | null>(null);

  // Export: the notebook as a report, an HTML file or Markdown, of what its cells show now (after Run all, if asked)
  function exportDialog() {
    menuOpen = false;
    dialog = { kind: 'export', format: 'html', code: true, rows: 50, runFirst: false, busy: false, error: '' };
  }
  async function exportReport() {
    if (dialog?.kind !== 'export') return;
    const d = dialog;
    d.busy = true;
    d.error = '';
    try {
      if (d.runFirst) {
        await runCells(0);
        if (dialog !== d) return;
      }
      const report: ReportCell[] = cells.map((c) =>
        c.kind === 'markdown'
          ? { kind: 'markdown', source: c.source }
          : c.kind === 'input'
            ? { kind: 'input', name: c.name ?? '', value: c.source, type: c.input?.type ?? 'text' }
            : c.kind === 'run'
              ? { kind: 'markdown', source: c.source ? `*Runs the notebook* \`${c.source}\`` : '' }
              : { kind: 'sql', source: c.source, name: c.name, shown: refs[c.id]?.report?.() ?? { kind: 'none' } },
      );
      const title = path ? path.replace(/\.pnb$/, '').split('/').pop()! : 'Untitled';
      const options = { code: d.code, rows: d.rows };
      const text = d.format === 'html' ? await reportHtml(title, report, options) : reportMarkdown(title, report, options);
      const blob = new Blob([text], { type: d.format === 'html' ? 'text/html' : 'text/markdown' });
      const url = URL.createObjectURL(blob);
      const a = document.createElement('a');
      a.href = url;
      a.download = `${title}.${d.format}`;
      document.body.appendChild(a);
      a.click();
      a.remove();
      setTimeout(() => URL.revokeObjectURL(url), 10_000);
      closeDialog();
      showToast(`Exported ${title}.${d.format}`);
    } catch (e) {
      d.error = e instanceof Error ? e.message : String(e);
    } finally {
      d.busy = false;
    }
  }

  /** A name no cell has: input1, input2, … */
  function freeInputName(): string {
    const taken = new Set(cells.map((c) => c.name?.toLowerCase()));
    let n = 1;
    while (taken.has(`input${n}`)) n++;
    return `input${n}`;
  }

  /** Keeps input `id`'s new value and runs the cells that read it, and theirs. */
  function inputChanged(id: string, value: string) {
    const cell = cells.find((c) => c.id === id);
    if (!cell) return;
    if (cell.source !== value) changedAt[id] = ++clock;
    cell.source = value;
    changed();
    if (!runOnChange) return;
    const ids = usersOf(cells, id);
    if (ids.length) runList(runOrder(cells, ids));
  }

  /** An input shown in the Inputs panel alone, not among the cells. */
  function inPanelOnly(cell: NotebookCell): boolean {
    return cell.kind === 'input' && cleanInput(cell.input).panel === true;
  }

  // the inputs the panel lists: the input cells with a name, the first of a name
  const panelInputs: PanelInput[] = $derived.by(() => {
    const seen = new Set<string>();
    const out: PanelInput[] = [];
    for (const c of cells) {
      if (c.kind !== 'input' || !c.name || cellName(c.name) !== null || seen.has(c.name.toLowerCase())) continue;
      seen.add(c.name.toLowerCase());
      out.push({ id: c.id, name: c.name, value: c.source, spec: cleanInput(c.input), users: usersOf(cells, c.id).length });
    }
    return out;
  });
  // each cell's number as the page shows it: inputs in the panel alone are no cells there
  const shown: Record<string, number> = $derived.by(() => {
    const out: Record<string, number> = {};
    let n = 0;
    for (const c of cells) if (!inPanelOnly(c)) out[c.id] = ++n;
    return out;
  });
  // the cells that read the input under the pointer in the panel
  const hoveredReaders = $derived(new Set(hoveredInput ? usersOf(cells, hoveredInput) : []));

  function showSide(tab: 'inputs' | 'tables') {
    sideTab = tab;
    store.set(SIDE_TAB, tab);
    if (layout === 'right') {
      if (!dataOpen) toggleData();
      return;
    }
    pickPane('data');
    sidebarOpen = true;
  }

  /** Opens the Inputs panel's form for a new input `name`, of the kind cell `id`'s SQL suggests. */
  async function createInputFor(name: string, id: string) {
    const sql = cells.find((c) => c.id === id)?.source ?? '';
    showSide('inputs');
    await tick();
    inputsPanel?.create({ name, type: guessKind(sql, name), before: id });
  }

  /** Makes an input from the panel's form: a cell after the focused one when it is to show, else at the top. */
  function createInput(draft: InputDraft) {
    const cell = newCell('input', draft.value);
    cell.name = draft.name;
    cell.input = draft.spec;
    const before = draft.before ? cells.findIndex((c) => c.id === draft.before) : -1;
    const at = cells.findIndex((c) => c.id === focused);
    const index = !draft.asCell ? 0 : before >= 0 ? before : at >= 0 ? at + 1 : 0;
    cells.splice(index, 0, cell);
    changedAt[cell.id] = ++clock;
    changed();
    if (draft.asCell) document.querySelector(`[data-cell="${cell.id}"]`)?.scrollIntoView({ block: 'nearest' });
  }

  function editInput(id: string, draft: InputDraft) {
    const cell = cells.find((c) => c.id === id);
    if (!cell) return;
    cell.name = draft.name;
    cell.input = draft.spec;
    changed();
    if (draft.value !== cell.source) inputChanged(id, draft.value);
  }

  function placeInput(id: string, panel: boolean) {
    const cell = cells.find((c) => c.id === id);
    if (!cell) return;
    const { panel: _, ...rest } = cleanInput(cell.input);
    cell.input = panel ? { ...rest, panel: true } : rest;
    changed();
    if (panel) showSide('inputs');
    else gotoCell(id);
  }

  async function gotoCell(id: string) {
    await tick();
    document.querySelector(`[data-cell="${id}"]`)?.scrollIntoView({ block: 'center' });
    focusCell(id);
  }

  // a notebook opened with inputs shown in the panel alone opens the panel on them, as they show nowhere else
  $effect(() => {
    void generation;
    untrack(() => {
      if (loaded && !narrow && cells.some(inPanelOnly)) {
        sideTab = 'inputs';
        if (layout === 'sidebar') {
          pane = 'data';
          sidebarOpen = true;
        } else if (docked) dataOpen = true;
      }
    });
  });

  /** Runs every cell that reads an input, and the cells that read theirs, in order. */
  function runInputUsers() {
    const ids = new Set(cells.filter((c) => c.kind === 'input').flatMap((c) => usersOf(cells, c.id)));
    runList(runOrder(cells, ids));
  }

  /** Runs the cells that read cell `id`'s name, and those that read theirs, each after the cells it reads; with `self`,
   * cell `id` first. */
  function runReaders(id: string, self = false) {
    runList(runOrder(cells, self ? [id, ...readersOf(cells, id)] : readersOf(cells, id)));
  }

  /** Runs the cell named `name`, then cell `id`, which reads it. */
  function runNamedThen(name: string, id: string) {
    const named = cells.find((c) => c.name?.toLowerCase() === name.toLowerCase());
    const then = cells.find((c) => c.id === id);
    if (named && then) runList([named, then]);
  }

  /** Runs `queue` in turn, as Run all does: stops at the first that fails, and says where. */
  // cells asked to run while a list runs (an input changed during Run all): they run after it, in notebook order
  let waiting: string[] = [];
  async function runList(queue: NotebookCell[]) {
    if (runAll) {
      for (const c of queue) if (!waiting.includes(c.id) && !runQueue.slice(runAll.at).includes(c.id)) waiting.push(c.id);
      return;
    }
    const gen = generation;
    let failed = false;
    runQueue = queue.map((c) => c.id);
    stopAll = false;
    for (let i = 0; i < queue.length && !stopAll && gen === generation; i++) {
      runAll = { at: i + 1, total: queue.length };
      const ok = await refs[queue[i].id]?.run?.();
      if (!ok && !stopAll && gen === generation) {
        const at = cells.findIndex((c) => c.id === queue[i].id);
        const why = refs[queue[i].id]?.problem?.();
        showToast(`Run all stopped at cell ${at + 1}${why ? ` (${why})` : ''}.`);
        focusCell(queue[i].id, 'start');
        failed = true;
        break;
      }
    }
    runAll = null;
    runQueue = [];
    const next = new Set(waiting);
    waiting = [];
    if (next.size && !failed && !stopAll && gen === generation) await runList(runOrder(cells, next));
  }

  function stopRunning() {
    stopAll = true;
    for (const id of runQueue) refs[id]?.stop?.();
  }

  /** A new SQL cell with `sql`, after the focused cell. */
  function insertCell(sql: string) {
    afterChoice();
    const index = focused ? cells.findIndex((c) => c.id === focused) : cells.length - 1;
    addCell(index + 1, 'sql', sql);
  }

  /** Query on a table: a cell that selects from it, added and run. */
  async function queryTable(sql: string) {
    afterChoice();
    const index = focused ? cells.findIndex((c) => c.id === focused) : cells.length - 1;
    const cell = addCell(index + 1, 'sql', sql);
    await tick();
    refs[cell.id]?.run?.();
  }

  // The command palette, Ctrl/⌘+K: the page's actions, the notebooks, the outline
  let paletteOpen = $state(false);
  function commandList(): Command[] {
    const here = focused ? cells.find((c) => c.id === focused) : undefined;
    const after = () => (focused ? cells.findIndex((c) => c.id === focused) + 1 : cells.length);
    const list: Command[] = [
      { id: 'run-all', label: 'Run all cells', group: 'Notebook', keys: 'Ctrl/⌘+Shift+Enter', run: () => runCells(0) },
      { id: 'restart', label: 'Restart the session, or restart and run all…', group: 'Notebook', run: restartDialog },
      ...(transaction && !transaction.aborted ? [{ id: 'commit', label: 'Commit the open transaction', group: 'Notebook', run: () => endTransaction('COMMIT') }] : []),
      ...(transaction ? [{ id: 'rollback', label: 'Roll back the open transaction', group: 'Notebook', run: () => endTransaction('ROLLBACK') }] : []),
      { id: 'save', label: 'Save', group: 'Notebook', keys: 'Ctrl/⌘+S', run: () => save() },
      { id: 'find', label: 'Find and replace', group: 'Notebook', keys: 'Ctrl/⌘+Shift+F', run: openFind },
      { id: 'new', label: 'New notebook…', group: 'Notebook', run: () => nameDialog('new') },
      { id: 'export', label: 'Export as a report (HTML or Markdown)…', group: 'Notebook', run: exportDialog },
      { id: 'save-as', label: 'Save as…', group: 'Notebook', run: () => nameDialog('save-as') },
      ...(path ? [{ id: 'rename', label: 'Rename…', group: 'Notebook', run: () => nameDialog('rename') }] : []),
      ...(path ? [{ id: 'history', label: 'History: earlier versions…', group: 'Notebook', run: showHistory }] : []),
      { id: 'trash', label: 'Trash: deleted notebooks…', group: 'Notebook', run: () => (dialog = { kind: 'trash' }) },
      ...(path ? [{ id: 'schedule', label: 'Schedule runs…', group: 'Notebook', run: scheduleDialog }] : []),
      ...(path ? [{ id: 'keep-results', label: keepResults ? 'Stop saving results in the file' : 'Save results in the file', group: 'Notebook', run: toggleResults }] : []),
      { id: 'add-sql', label: 'Add a SQL cell', group: 'Cells', run: () => addCell(after(), 'sql') },
      { id: 'add-md', label: 'Add a Markdown cell', group: 'Cells', run: () => addCell(after(), 'markdown') },
      { id: 'add-input', label: 'Add an input cell ($name)', group: 'Cells', run: () => addCell(after(), 'input') },
      { id: 'add-run', label: 'Add a cell that runs another notebook', group: 'Cells', run: () => addCell(after(), 'run') },
      ...(staleCells.length
        ? [{ id: 'run-stale', label: staleCells.length === 1 ? 'Run the cell that is out of date' : `Run the ${staleCells.length} cells that are out of date`, group: 'Cells', run: () => runList(runOrder(cells, staleCells.map((c) => c.id))) }]
        : []),
      ...(cells.some((c) => c.kind === 'input')
        ? [{ id: 'run-inputs', label: 'Run the cells that read inputs', group: 'Cells', run: runInputUsers }]
        : []),
      ...(here?.kind === 'sql'
        ? [
            { id: 'run-cell', label: 'Run this cell', group: 'Cells', keys: 'Ctrl/⌘+Enter', run: () => refs[here.id]?.run?.() },
            { id: 'format', label: 'Format SQL of this cell', group: 'Cells', keys: 'Shift+Alt+F', run: () => refs[here.id]?.format?.() },
            { id: 'run-above', label: 'Run the cells above this one', group: 'Cells', run: () => runCells(0, cells.findIndex((c) => c.id === here.id)) },
            { id: 'run-below', label: 'Run this cell and those below', group: 'Cells', run: () => runCells(cells.findIndex((c) => c.id === here.id)) },
          ]
        : []),
      ...(here?.kind === 'sql' && here.name && readersOf(cells, here.id).length
        ? [{ id: 'run-readers', label: `Run this cell and the cells that read ${here.name}`, group: 'Cells', run: () => runReaders(here.id, true) }]
        : []),
      ...(conn.kind === 'ready' && conn.info.can_stop && online
        ? [{ id: 'stop-server', label: 'Stop the notebook server…', group: 'Notebook', run: stopDialog }]
        : []),
      { id: 'sidebar', label: sidebarOpen ? 'Hide the sidebar' : 'Show the sidebar', group: 'View', run: toggleSidebar },
      { id: 'tables', label: dataShown ? 'Hide the tables' : 'Show the tables', group: 'View', run: toggleData },
      ...layouts.map((l) => ({ id: `layout-${l}`, label: `Layout: ${layoutName[l]}`, group: 'View', run: () => pickLayout(l) })),
      ...themes.map((t) => ({ id: `theme-${t}`, label: `Theme: ${themeName[t]}`, group: 'View', run: () => pickTheme(t) })),
      ...palettes.map((c) => ({ id: `palette-${c}`, label: `Colour: ${paletteName[c]}`, group: 'View', run: () => pickPalette(c) })),
      { id: 'keys', label: 'Keyboard shortcuts', group: 'View', keys: '?', run: () => (dialog = { kind: 'keys' }) },
      ...outline.map((o, i) => ({ id: `go-${i}`, label: o.named ? `as ${o.text}` : o.text, group: 'Go to', run: () => jumpTo(o.id) })),
      ...notebooks
        .filter((n) => n.path !== path)
        .map((n) => ({ id: `open-${n.path}`, label: n.path.replace(/\.pnb$/, ''), group: 'Open', run: () => open(n.path) })),
      ...(path ? [{ id: 'open-untitled', label: 'Untitled', group: 'Open', run: goUntitled }] : []),
    ];
    return list;
  }

  // Find and replace in the cells: a bar at the top of the cells, Ctrl/⌘+Shift+F
  let findOpen = $state(false);
  let findInitial = $state('');
  let findBar = $state<{ focus: () => Promise<void> }>();
  async function openFind() {
    menuOpen = false;
    const picked = window.getSelection()?.toString() ?? '';
    if (!findOpen) findInitial = picked.includes('\n') ? '' : picked.slice(0, 200);
    findOpen = true;
    await tick();
    findBar?.focus();
  }

  // The outline in the sidebar, and the cell of it in view as the cells scroll
  const outline = $derived(outlineOf(cells));
  let inView = $state<string | null>(null);
  let cellsPane = $state<HTMLElement>();
  let viewFrame = 0;
  function followScroll() {
    cancelAnimationFrame(viewFrame);
    viewFrame = requestAnimationFrame(() => {
      if (!cellsPane || !outline.length) return (inView = null);
      const top = cellsPane.getBoundingClientRect().top + 80;
      let seen: string | null = outline[0].id;
      for (const item of outline) {
        const section = cellsPane.querySelector(`[data-cell="${item.id}"]`);
        if (section && section.getBoundingClientRect().top <= top) seen = item.id;
      }
      inView = seen;
    });
  }
  $effect(() => {
    void outline;
    followScroll();
  });
  async function jumpTo(id: string) {
    if (narrow) sidebarOpen = false;
    document.querySelector(`[data-cell="${id}"]`)?.scrollIntoView({ block: 'start' });
    await tick();
    refs[id]?.focus('start');
    inView = id;
  }

  // A data file dragged over the page: dropped, it is copied into the notebook folder and a cell after the one you are
  // in reads it. The browser gives the file's bytes, not where it is on disk.
  let dropping = $state(false);
  let dragDepth = 0;
  const carriesFiles = (e: DragEvent) => !!e.dataTransfer?.types.includes('Files');
  function dragEnter(e: DragEvent) {
    if (!carriesFiles(e)) return;
    dragDepth++;
    dropping = true;
  }
  function dragOver(e: DragEvent) {
    if (!carriesFiles(e)) return;
    e.preventDefault();
    e.stopPropagation();
    if (e.dataTransfer) e.dataTransfer.dropEffect = conn.kind === 'ready' ? 'copy' : 'none';
  }
  function dragLeave(e: DragEvent) {
    if (!carriesFiles(e)) return;
    dragDepth = Math.max(0, dragDepth - 1);
    if (!dragDepth) dropping = false;
  }
  async function dropFiles(e: DragEvent) {
    if (!carriesFiles(e)) return;
    e.preventDefault();
    e.stopPropagation();
    dragDepth = 0;
    dropping = false;
    if (conn.kind !== 'ready') return;
    const files = [...(e.dataTransfer?.files ?? [])];
    const extension = (f: File) => f.name.slice(f.name.lastIndexOf('.') + 1).toLowerCase();
    const taken = files.filter((f) => f.name.includes('.') && DATA_FILES.includes(extension(f)));
    const left = files.length - taken.length;
    if (!taken.length) {
      showToast(`Drop a CSV, TSV, Parquet or JSON file to query it${left ? '; that is not one' : ''}.`);
      return;
    }
    for (const file of taken) {
      showToast(`Copying ${file.name} into the notebook folder…`);
      try {
        const name = await addFile(file);
        showToast(name === file.name ? `${name} is in the notebook folder.` : `Kept as ${name}: another ${file.name} is in the notebook folder.`);
        await queryTable(`SELECT * FROM '${name}' LIMIT 100`);
      } catch (err) {
        showToast(`Can't take ${file.name}: ${(err as Error).message}`);
        return;
      }
    }
    if (left) showToast(`${left} ${left === 1 ? 'file was' : 'files were'} left out: only CSV, TSV, Parquet and JSON files are queried.`);
  }

  /** A name from the schema tree goes into the SQL cell being edited, or into a new one. */
  function insertName(text: string) {
    const cell = focused ? cells.find((c) => c.id === focused) : undefined;
    const insert = cell?.kind === 'sql' ? refs[cell.id]?.insert : undefined;
    if (insert) {
      afterChoice();
      insert(text);
    } else insertCell(text);
  }

  function showToast(message: string, undo?: () => void) {
    clearTimeout(toastTimer);
    toast = { message, undo };
    toastTimer = setTimeout(() => (toast = null), undo ? 8000 : 6000);
  }

  function toggleSidebar() {
    sidebarOpen = !sidebarOpen;
    if (!narrow) store.set('pintaildb-notebook-sidebar', sidebarOpen);
    // one drawer at a time
    if (sidebarOpen && narrow && !docked) dataOpen = false;
  }

  const dataShown = $derived(layout === 'right' ? dataOpen : sidebarOpen && pane === 'data');
  function toggleData() {
    if (layout === 'right') {
      dataOpen = !dataOpen;
      if (docked) store.set(DATA, dataOpen);
      if (dataOpen && narrow) sidebarOpen = false;
      return;
    }
    if (dataShown) return pickPane('files');
    pickPane('data');
    sidebarOpen = true;
  }

  function skipToCells(e: MouseEvent) {
    e.preventDefault();
    const first = cells[0];
    if (first) refs[first.id]?.focus('start');
  }

  // a dialog takes the focus while it is open (its first field or button), keeps it, and gives it back after
  let returnFocus: HTMLElement | null = null;
  let hadDialog = false;
  $effect(() => {
    const isOpen = !!dialog;
    if (isOpen && !hadDialog) {
      returnFocus = document.activeElement instanceof HTMLElement ? document.activeElement : null;
      tick().then(() => {
        const first = dialogEl?.querySelector<HTMLElement>('input, .pri, button');
        first?.focus();
        // a name to change is selected, so typing replaces it
        if (first instanceof HTMLInputElement) first.select();
      });
    } else if (!isOpen && hadDialog) {
      const back = returnFocus;
      returnFocus = null;
      tick().then(() => back?.isConnected && back.focus());
    }
    hadDialog = isOpen;
  });

  function trapFocus(e: KeyboardEvent) {
    if (e.key !== 'Tab' || !dialogEl) return;
    const items = [...dialogEl.querySelectorAll<HTMLElement>('button:not(:disabled), input')];
    if (!items.length) return;
    const first = items[0];
    const last = items[items.length - 1];
    if (e.shiftKey && document.activeElement === first) {
      e.preventDefault();
      last.focus();
    } else if (!e.shiftKey && document.activeElement === last) {
      e.preventDefault();
      first.focus();
    }
  }

  function pickPalette(palette: Palette) {
    choosePalette(palette);
    menuOpen = false;
  }
  const themes: ThemeChoice[] = ['system', 'light', 'dark'];
  const themeName = { system: 'System', light: 'Light', dark: 'Dark' };
  function pickTheme(choice: ThemeChoice) {
    chooseTheme(choice);
    menuOpen = false;
  }

  const nextCount = () => ++counter;
  const fileName = (p: string) => p.split(/[\\/]/).pop() ?? p;
  const online = $derived(conn.kind === 'ready' && connection.online && !connection.refused && !connection.stopped);
  const inMemory = $derived(conn.kind === 'ready' && (conn.info.database === ':memory:' || conn.info.database.startsWith('in memory')));
  const deletedOnDisk = $derived(saveState === 'conflict' && conflictVersion === null);
  const saveLabel = $derived(
    !path
      ? 'Not saved to a file'
      : deletedOnDisk
        ? 'Deleted on disk'
        : { saved: 'Saved', unsaved: 'Edited', saving: 'Saving…', error: 'Not saved', conflict: 'Changed on disk' }[saveState],
  );
  const shortcuts = [
    ['Shift+Enter', 'Run the cell and go to the next (adds one at the end)'],
    ['Ctrl/⌘+Enter', 'Run the cell and stay'],
    ['Alt+Enter', 'Run the cell and add one below'],
    ['Ctrl/⌘+Shift+Enter', 'Run all cells'],
    ['Ctrl/⌘+S', 'Save'],
    ['Ctrl/⌘+K', 'Commands: run any action, open a notebook, go to a heading'],
    ['Ctrl/⌘+Shift+F', 'Find and replace in every cell'],
    ['Shift+Alt+F (in a SQL cell)', 'Format its SQL'],
    ['↑ / ↓ at the first or last line', 'Go to the cell above or below'],
    ['Ctrl/⌘+Z (outside a cell)', 'Undo deleting a cell'],
    ['Escape', 'Show a Markdown cell you are editing'],
    ['Enter (on a Markdown cell)', 'Edit it'],
    ['?', 'These shortcuts'],
  ];
</script>

{#snippet notebooksSide(part: 'all' | 'files' | 'connections')}
  {#if conn.kind === 'ready'}
      <Sidebar
        {part}
        dir={conn.info.notebook_dir}
        {notebooks}
        current={path}
        untitled={path === null || scratchKept}
        onuntitled={goUntitled}
        onopen={(p) => (afterChoice(), open(p))}
        onnew={() => (afterChoice(), nameDialog('new'))}
        onrefresh={refreshList}
        ontrash={() => (afterChoice(), (dialog = { kind: 'trash' }))}
        {outline}
        {inView}
        onjump={jumpTo}
        connections={usedConnections}
        canUse={path !== null}
        withConnections={!conn.info.shared}
        onconnections={(names) => {
          usedConnections = names;
          changed();
        }}
      />
  {/if}
{/snippet}

{#snippet dataTabs()}
          <div class="side-tabs">
            <div class="tablist" role="tablist" aria-label="Data">
            <button type="button" role="tab" id="side-tab-inputs" aria-selected={sideTab === 'inputs'} aria-controls="side-inputs" onclick={() => showSide('inputs')}
              >Inputs{#if panelInputs.length}<span class="count">{panelInputs.length}</span>{/if}</button>
            <button type="button" role="tab" id="side-tab-tables" aria-selected={sideTab === 'tables'} aria-controls="side-tables-panel" onclick={() => showSide('tables')}>Tables</button>
            </div>
            {#if layout === 'right'}
              <button class="side-close" type="button" onclick={toggleData} aria-label="Hide the panel" title="Hide the panel">✕</button>
            {/if}
          </div>
          {#if sideTab === 'inputs'}
            <div id="side-inputs" role="tabpanel" aria-labelledby="side-tab-inputs">
              <InputsPanel
                bind:this={inputsPanel}
                inputs={panelInputs}
                {runOnChange}
                onrunonchange={(run) => {
                  runOnChange = run;
                  store.set(RUN_ON_CHANGE, run);
                }}
                nameTaken={(n, except) => cells.some((c) => c.id !== except && c.name?.toLowerCase() === n.toLowerCase())}
                oncommit={inputChanged}
                onspec={(id, spec) => {
                  const cell = cells.find((c) => c.id === id);
                  if (cell) {
                    cell.input = spec;
                    changed();
                  }
                }}
                oncreate={createInput}
                onedit={editInput}
                ondelete={(id) => {
                  hoveredInput = null;
                  removeCell(id);
                }}
                onplace={placeInput}
                ongoto={gotoCell}
                onhover={(id) => (hoveredInput = id)} />
            </div>
          {:else}
            <div id="side-tables-panel" role="tabpanel" aria-labelledby="side-tab-tables">
              <SchemaTree oninsert={insertName} onquery={queryTable} />
            </div>
          {/if}
{/snippet}

<div
  class="app"
  class:narrow
  style:grid-template-columns="{sidebarOpen && !narrow && conn.kind === 'ready' ? '264px ' : ''}minmax(0, 1fr){layout === 'right' && dataOpen && docked && conn.kind === 'ready' ? ' 300px' : ''}">
  <a class="skip" href="#cells" onclick={skipToCells}>Skip to the cells</a>
  <header class="bar">
    <button class="icon" type="button" onclick={toggleSidebar} aria-label="Show or hide the sidebar" aria-expanded={sidebarOpen}>☰</button>
    {#if titleName !== null}
      <form class="title-edit" onsubmit={commitTitle}>
        <span class="named">
          <input
            bind:this={titleInput}
            bind:value={titleName}
            aria-label={path ? 'Rename the notebook' : 'Save the notebook as'}
            aria-invalid={!!titleError}
            aria-describedby={titleError ? 'title-error' : undefined}
            onkeydown={(e) => {
              if (e.key === 'Escape') {
                e.preventDefault();
                e.stopPropagation();
                leaveTitle();
              }
            }}
            onblur={leaveTitle}
            spellcheck="false"
            autocomplete="off" /><span class="ext">.pnb</span>
        </span>
        {#if titleError}<p class="title-error" id="title-error" role="alert">{titleError}</p>{/if}
      </form>
    {:else}
      <button class="title" type="button" onclick={editTitle} disabled={!loaded} title={path ? `${path}: click to rename` : 'Untitled: click to save it to a file'}>{path ?? 'Untitled'}</button>
    {/if}
    {#if saveState === 'conflict' && path}
      <div class="menu-wrap disk">
        <button
          class="save warn disk-btn"
          type="button"
          onclick={() => (diskOpen ? (diskOpen = false) : showDisk())}
          aria-haspopup="true"
          aria-expanded={diskOpen}
          aria-controls={diskOpen ? 'disk-choices' : undefined}
          >{saveLabel}<svg viewBox="0 0 10 10" width="10" height="10" aria-hidden="true"><path d="M2 3.5 5 6.5 8 3.5" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" /></svg></button>
        {#if diskOpen}
          <div class="menu pop" id="disk-choices" role="group" aria-label={deletedOnDisk ? `${path} was deleted on disk` : `${path} changed on disk`}>
            {#if deletedOnDisk}
              <p><b>{path}</b> was deleted on disk. Your cells are kept in this browser.</p>
              <button type="button" onclick={keepMine}><b>Save it again</b></button>
              <button type="button" onclick={() => ((diskOpen = false), goUntitled())}><b>Close it</b></button>
            {:else}
              <p>
                <b>{path}</b> changed on disk since it was opened (in another editor, say). Your edits are kept in this browser.
                {#if diskDiff}
                  {#if diskDiff.mine || diskDiff.theirs}
                    {diskDiff.mine} {diskDiff.mine === 1 ? 'cell' : 'cells'} here {diskDiff.mine === 1 ? "isn't" : "aren't"} in the file; the file has {diskDiff.theirs} that {diskDiff.theirs === 1 ? "isn't" : "aren't"} here.
                  {:else}
                    The cells are the same in both.
                  {/if}
                {/if}
              </p>
              <button type="button" onclick={reload}><b>Reload it</b><span>the file's cells; your edits go</span></button>
              <button type="button" onclick={keepMine}><b>Keep mine</b><span>your cells replace the file's</span></button>
              <button type="button" onclick={() => ((diskOpen = false), nameDialog('save-as'))}><b>Save mine as…</b><span>a new file; this one stays as it is on disk</span></button>
            {/if}
          </div>
        {/if}
      </div>
    {:else}
      <span class="save" class:warn={saveState === 'error'} title={saveError}>{saveLabel}</span>
    {/if}
    {#if transaction && !runAll && online}
      <div class="menu-wrap transaction">
        <button
          class="save warn disk-btn"
          type="button"
          onclick={() => ((transactionOpen = !transactionOpen), (transactionError = ''))}
          aria-haspopup="true"
          aria-expanded={transactionOpen}
          aria-controls={transactionOpen ? 'transaction-choices' : undefined}
          ><span class="txn">{transaction.aborted ? 'Transaction failed' : 'Transaction open'}</span><svg viewBox="0 0 10 10" width="10" height="10" aria-hidden="true"><path d="M2 3.5 5 6.5 8 3.5" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" /></svg></button>
        {#if transactionOpen}
          <div class="menu pop" id="transaction-choices" role="group" aria-label={transaction.aborted ? 'A transaction failed' : 'A transaction is open'}>
            {#if transaction.aborted}
              <p>A statement failed in the transaction a cell began. No query runs until it is rolled back.</p>
            {:else if transaction.changed}
              <p>A cell began a transaction that changed the database. Only this session sees the changes, and they are lost unless it is committed.</p>
            {:else}
              <p>A cell began a transaction. It has changed nothing in the database so far.</p>
            {/if}
            {#if !transaction.aborted}
              <button type="button" onclick={() => endTransaction('COMMIT')} disabled={transactionBusy}><b>Commit</b><span>keep its changes</span></button>
            {/if}
            <button type="button" onclick={() => endTransaction('ROLLBACK')} disabled={transactionBusy}><b>Roll back</b><span>undo its changes</span></button>
            {#if transactionError}<p class="formerr" role="alert">{transactionError}</p>{/if}
          </div>
        {/if}
      </div>
    {/if}
    <span class="sp"></span>
    <button class="find-action wide" type="button" onclick={() => (paletteOpen = true)} disabled={!loaded}>
      <svg viewBox="0 0 16 16" width="15" height="15" aria-hidden="true"><circle cx="7" cy="7" r="4.5" fill="none" stroke="currentColor" stroke-width="1.5" /><path d="M10.5 10.5 14 14" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" /></svg>Find an action<kbd>Ctrl/⌘+K</kbd>
    </button>
    {#if runAll}
      <span class="progress">Running {runAll.at} of {runAll.total}</span>
      <button class="btn" type="button" onclick={stopRunning}>Stop</button>
    {:else}
      <button class="btn pri run-all" type="button" onclick={() => runCells(0)} disabled={!loaded} title="Ctrl/⌘+Shift+Enter"><svg viewBox="0 0 12 12" width="11" height="11" aria-hidden="true"><path d="M3 1.5v9l8-4.5z" fill="currentColor" /></svg>Run all</button>
    {/if}
    <!-- saving is automatic: Save shows when a save failed, and Save as… for a notebook not in a file yet -->
    {#if !path}
      <button class="btn" type="button" onclick={() => save()} disabled={!loaded}>Save as…</button>
    {:else if saveState === 'error'}
      <button class="btn" type="button" onclick={() => save()} disabled={!loaded} title="Ctrl/⌘+S">Save</button>
    {/if}
    {#if layout === 'right'}
    <button class="icon tables-toggle" class:on={dataOpen} type="button" onclick={toggleData} aria-label="Show or hide the inputs and tables" aria-expanded={dataOpen} title="Inputs, tables and columns"
      ><svg viewBox="0 0 16 16" width="16" height="16" aria-hidden="true"><rect x="1.75" y="2.75" width="12.5" height="10.5" rx="1.5" fill="none" stroke="currentColor" stroke-width="1.4" /><path d="M1.75 6.25h12.5M1.75 9.75h12.5M6 6.25v7" fill="none" stroke="currentColor" stroke-width="1.2" /></svg></button>
    {/if}
    <div class="menu-wrap notebook">
      <button
        class="icon"
        type="button"
        onclick={() => (menuOpen = !menuOpen)}
        aria-label="Notebook menu"
        aria-haspopup="menu"
        aria-expanded={menuOpen}
        disabled={!loaded}>⋯</button>
      {#if menuOpen}
        <div class="menu" role="menu">
          <button type="button" role="menuitem" onclick={() => nameDialog('save-as')}>Save as…</button>
          <button type="button" role="menuitem" onclick={exportDialog}>Export as a report…</button>
          {#if path}
            <button type="button" role="menuitemcheckbox" aria-checked={keepResults} onclick={toggleResults} title="Keep each cell's first rows (up to 1,000) in the notebook file, so it opens with them shown">
              <span class="tick" aria-hidden="true">{keepResults ? '✓' : ''}</span>Save results in the file
            </button>
            <button type="button" role="menuitem" onclick={scheduleDialog}>Schedule…{#if schedule}<span class="key">{schedule}</span>{/if}</button>
            <button type="button" role="menuitem" onclick={() => nameDialog('rename')}>Rename…</button>
            <button type="button" role="menuitem" onclick={showHistory}>History…</button>
            <button type="button" role="menuitem" onclick={() => ((menuOpen = false), (dialog = { kind: 'delete', error: '' }))}>Delete…</button>
          {/if}
          <hr />
          {#each themes as t (t)}
            <button type="button" role="menuitemradio" aria-checked={theme.choice === t} onclick={() => pickTheme(t)}>
              <span class="tick" aria-hidden="true">{theme.choice === t ? '✓' : ''}</span>Theme: {themeName[t]}
            </button>
          {/each}
          <hr />
          {#each palettes as c (c)}
            <button type="button" role="menuitemradio" aria-checked={theme.palette === c} onclick={() => pickPalette(c)}>
              <span class="tick" aria-hidden="true">{theme.palette === c ? '✓' : ''}</span>Colour: {paletteName[c]}
            </button>
          {/each}
          <hr />
          {#each layouts as l (l)}
            <button type="button" role="menuitemradio" aria-checked={layout === l} onclick={() => pickLayout(l)}>
              <span class="tick" aria-hidden="true">{layout === l ? '✓' : ''}</span>Layout: {layoutName[l]}
            </button>
          {/each}
          <hr />
          <button type="button" role="menuitem" onclick={() => ((menuOpen = false), (paletteOpen = true))}>Commands… <span class="key">Ctrl/⌘+K</span></button>
          <button type="button" role="menuitem" onclick={openFind}>Find and replace… <span class="key">Ctrl/⌘+Shift+F</span></button>
          <button type="button" role="menuitem" onclick={() => ((menuOpen = false), (dialog = { kind: 'keys' }))}>Keyboard shortcuts</button>
          <hr />
          <button type="button" role="menuitem" onclick={restartDialog}>Restart the session…</button>
          {#if conn.kind === 'ready' && conn.info.can_stop && online}
            <button type="button" role="menuitem" onclick={stopDialog}>Stop the notebook server…</button>
          {/if}
        </div>
      {/if}
    </div>
  </header>

  {#if sidebarOpen && conn.kind === 'ready'}
    {#if narrow}
      <div class="drawer-scrim" role="presentation" onclick={() => (sidebarOpen = false)}></div>
    {/if}
    <div class="left">
      {#if layout === 'right'}
        {@render notebooksSide('all')}
      {:else}
        <div class="switch" role="group" aria-label="Sidebar">
          <button type="button" aria-pressed={pane === 'files'} onclick={() => pickPane('files')}>Files</button>
          <button type="button" aria-pressed={pane === 'data'} onclick={() => pickPane('data')}>Data{#if panelInputs.length}<span class="count">{panelInputs.length}</span>{/if}</button>
        </div>
        {#if pane === 'files'}
          {@render notebooksSide('files')}
        {:else}
          <aside class="data" aria-label="Inputs and tables">{@render dataTabs()}</aside>
          {#if !conn.info.shared}{@render notebooksSide('connections')}{/if}
        {/if}
      {/if}
    </div>
  {/if}

  {#if paletteOpen}
    <CommandPalette commands={commandList()} onclose={() => (paletteOpen = false)} />
  {/if}
  {#if dropping}
    <div class="dropping" aria-hidden="true"><p>Drop a CSV, Parquet or JSON file to query it</p></div>
  {/if}
  <main class="cells" id="cells" tabindex="-1" bind:this={cellsPane} onscroll={followScroll}>
    {#if findOpen}
      <FindBar bind:this={findBar} {cells} cell={(id) => refs[id]} initial={findInitial} onclose={() => (findOpen = false)} />
    {/if}
    {#if connection.refused}
      <div class="banner warn" role="alert">
        <span>
          <b>{conn.kind === 'ready' ? 'pintaildb notebook started again, with a new link.' : 'This page needs the link printed in the terminal.'}</b>
          Paste the link it printed{path && saveState !== 'saved' ? '; your edits stay in this page until it is saved' : ''}.
        </span>
        <form class="link" onsubmit={connectWithLink}>
          <input bind:value={newLink} placeholder="http://127.0.0.1:…/?token=…" aria-label="The link printed in the terminal" autocomplete="off" spellcheck="false" />
          <button class="btn" type="submit">Connect</button>
        </form>
        {#if newLinkError}<p class="formerr">{newLinkError}</p>{/if}
      </div>
    {:else if connection.stopped}
      <div class="banner info" role="status">
        <span><b>The notebook server has stopped.</b> You can close this tab. To go on here, start the server again and press Reconnect.{path && saveState !== 'saved' ? ' Your latest edits are kept in this browser until they are saved.' : ''}</span>
        <button class="btn" type="button" onclick={reconnect}>Reconnect</button>
      </div>
    {:else if conn.kind === 'ready' && !connection.online}
      <div class="banner" role="alert">
        <span><b>The notebook server isn't answering.</b> {conn.info.stop_after ? `It stops by itself after ${conn.info.stop_after} with nobody using it; start it again to go on.` : 'Is it still running?'}{path && saveState !== 'saved' ? ' Your edits are kept in this browser until they are saved.' : ''}</span>
        <button class="btn" type="button" onclick={reconnect}>Retry</button>
      </div>
    {:else if saveState === 'error'}
      <div class="banner" role="alert">
        <span><b>{path}</b> isn't saved: {saveError.replace(/\.?$/, '.')} It is tried again in a moment.</span>
        <button class="btn" type="button" onclick={() => save()}>Save now</button>
      </div>
    {/if}
    {#if restorable}
      <div class="banner info">
        <span>Edits to <b>{path}</b> that never reached its file are kept in this browser.</span>
        <button class="btn" type="button" onclick={restore}>Restore them</button>
        <button class="btn" type="button" onclick={dropRestorable}>Discard them</button>
      </div>
    {/if}
    {#if otherDb && conn.kind === 'ready'}
      <div class="banner info">
        <span>This notebook was saved with <b>{otherDb}</b>; this session has <b>{conn.info.database}</b> open. Saving keeps <b>{fileName(otherDb)}</b> as its database.</span>
        <button class="btn" type="button" onclick={useThisDatabase}>Use this database</button>
      </div>
    {/if}
    {#if conn.kind === 'error' && !connection.refused}
      <div class="err"><b>Can't reach the notebook server.</b> {conn.message} <button class="btn" type="button" onclick={start}>Retry</button></div>
    {:else if loaded}
      {#key generation}
      {#each cells as cell, i (cell.id)}
        {#if !inPanelOnly(cell)}
        <div class="add" role="group" aria-label="Add a cell">
          <button type="button" onclick={() => addCell(i, 'sql')}>+ SQL</button>
          <button type="button" onclick={() => addCell(i, 'markdown')}>+ Markdown</button>
          <button type="button" onclick={() => addCell(i, 'input')}>+ Input</button>
          <button type="button" onclick={() => addCell(i, 'run')} title="A cell that runs another notebook's cells here">+ Run notebook</button>
        </div>
        <section data-cell={cell.id} class="cell" class:reads-hovered={hoveredReaders.has(cell.id)} class:on={focused === cell.id} class:md={cell.kind === 'markdown'} class:in={cell.kind === 'input'} class:running={runningCells[cell.id]} class:menu-open={cellMenu === cell.id} aria-label="Cell {shown[cell.id]}">
          {#if cell.kind === 'sql'}
            <SqlCell
              bind:this={refs[cell.id]}
              source={cell.source}
              notebook={path}
              autofocus={autofocusId === cell.id}
              {nextCount}
              onchange={(v) => ((cell.source = v), changed())}
              onran={(mode) => afterRun(cell.id, mode)}
              onfocus={() => (focused = cell.id)}
              onleave={(d) => focusNext(cell.id, d)}
              foldSource={!!cell.collapsed?.source}
              foldOutput={!!cell.collapsed?.output}
              onfold={(part, folded) => {
                cell.collapsed = { ...cell.collapsed, [part]: folded };
                changed();
              }}
              view={cell.view}
              onview={(v) => {
                cell.view = v;
                changed();
              }}
              name={cell.name}
              onname={(n) => {
                cell.name = n;
                changed();
              }}
              expect={cell.expect}
              onexpect={(e) => {
                cell.expect = e;
                changed();
              }}
              nameTaken={(n) => cells.some((c) => c.id !== cell.id && c.name?.toLowerCase() === n.toLowerCase())}
              readers={cell.name ? readersOf(cells, cell.id).length : 0}
              onrunreaders={() => runReaders(cell.id)}
              namedCell={(n) => cells.some((c) => c.id !== cell.id && c.kind === 'sql' && c.name?.toLowerCase() === n.toLowerCase())}
              onrunnamed={(n) => runNamedThen(n, cell.id)}
              onaddinput={(n) => createInputFor(n, cell.id)}
              stale={staleWhy(cell)}
              output={cell.output}
              onstart={() => (started[cell.id] = ++clock)}
              onresult={(r) => cellResult(cell.id, r)}
              onrunning={(r) => {
                runningCells[cell.id] = r;
                // a cell may have made or dropped tables: the tree and the completions follow
                if (!r) refreshCatalog();
              }}
            />
          {:else if cell.kind === 'input'}
            <InputCell
              bind:this={refs[cell.id]}
              name={cell.name}
              value={cell.source}
              spec={cleanInput(cell.input)}
              users={usersOf(cells, cell.id).length}
              autofocus={autofocusId === cell.id}
              nameFirst={nameFirst === cell.id}
              nameTaken={(n) => cells.some((c) => c.id !== cell.id && c.name?.toLowerCase() === n.toLowerCase())}
              onname={(n) => {
                cell.name = n;
                changed();
              }}
              onspec={(s) => {
                cell.input = s;
                changed();
              }}
              oncommit={(v) => inputChanged(cell.id, v)}
              onfocus={() => (focused = cell.id)}
              onleave={(d) => focusNext(cell.id, d)}
            />
          {:else if cell.kind === 'run'}
            <RunCell
              bind:this={refs[cell.id]}
              path={cell.source}
              args={cell.args ?? {}}
              notebooks={notebooks.map((n) => n.path)}
              current={path}
              autofocus={autofocusId === cell.id}
              onpath={(p) => {
                cell.source = p;
                changed();
              }}
              onargs={(a) => {
                cell.args = a;
                changed();
              }}
              onopen={(p) => open(p)}
              onfocus={() => (focused = cell.id)}
              onleave={(d) => focusNext(cell.id, d)}
              onrunning={(r) => {
                runningCells[cell.id] = r;
                if (!r) refreshCatalog();
              }}
            />
          {:else}
            <MarkdownCell
              bind:this={refs[cell.id]}
              source={cell.source}
              autofocus={autofocusId === cell.id}
              onchange={(v) => ((cell.source = v), changed())}
              onran={(mode) => afterRun(cell.id, mode)}
              onfocus={() => (focused = cell.id)}
              onleave={(d) => focusNext(cell.id, d)}
            />
          {/if}
          <!-- after the cell, so Tab reaches Run and the editor first; it is shown at the top right all the same -->
          <div class="tools" role="toolbar" aria-label="Cell {shown[cell.id]}">
            <button type="button" onclick={() => moveCell(cell.id, -1)} disabled={i === 0} aria-label="Move up" title="Move the cell up">↑</button>
            <button type="button" onclick={() => moveCell(cell.id, 1)} disabled={i === cells.length - 1} aria-label="Move down" title="Move the cell down">↓</button>
            {#if cell.kind === 'sql'}
              <button type="button" onclick={() => runCells(0, i)} disabled={i === 0 || !!runAll} title="Run the cells above this one, in order">Run above</button>
            {/if}
            <div class="more">
              <button
                type="button"
                id="more-{cell.id}"
                onclick={() => openCellMenu(cell.id)}
                aria-label="More for cell {shown[cell.id]}"
                aria-haspopup="menu"
                aria-expanded={cellMenu === cell.id}
                aria-controls={cellMenu === cell.id ? `menu-${cell.id}` : undefined}
                title="More: change kind, duplicate, clear output, delete">⋯</button>
              {#if cellMenu === cell.id}
                <div class="menu" role="menu" id="menu-{cell.id}" aria-label="Cell {shown[cell.id]}" tabindex="-1" onkeydown={cellMenuKeys}>
                  {#if cell.kind === 'sql' || cell.kind === 'markdown'}
                    <button type="button" role="menuitem" onclick={() => fromMenu(() => toggleKind(cell.id))}>Change to {cell.kind === 'sql' ? 'Markdown' : 'SQL'}</button>
                  {/if}
                  <button type="button" role="menuitem" onclick={() => fromMenu(() => duplicateCell(cell.id))}>Duplicate</button>
                  {#if cell.kind === 'sql'}
                    {#if cell.name && readersOf(cells, cell.id).length}
                      <button type="button" role="menuitem" disabled={!!runAll} onclick={() => fromMenu(() => runReaders(cell.id, true))}>Run this and the cells that read {cell.name}</button>
                    {/if}
                    <button type="button" role="menuitem" disabled={!!runAll} onclick={() => fromMenu(() => runCells(i))}>Run this and below</button>
                    <button type="button" role="menuitem" onclick={() => fromMenu(() => refs[cell.id]?.format?.())}>Format SQL <span class="key">Shift+Alt+F</span></button>
                    <button type="button" role="menuitem" disabled={!refs[cell.id]?.hasOutput?.()} onclick={() => fromMenu(() => refs[cell.id]?.clear?.())}>Clear output</button>
                  {:else if cell.kind === 'run'}
                    <button type="button" role="menuitem" disabled={!!runAll} onclick={() => fromMenu(() => runCells(i))}>Run this and below</button>
                    <button type="button" role="menuitem" disabled={!refs[cell.id]?.hasOutput?.()} onclick={() => fromMenu(() => refs[cell.id]?.clear?.())}>Clear output</button>
                  {/if}
                  {#if cell.kind === 'input' && cell.name && !cellName(cell.name)}
                    <button type="button" role="menuitem" onclick={() => fromMenu(() => placeInput(cell.id, true))}>Show in the Inputs panel only</button>
                  {/if}
                  <hr />
                  <button type="button" role="menuitem" class="danger" onclick={() => fromMenu(() => removeCell(cell.id))}>Delete <span class="key">undo: Ctrl/⌘+Z</span></button>
                </div>
              {/if}
            </div>
          </div>
        </section>
        {/if}
      {/each}
      {/key}
      <div class="add end">
        <button type="button" onclick={() => addCell(cells.length, 'sql')}>+ SQL</button>
        <button type="button" onclick={() => addCell(cells.length, 'markdown')}>+ Markdown</button>
        <button type="button" onclick={() => addCell(cells.length, 'input')}>+ Input</button>
        <button type="button" onclick={() => addCell(cells.length, 'run')} title="A cell that runs another notebook's cells here">+ Run notebook</button>
      </div>
    {/if}
  </main>

  {#if layout === 'right' && dataOpen && conn.kind === 'ready'}
    {#if !docked}
      <div class="drawer-scrim" role="presentation" onclick={() => (dataOpen = false)}></div>
    {/if}
    <aside class="data panel" class:drawer={!docked} aria-label="Inputs and tables">{@render dataTabs()}</aside>
  {/if}

  <footer class="status">
      {#if conn.kind === 'ready'}
        <span
          class="conn"
          class:ok={online}
          class:bad={!online && !connection.refused && !connection.stopped}
          class:warn={connection.refused}
          title={online ? conn.info.database : connection.refused ? 'The server started again: it needs the new link' : connection.stopped ? 'The notebook server was stopped from this page' : 'The notebook server is not answering'}
          ><span class="label">{online ? `${fileName(conn.info.database)}${conn.info.read_only ? ' · read-only' : ''}` : connection.refused ? 'needs the new link' : connection.stopped ? 'stopped' : 'not connected'}</span></span>
      {:else if conn.kind === 'error'}
        <span class="conn" class:bad={!connection.refused} class:warn={connection.refused}><span class="label">{connection.refused ? 'needs the link' : 'not connected'}</span></span>
      {:else}
        <span class="conn"><span class="label">connecting…</span></span>
      {/if}
    {#if conn.kind === 'ready'}
      {#if online}
        <span>{Object.values(runningCells).some(Boolean) ? 'Running' : 'Idle'}</span>
        <span>{transaction ? (transaction.aborted ? 'The transaction failed' : 'A transaction is open') : 'No open transaction'}</span>
      {/if}
      <span class="sp"></span>
      <span>PintailDB {conn.info.version}</span><span>Notebook {__NOTEBOOK_VERSION__}</span><span>{Object.keys(shown).length} {Object.keys(shown).length === 1 ? 'cell' : 'cells'}</span>
      {#if conn.info.shared}
        <span class="who">
          {conn.info.shared.user}
          {#if conn.info.shared.databases.length > 1}<a href="/choose">Change database</a>{/if}
          <form method="post" action="/logout"><button type="submit">Log out</button></form>
        </span>
      {/if}
    {:else}
      <span>&nbsp;</span>
    {/if}
    <div class="phone-bar">
      <button class="btn" type="button" onclick={() => addCell(cells.length, 'sql')} disabled={!loaded}>+ Cell</button>
      {#if runAll}
        <button class="btn" type="button" onclick={stopRunning}>Stop</button>
      {:else}
        <button class="btn pri" type="button" onclick={() => runCells(0)} disabled={!loaded}>Run all</button>
      {/if}
    </div>
  </footer>
</div>

{#if toast}
  <div class="toast" role="status">
    {toast.message}
    {#if toast.undo}
      <button type="button" onclick={() => toast?.undo?.()}>Undo</button>
    {/if}
  </div>
{/if}

{#if dialog}
  <div class="scrim" role="presentation" onclick={(e) => e.target === e.currentTarget && closeDialog()}>
    <!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
    <div class="dialog" class:wide-dialog={dialog.kind === 'history'} role="dialog" aria-modal="true" aria-labelledby="dialog-title" tabindex="-1" bind:this={dialogEl} onkeydown={trapFocus}>
      {#if dialog.kind === 'keys'}
        <h2 id="dialog-title">Keyboard shortcuts</h2>
        <table>
          <tbody>
            {#each shortcuts as [key, what]}
              <tr><td><kbd>{key}</kbd></td><td>{what}</td></tr>
            {/each}
          </tbody>
        </table>
        <div class="actions"><button class="btn" type="button" onclick={closeDialog}>Close</button></div>
      {:else if dialog.kind === 'leave'}
        <h2 id="dialog-title">{saveState === 'conflict' ? `${path} changed on disk` : `${path} isn't saved`}</h2>
        <p>
          {saveState === 'conflict'
            ? 'Your edits would be lost. Keep mine writes them over the file; Discard leaves the file as it is on disk.'
            : `Saving it failed${saveError ? `: ${saveError}` : '.'} Try again, or discard your edits.`}
        </p>
        {#if dialog.error}<p class="formerr">{dialog.error}</p>{/if}
        <div class="actions">
          <button class="btn" type="button" onclick={closeDialog}>Cancel</button>
          <button class="btn" type="button" onclick={() => answerLeave('discard')}>Discard</button>
          <button class="btn pri" type="button" onclick={() => answerLeave('keep')}>{saveState === 'conflict' ? 'Keep mine' : 'Try again'}</button>
        </div>
      {:else if dialog.kind === 'restart'}
        <h2 id="dialog-title">Restart the session?</h2>
        <p>
          What the cells set up is gone: settings, temporary tables, named cells until they run again, and changes not
          committed yet{Object.values(runningCells).some(Boolean) ? '. The query running here ends' : ''}. The tables in the
          database stay, and so do your cells.
        </p>
        {#if transaction?.changed && !transaction.aborted}<p><b>A transaction is open, and its changes are lost.</b> To keep them, cancel and commit it first.</p>{/if}
        <p>Your other notebooks and tabs on this server use the same session, so it restarts for them too.</p>
        {#if dialog.error}<p class="formerr" role="alert">{dialog.error}</p>{/if}
        <div class="actions">
          <button class="btn" type="button" onclick={closeDialog}>Cancel</button>
          <button class="btn" type="button" onclick={() => restartNow(false)} disabled={dialog.busy}>Restart</button>
          <button class="btn pri" type="button" onclick={() => restartNow(true)} disabled={dialog.busy}>{dialog.busy ? 'Restarting…' : 'Restart and run all'}</button>
        </div>
      {:else if dialog.kind === 'stop'}
        <h2 id="dialog-title">Stop the notebook server?</h2>
        <p>
          It stops for every page and everyone using it, not only this tab{Object.values(runningCells).some(Boolean) ? ', and the query running here ends' : ''}.
          To use the notebook again, you start the server again.
        </p>
        {#if inMemory}<p>The database is in memory: the tables made in it are lost when it closes.</p>{/if}
        {#if transaction?.changed && !transaction.aborted}<p><b>A transaction is open, and its changes are lost.</b> To keep them, cancel and commit it first.</p>{/if}
        {#if dialog.error}<p class="formerr">{dialog.error}</p>{/if}
        <div class="actions">
          <button class="btn" type="button" onclick={closeDialog}>Cancel</button>
          <button class="btn pri danger" type="button" onclick={stopNow} disabled={dialog.busy}>{dialog.busy ? 'Stopping…' : 'Stop the server'}</button>
        </div>
      {:else if dialog.kind === 'export'}
        {@const d = dialog}
        <h2 id="dialog-title">Export as a report</h2>
        <form class="export" onsubmit={(e) => (e.preventDefault(), exportReport())}>
          <fieldset>
            <legend>Format</legend>
            <label class="choice"><input type="radio" name="report-format" value="html" bind:group={d.format} /> HTML: one file that opens offline, with charts</label>
            <label class="choice"><input type="radio" name="report-format" value="md" bind:group={d.format} /> Markdown: results as tables, no charts</label>
          </fieldset>
          <label class="choice"><input type="checkbox" bind:checked={d.code} /> The SQL of each cell</label>
          <label class="choice"><input type="checkbox" bind:checked={d.runFirst} /> Run all cells first</label>
          <label class="choice rows">
            Rows of each result, at most
            <select bind:value={d.rows}>
              {#each [10, 50, 200, 1000] as n (n)}<option value={n}>{n}</option>{/each}
            </select>
          </label>
          <p class="hint">The report has what the cells show: a cell not run says so, a chart shows when its Chart tab is open.</p>
          {#if d.error}<p class="formerr">{d.error}</p>{/if}
          <div class="actions">
            <button class="btn" type="button" onclick={closeDialog}>Cancel</button>
            <button class="btn pri" type="submit" disabled={d.busy}>{d.busy ? (d.runFirst ? 'Running…' : 'Exporting…') : 'Export'}</button>
          </div>
        </form>
      {:else if dialog.kind === 'schedule'}
        {@const d = dialog}
        <h2 id="dialog-title">Schedule {path}</h2>
        <form class="schedule" onsubmit={(e) => (e.preventDefault(), setSchedule(d.line))}>
          <label for="schedule-line">When to run it: minute, hour, day of the month, month, day of the week, in UTC</label>
          <input id="schedule-line" bind:value={d.line} placeholder="0 6 * * 1-5" autocomplete="off" spellcheck="false" />
          <p class="hint">
            <code>0 6 * * 1-5</code> is 06:00 UTC on weekdays, <code>*/15 * * * *</code> every quarter hour; <code>@daily</code>
            and <code>@hourly</code> work too. <code>pintaildb notebook schedule</code> run on the notebook folder runs it then,
            keeps a history of its runs, and can call a webhook when one fails.
          </p>
          {#if d.error}<p class="formerr">{d.error}</p>{/if}
          <div class="actions">
            {#if schedule}<button class="btn" type="button" onclick={() => setSchedule(null)}>Remove the schedule</button>{/if}
            <button class="btn" type="button" onclick={closeDialog}>Cancel</button>
            <button class="btn pri" type="submit">Schedule</button>
          </div>
        </form>
      {:else if dialog.kind === 'history'}
        <History path={dialog.path} onrestore={restoreTo} onclose={closeDialog} />
      {:else if dialog.kind === 'trash'}
        <Trash onrestore={restoreDeleted} onclose={closeDialog} />
      {:else if dialog.kind === 'delete'}
        <h2 id="dialog-title">Delete {path}?</h2>
        <p>It moves to the trash, with its earlier versions. You can restore it from there.</p>
        {#if dialog.error}<p class="formerr">{dialog.error}</p>{/if}
        <div class="actions">
          <button class="btn" type="button" onclick={closeDialog}>Cancel</button>
          <button class="btn pri danger" type="button" onclick={deleteOpen}>Delete</button>
        </div>
      {:else}
        {@const d = dialog}
        <h2 id="dialog-title">{{ new: 'New notebook', 'save-as': 'Save notebook as', rename: 'Rename notebook' }[d.kind]}</h2>
        <form onsubmit={(e) => (e.preventDefault(), d.kind === 'rename' ? renameTo(d.name) : createAt(d.name, d.kind))}>
          <label for="notebook-name">Name, in {conn.kind === 'ready' ? conn.info.notebook_dir : 'the notebook folder'}</label>
          <div class="named">
            <input id="notebook-name" bind:value={d.name} placeholder="checks, or reports/q1" autocomplete="off" spellcheck="false" />
            <span class="ext" aria-hidden="true">.pnb</span>
          </div>
          {#if d.kind === 'save-as' && d.inputs?.length}
            <fieldset class="copy-inputs">
              <legend>Inputs in the copy</legend>
              {#each d.inputs as input (input.id)}
                <label class="copy-input">
                  <span>${input.name}</span>
                  {#if input.type === 'boolean'}
                    <select bind:value={input.value}><option value="true">true</option><option value="false">false</option></select>
                  {:else}
                    <input type={input.type === 'date' ? 'date' : 'text'} bind:value={input.value} autocomplete="off" spellcheck="false" />
                  {/if}
                </label>
              {/each}
            </fieldset>
          {/if}
          {#if d.error}<p class="formerr">{d.error}</p>{/if}
          <div class="actions">
            <button class="btn" type="button" onclick={closeDialog}>Cancel</button>
            <button class="btn pri" type="submit">{{ new: 'Create', 'save-as': 'Save', rename: 'Rename' }[d.kind]}</button>
          </div>
        </form>
      {/if}
    </div>
  </div>
{/if}

<style>
  .app { display: grid; grid-template-rows: auto 1fr auto; height: 100%; }
  /* the sidebar: the Files and Data panes under one switch */
  .left { border-right: 1px solid var(--line); background: var(--panel); overflow-y: auto; min-width: 0; font-size: 14px; }
  .left > :global(.side) { border-right: 0; overflow: visible; }
  .switch { position: sticky; top: 0; z-index: 6; display: flex; gap: 2px; margin: 0; padding: 10px 12px 4px; background: var(--panel); }
  .switch button { flex: 1; border: 1px solid transparent; border-radius: 8px; background: var(--active); color: var(--mute); font: 500 13px Inter, system-ui, sans-serif; padding: 5px 0; cursor: pointer; display: inline-flex; justify-content: center; gap: 6px; }
  .switch button[aria-pressed='true'] { background: var(--bg); border-color: var(--line); color: var(--ink); font-weight: 600; }
  .switch button:focus-visible { outline: 2px solid var(--acc); outline-offset: 1px; }
  .switch .count { font-size: 11.5px; color: var(--mute); }
  .data { padding: 4px 12px 8px; min-width: 0; }
  /* the data on the right: the third column, or a drawer from the right */
  .data.panel { border-left: 1px solid var(--line); background: var(--panel); padding: 0 12px 14px; overflow-y: auto; font-size: 14px; }
  .data.panel .side-tabs { position: sticky; top: 0; z-index: 5; align-items: center; padding-top: 6px; background: var(--panel); }
  .data.drawer { position: fixed; top: 51px; bottom: 0; right: 0; width: min(340px, 90vw); z-index: 10; box-shadow: -8px 0 24px rgb(0 0 0 / 0.12); }
  .side-close { margin-left: auto; border: 1px solid transparent; background: none; color: var(--mute); border-radius: 6px; padding: 2px 7px; cursor: pointer; }
  .side-close:hover { border-color: var(--line); color: var(--ink); }
  .side-close:focus-visible { outline: 2px solid var(--acc); outline-offset: -2px; }
  .tables-toggle.on { color: var(--acc); }
  .side-tabs { display: flex; gap: 2px; margin: 0 -12px 12px; padding: 0 8px; border-bottom: 1px solid var(--line); }
  .side-tabs [role='tab'] { font: 600 13px Inter, system-ui, sans-serif; border: 0; border-bottom: 2px solid transparent; background: none; color: var(--mute); padding: 8px 10px; cursor: pointer; display: inline-flex; align-items: center; gap: 6px; }
  .side-tabs [role='tab'][aria-selected='true'] { color: var(--ink); border-bottom-color: var(--acc); }
  .side-tabs [role='tab']:focus-visible { outline: 2px solid var(--acc); outline-offset: -2px; }
  .side-tabs .tablist { display: flex; gap: 2px; }
  .side-tabs .count { font-weight: 500; font-size: 11.5px; color: var(--mute); }
  .cell.reads-hovered { outline: 2px solid var(--acc); outline-offset: 2px; }
  .skip { position: absolute; left: 8px; top: -60px; z-index: 40; background: var(--ink); color: var(--bg); padding: 8px 12px; border-radius: 8px; }
  .skip:focus { top: 8px; }
  .bar { grid-column: 1 / -1; display: flex; align-items: center; gap: 10px; padding: 0 14px; height: 51px; box-sizing: border-box; border-bottom: 1px solid var(--line); background: var(--bg); min-width: 0; }
  /* the title is a button: a click renames in place */
  .title { font: 600 15px Inter, system-ui, sans-serif; color: var(--ink); background: none; border: 1px solid transparent; border-radius: 6px; padding: 3px 6px; margin-left: -7px; cursor: text; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; max-width: 40ch; min-width: 4ch; flex-shrink: 1; }
  .title:hover:not(:disabled) { border-color: var(--line); }
  .title:focus-visible { outline: 2px solid var(--acc); }
  .title:disabled { cursor: default; }
  .title-edit { position: relative; flex: 0 1 36ch; min-width: 12ch; margin-left: -7px; }
  .title-edit .named { gap: 4px; }
  .title-edit input { font: 600 15px Inter, system-ui, sans-serif; color: var(--ink); background: var(--bg); border: 1px solid var(--acc); border-radius: 6px; padding: 3px 6px; outline: none; }
  .title-edit input[aria-invalid='true'] { border-color: var(--err); }
  .title-error { position: absolute; left: 0; top: 36px; z-index: 30; margin: 0; width: max-content; max-width: 46ch; padding: 6px 10px; border-radius: 8px; border: 1px solid var(--err); background: var(--errbg); color: var(--err); font-size: 13px; }
  .disk-btn { display: inline-flex; align-items: center; gap: 4px; border: 1px solid transparent; background: none; border-radius: 6px; padding: 3px 6px; cursor: pointer; font-family: inherit; }
  .disk-btn:hover { border-color: currentColor; }
  .disk-btn:focus-visible { outline: 2px solid var(--acc); }
  .menu.pop { left: 0; right: auto; width: 340px; white-space: normal; }
  .menu.pop p { margin: 4px 10px 8px; font-size: 13px; line-height: 1.45; color: var(--mute); }
  .menu.pop p b { color: var(--ink); font-weight: 600; word-break: break-all; }
  .menu.pop button { display: flex; flex-direction: column; white-space: normal; }
  .menu.pop button span { font-size: 12px; color: var(--mute); }
  .menu .tick { display: inline-block; width: 16px; color: var(--acc); }
  .menu .glyph { display: inline-block; width: 20px; }
  .menu hr { border: 0; border-top: 1px solid var(--line); margin: 4px 2px; width: auto; }
  .save { font-size: 13px; color: var(--mute); white-space: nowrap; }
  .save.warn { color: var(--err); }
  .sp { flex: 1; }
  .progress { font-size: 13px; color: var(--mute); white-space: nowrap; }
  .btn, .dialog :global(.btn) { font: 500 14px Inter, system-ui, sans-serif; border: 1px solid var(--line); background: var(--bg); color: var(--ink); border-radius: 8px; padding: 0 12px; height: 34px; cursor: pointer; white-space: nowrap; flex-shrink: 0; }
  .btn:hover:not(:disabled), .dialog :global(.btn:hover:not(:disabled)) { border-color: var(--ink); }
  .btn:disabled, .dialog :global(.btn:disabled) { opacity: 0.5; cursor: default; }
  /* the main action (Run all, a dialog's yes): the blue */
  .btn.pri, .dialog :global(.btn.pri) { background: var(--cell-on-bar); color: var(--on-accent); border-color: var(--cell-on-bar); }
  .btn.pri:hover:not(:disabled), .dialog :global(.btn.pri:hover:not(:disabled)) { border-color: var(--cell-on-bar); filter: brightness(1.08); }
  .btn.pri.danger, .dialog :global(.btn.pri.danger) { background: var(--err); border-color: var(--err); color: var(--bg); }
  .btn:focus-visible, .dialog :global(.btn:focus-visible), .icon:focus-visible { outline: 2px solid var(--acc); outline-offset: 2px; }
  .icon { width: 34px; height: 34px; border: 1px solid var(--line); background: var(--bg); color: var(--ink); border-radius: 8px; cursor: pointer; font-size: 15px; flex-shrink: 0; }
  .icon:disabled { opacity: 0.5; cursor: default; }
  .menu-wrap { position: relative; flex-shrink: 0; }
  .menu { position: absolute; right: 0; top: 40px; z-index: 25; display: flex; flex-direction: column; min-width: 190px; background: var(--bg); border: 1px solid var(--line); border-radius: 8px; padding: 4px; box-shadow: 0 6px 20px rgb(0 0 0 / 0.15); }
  .menu button { text-align: left; border: 0; background: none; color: var(--ink); font: 14px Inter, system-ui, sans-serif; padding: 7px 10px; border-radius: 6px; cursor: pointer; white-space: nowrap; }
  .menu button:hover, .menu button:focus-visible { background: var(--active); outline: none; }
  .menu-wrap.notebook > .menu { max-height: calc(100vh - 70px); overflow-y: auto; }
  .menu-wrap.notebook > .menu > button { flex: none; }
  .conn { font-size: 13px; color: var(--mute); display: flex; align-items: center; gap: 6px; white-space: nowrap; flex-shrink: 0; }
  .conn::before { content: ''; width: 8px; height: 8px; border-radius: 50%; background: var(--line); }
  .conn.ok::before { background: var(--ok); }
  .conn.bad { color: var(--err); }
  .conn.bad::before { background: var(--err); }
  /* the server answers, but wants the new link: amber, not the red of a server gone */
  .conn.warn { color: var(--warn); }
  .conn.warn::before { background: var(--warn-dot); }
  .cells { padding: 14px clamp(12px, 3vw, 32px) 40px; overflow: auto; outline: none; background: var(--bg); }
  .cells > * { max-width: 1080px; margin-left: auto; margin-right: auto; }
  /* a cell is not a box: its run button stands in a margin at the left, with a line down under it */
  .cell { position: relative; padding-left: 44px; margin-bottom: 6px; }
  .cell::before { content: ''; position: absolute; left: 15px; top: 46px; bottom: 6px; width: 2px; border-radius: 2px; background: var(--line); }
  .cell.md:not(.on)::before, .cell.in::before { content: none; }
  /* an input is a parameter of the notebook: a strip between two lines */
  .cell.in > :global(.input) { border-block: 1px solid var(--line); padding: 4px 0; }
  .cell.in.on > :global(.input) { border-block-color: var(--acc); }
  .cell.on::before { background: var(--acc); }
  .cell :global(.run) { position: absolute; left: 0; top: 6px; }
  .tools { position: absolute; top: 6px; right: 8px; z-index: 3; display: flex; gap: 2px; opacity: 0; transition: opacity 0.12s; }
  .cell:hover .tools, .cell.on .tools, .tools:focus-within, .cell.menu-open .tools { opacity: 1; }
  .cell.menu-open { z-index: 4; }
  .more { position: relative; }
  .more .menu { top: 32px; min-width: 200px; }
  .more .menu hr { border: 0; border-top: 1px solid var(--line); margin: 4px 2px; width: auto; }
  .more .menu .danger { color: var(--err); display: flex; justify-content: space-between; gap: 16px; }
  .more .menu .key { color: var(--mute); font-size: 12px; }
  .more .menu button:disabled { color: var(--mute); cursor: default; background: none; }
  /* a cell whose query runs: its border, the same width all round, pulses blue, so it shows when scrolled to; still
     under reduced motion */
  .cell.running::before { background: var(--acc); animation: pulse 1.4s ease-in-out infinite; }
  @keyframes pulse { 50% { opacity: 0.25; } }
  @media (prefers-reduced-motion: reduce) { .cell.running::before { animation: none; } }
  .tools > button, .more > button { border: 1px solid var(--line); background: var(--bg); color: var(--ink); border-radius: 6px; font: 13px Inter, system-ui, sans-serif; height: 30px; min-width: 30px; padding: 0 8px; cursor: pointer; }
  .tools > button:disabled { opacity: 0.4; cursor: default; }
  .tools > button:hover:not(:disabled), .more > button:hover { border-color: var(--ink); }
  .tools > button:focus-visible, .more > button:focus-visible { outline: 2px solid var(--acc); outline-offset: 1px; }
  .add { display: flex; gap: 6px; justify-content: center; height: 22px; align-items: center; opacity: 0; transition: opacity 0.12s; }
  .add:hover, .add:focus-within, .add.end { opacity: 1; }
  .add.end { height: auto; margin-top: 14px; }
  .add { padding-left: 44px; }
  .add button { border: 1px dashed var(--line); background: var(--bg); color: var(--mute); border-radius: 6px; font: 12px Inter, system-ui, sans-serif; padding: 2px 10px; cursor: pointer; }
  .add.end button { padding: 6px 14px; font-size: 13px; }
  .add button:hover { color: var(--ink); border-color: var(--ink); }
  .banner { display: flex; gap: 10px; align-items: center; flex-wrap: wrap; background: var(--errbg); color: var(--err); padding: 10px 14px; border-radius: 8px; margin-bottom: 12px; overflow-wrap: anywhere; }
  .banner.info { background: var(--panel); color: var(--ink); border: 1px solid var(--line); }
  .banner.warn { background: var(--warnbg); color: var(--ink); border: 1px solid var(--warnline); }
  .banner .link { display: flex; gap: 8px; flex: 1 1 340px; }
  .banner .link input { flex: 1; min-width: 0; font: 13px var(--mono); padding: 6px 10px; border: 1px solid var(--line); border-radius: 8px; background: var(--bg); color: var(--ink); }
  .banner .link input:focus { outline: 2px solid var(--acc); }
  .banner .formerr { flex-basis: 100%; margin: 0; }
  .banner span { flex: 1; min-width: 20ch; }
  .err { background: var(--errbg); color: var(--err); border-radius: 8px; padding: 12px 14px; }
  .run-all { display: inline-flex; align-items: center; gap: 8px; }
  .find-action { display: flex; align-items: center; gap: 8px; height: 34px; min-width: 210px; padding: 0 10px; border: 1px solid var(--line); border-radius: 8px; background: var(--bg); color: var(--mute); font: 13px Inter, system-ui, sans-serif; cursor: pointer; white-space: nowrap; }
  .find-action:hover:not(:disabled) { border-color: var(--mute); }
  .find-action:focus-visible { outline: 2px solid var(--acc); outline-offset: 2px; }
  .find-action kbd { margin-left: auto; font-size: 11px; }
  .phone-bar { display: none; }
  .status { grid-column: 1 / -1; display: flex; gap: 16px; padding: 6px 16px; border-top: 1px solid var(--line); background: var(--panel); font-size: 12.5px; color: var(--mute); flex-wrap: wrap; }
  .status .who { margin-left: auto; display: flex; gap: 12px; align-items: center; color: var(--ink); }
  .status .who form { display: contents; }
  .status .who a, .status .who button { color: var(--acc); font: inherit; background: none; border: 0; padding: 0; cursor: pointer; text-decoration: underline; }
  .dropping { position: fixed; inset: 8px; z-index: 30; pointer-events: none; border: 2px dashed var(--cell-on-bar); border-radius: 14px; background: color-mix(in srgb, var(--cell-on-tint) 70%, transparent); display: grid; place-items: center; }
  .dropping p { margin: 0; background: var(--bg); color: var(--ink); border: 1px solid var(--line); border-radius: 8px; padding: 10px 16px; font-size: 14px; box-shadow: 0 6px 24px rgb(0 0 0 / 0.12); }
  .toast { position: fixed; bottom: 44px; left: 50%; transform: translateX(-50%); background: var(--ink); color: var(--bg); padding: 10px 16px; border-radius: 8px; display: flex; gap: 14px; align-items: center; font-size: 14px; z-index: 20; max-width: calc(100vw - 32px); }
  /* the accent on the toast's dark (light, in dark mode) background: kept readable in both */
  .toast button { background: none; border: 0; color: var(--toast-link); text-decoration: underline; text-underline-offset: 3px; font: 600 14px Inter, sans-serif; cursor: pointer; }
  .scrim { position: fixed; inset: 0; background: rgb(0 0 0 / 0.35); display: grid; place-items: center; z-index: 30; padding: 16px; }
  .dialog { background: var(--bg); color: var(--ink); border: 1px solid var(--line); border-radius: 12px; padding: 20px 22px; width: min(460px, 100%); outline: none; }
  .dialog.wide-dialog { width: min(860px, 100%); }
  .dialog :global(h2) { margin: 0 0 14px; font: 700 20px 'Space Grotesk', Inter, sans-serif; overflow-wrap: anywhere; }
  .dialog :global(p) { margin: 0 0 8px; font-size: 14px; }
  .dialog label { display: block; font-size: 13px; color: var(--mute); margin-bottom: 6px; overflow-wrap: anywhere; }
  .dialog input { width: 100%; font: 16px Inter, system-ui, sans-serif; padding: 8px 10px; border: 1px solid var(--line); border-radius: 8px; background: var(--bg); color: var(--ink); }
  .dialog input:focus { outline: 2px solid var(--acc); }
  /* the name, then .pnb, which isn't typed */
  .named { display: flex; align-items: center; gap: 6px; }
  .named input { flex: 1; min-width: 0; }
  .ext { font: 15px Inter, system-ui, sans-serif; color: var(--mute); }
  .dialog td { padding: 5px 10px 5px 0; vertical-align: top; font-size: 14px; }
  kbd { font: 12px var(--mono); border: 1px solid var(--line); border-radius: 4px; padding: 1px 6px; white-space: nowrap; }
  .formerr, .dialog :global(.formerr) { color: var(--err); font-size: 13px; margin: 8px 0 0; overflow-wrap: anywhere; }
  .export fieldset { border: 0; padding: 0; margin: 0 0 10px; }
  .copy-inputs { border: 0; padding: 0; margin: 14px 0 0; }
  .copy-inputs legend { font-size: 13px; color: var(--mute); padding: 0; margin-bottom: 6px; }
  .dialog .copy-input { display: flex; align-items: center; gap: 10px; color: var(--ink); margin-bottom: 6px; }
  .copy-input span { font: 13px var(--mono); min-width: 10ch; }
  .dialog .copy-input input, .copy-input select { flex: 1; font: 14px var(--mono); padding: 5px 8px; }
  .export legend { font-size: 13px; color: var(--mute); margin-bottom: 6px; padding: 0; }
  .dialog .export label.choice { display: flex; align-items: center; gap: 8px; color: var(--ink); font-size: 14px; margin-bottom: 8px; }
  .dialog .export label.choice input { width: auto; }
  .export select { font: 14px Inter, system-ui, sans-serif; padding: 3px 6px; border: 1px solid var(--line); border-radius: 6px; background: var(--bg); color: var(--ink); }
  .export .hint { color: var(--mute); font-size: 13px; margin-top: 4px; }
  .schedule .hint { color: var(--mute); font-size: 13px; margin: 8px 0 0; }
  #schedule-line { font-family: var(--mono); }
  .actions, .dialog :global(.actions) { display: flex; justify-content: flex-end; gap: 8px; margin-top: 16px; flex-wrap: wrap; }
  .drawer-scrim { position: fixed; inset: 51px 0 0 0; background: rgb(0 0 0 / 0.3); z-index: 9; }
  @media (max-width: 760px) {
    .left { position: fixed; top: 51px; bottom: 0; left: 0; width: min(320px, 88vw); z-index: 10; }
    .bar { gap: 6px; padding: 0 8px; }
    .title { max-width: none; }
    .wide, .progress, .conn .label { display: none; }
    .save { font-size: 12px; }
  }
  @media (max-width: 1000px) { .find-action { display: none; } }
  @media (max-width: 480px) {
    /* a phone: Run all and a new cell are under the thumb, in a bar at the bottom */
    .bar .run-all { display: none; }
    .phone-bar { display: flex; gap: 8px; flex-basis: 100%; padding: 4px 0; }
    .phone-bar .btn { flex: 1; height: 44px; }
    .phone-bar .btn.pri { flex: 2; }
    .status > span:not(.conn):not(.who) { display: none; }
    .cell, .add { padding-left: 38px; }
    .cell.in { padding-left: 0; }
    /* a file changed on disk still shows: its choices are there */
    .save:not(.disk-btn) { display: none; }
    .menu.pop { position: fixed; left: 8px; right: 8px; width: auto; top: 52px; }
    /* an open transaction is a "!" here, so the buttons after it stay on the screen; its name is still read out */
    .disk-btn:has(.txn) { border-color: currentColor; font-weight: 700; }
    .disk-btn:has(.txn)::before { content: '!' / ''; }
    .txn { position: absolute; width: 1px; height: 1px; overflow: hidden; clip-path: inset(50%); }
  }
  @media (prefers-reduced-motion: reduce) { .tools, .add { transition: none; } }
</style>
