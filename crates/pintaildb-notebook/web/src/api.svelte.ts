// The notebook server's API. The token comes once in the URL the terminal prints (`?token=`); it is kept in
// sessionStorage, taken out of the address bar, and sent as a bearer token on every request.

import type { Aggregate, ChartSpec } from './chart';
import type { Profile } from './profile';
import { tableFromIPC, type Table } from 'apache-arrow';

const KEY = 'pintaildb-notebook-token';

function takeToken(): string | null {
  const url = new URL(window.location.href);
  const fromUrl = url.searchParams.get('token');
  if (fromUrl) {
    try {
      sessionStorage.setItem(KEY, fromUrl);
    } catch {
      // storage refused: the token still works for this page load
    }
    url.searchParams.delete('token');
    window.history.replaceState(null, '', url.pathname + url.search + url.hash);
    return fromUrl;
  }
  try {
    return sessionStorage.getItem(KEY);
  } catch {
    return null;
  }
}

let token = takeToken();

/**
 * Takes the link (or the token alone) the terminal printed after `pintaildb notebook` started again: the page goes on
 * with it, its edits kept. A link to another port is refused: that is another page, which this one can't become.
 */
export function useLink(text: string): { ok: true } | { ok: false; why: string } {
  const pasted = text.trim();
  let found: string | null = null;
  try {
    const url = new URL(pasted);
    if (url.host !== window.location.host) return { ok: false, why: `That link is for ${url.host}; open it in the browser instead.` };
    found = url.searchParams.get('token');
  } catch {
    found = /^[0-9a-f]{16,}$/i.test(pasted) ? pasted : null;
  }
  if (!found) return { ok: false, why: 'Paste the whole link the terminal printed, with ?token= in it.' };
  token = found;
  try {
    sessionStorage.setItem(KEY, found);
  } catch {
    // storage refused: the token still works for this page
  }
  connection.refused = false;
  return { ok: true };
}

export class ApiError extends Error {
  constructor(
    readonly status: number,
    message: string,
  ) {
    super(message);
  }
}

/** Whether the last request reached the server; the header shows it, and a banner when it is gone. `refused`: it
 * answered, but not to this page's token, as after `pintaildb notebook` started again (a new link, a new token).
 * `stopped`: this page stopped it, so its silence is no surprise. */
export const connection = $state({ online: true, refused: false, stopped: false });
/** requests sent so far, and the latest one refused */
let sent = 0;
let refusedAt = 0;

async function send(path: string, init: RequestInit = {}): Promise<Response> {
  if (!token) {
    // no token: a shared server (pintaildb-server's notebook) knows the user by their login cookie
    let response: Response;
    try {
      response = await fetch(`/api${path}`, init);
    } catch {
      connection.online = false;
      throw new ApiError(0, 'The notebook server is not answering.');
    }
    connection.online = true;
    if (response.ok || (response.status !== 401 && response.status !== 409)) return response;
    const body = await response
      .clone()
      .json()
      .catch(() => ({}));
    if (typeof body.login === 'string' && body.login.startsWith('/')) {
      // logged out, or the login ran out: log in (or pick a database) again
      window.location.assign(body.login);
      throw new ApiError(response.status, body.error ?? 'Log in again.');
    }
    connection.refused = true;
    throw new ApiError(401, 'Open the link printed in the terminal; it carries the token.');
  }
  const sentWith = token;
  const n = ++sent;
  let response: Response;
  try {
    response = await fetch(`/api${path}`, {
      ...init,
      headers: { ...init.headers, Authorization: `Bearer ${sentWith}` },
    });
  } catch {
    connection.online = false;
    throw new ApiError(0, 'The notebook server is not answering. Is `pintaildb notebook` still running?');
  }
  connection.online = true;
  // a refusal counts for the token it was sent with; an answer clears it only when it was asked after the refusal,
  // as one asked before may come back after it
  if (response.status === 401) {
    if (sentWith === token) {
      connection.refused = true;
      refusedAt = Math.max(refusedAt, n);
    }
  } else if (n > refusedAt) {
    connection.refused = false;
  }
  return response;
}

async function failure(response: Response): Promise<ApiError> {
  const body = await response.json().catch(() => ({}));
  return new ApiError(response.status, body.error ?? response.statusText);
}

export interface Info {
  database: string;
  read_only: boolean;
  version: string;
  /** the folder the notebooks are listed from and saved to */
  notebook_dir: string;
  /** the notebook given on the command line, to show first */
  notebook: string | null;
  /** the server keeps the Untitled notebook, for every notebook this user runs; else the page does */
  keeps_state?: boolean;
  /** the page may stop the server; not a shared one, nor one started with --no-stop */
  can_stop?: boolean;
  /** the server stops by itself when nobody has used it for this long, in words ("2 hours") */
  stop_after?: string | null;
  /** on a shared server: who is logged in, and the databases they may open */
  shared?: { user: string; databases: string[] } | null;
}

export async function info(): Promise<Info> {
  const response = await send('/info');
  if (!response.ok) throw await failure(response);
  connection.stopped = false;
  return response.json();
}

/** Starts the notebook's session again: what the cells set up is gone, the database stays. */
export async function restartSession(): Promise<void> {
  const response = await send('/restart', { method: 'POST' });
  if (!response.ok) throw await failure(response);
}

/** Stops the notebook server, for every page open on it. */
export async function stopServer(): Promise<void> {
  const response = await send('/stop', { method: 'POST' });
  if (!response.ok) throw await failure(response);
  connection.stopped = true;
}

/** An error of the SQL, with its place in the cell when the engine gave one. */
export interface SqlError {
  error: string;
  kind: string;
  message: string;
  line?: number;
  column?: number;
  /** UTF-16 offset in the cell's text */
  position?: number;
  length?: number;
}

/** Some rows of a result. */
export interface Page {
  id: number;
  table: Table;
  done: boolean;
  elapsedMs: number;
  /** whether the rows are a query's (which can be charted, exported and planned again) or a statement's */
  query: boolean;
  /** the view a named cell made, which later cells read its rows by */
  view: string | null;
  /** whether the result held to what the cell expects, checked on the server; null when it expects nothing */
  expect: { pass: boolean; text: string } | null;
}

/** What a SQL cell expects of its result: its rows, or its first value (first column, first row), compared with
 * `value`. A result that doesn't hold to it fails the cell. */
export interface Expect {
  of: 'rows' | 'value';
  op: '=' | '!=' | '<' | '<=' | '>' | '>=';
  value: string;
}

export type Outcome = { ok: true; page: Page } | { ok: false; error: SqlError };

async function outcome(response: Response): Promise<Outcome> {
  if (response.headers.get('x-sql-error') === 'true') {
    return { ok: false, error: (await response.json()) as SqlError };
  }
  if (!response.ok) throw await failure(response);
  const table = tableFromIPC(new Uint8Array(await response.arrayBuffer()));
  return {
    ok: true,
    page: {
      id: Number(response.headers.get('x-result-id')),
      table,
      done: response.headers.get('x-done') === 'true',
      elapsedMs: Number(response.headers.get('x-elapsed-ms') ?? 0),
      query: response.headers.get('x-query') !== 'false',
      view: response.headers.get('x-view') || null,
      expect: expectOf(response),
    },
  };
}

function expectOf(response: Response): Page['expect'] {
  const verdict = response.headers.get('x-expect');
  if (!verdict) return null;
  let text = response.headers.get('x-expect-text') ?? '';
  try {
    text = decodeURIComponent(text);
  } catch {
    // shown as it came
  }
  return { pass: verdict === 'pass', text };
}

/** An input as the server takes it: a SQL cell reads it as `$name`. No value is NULL. */
export interface Param {
  name: string;
  type: 'text' | 'number' | 'date' | 'boolean';
  value: string | null;
}

// the notebook's inputs, sent with every run, plan and export: the page that holds them says what they are
let inputs: () => Param[] = () => [];
export function setInputs(get: () => Param[]) {
  inputs = get;
}
/** The notebook's inputs now, for the editor to complete and show. */
export const currentInputs = (): Param[] => inputs();
const params = () => {
  const list = inputs();
  return list.length ? list : undefined;
};

/** The values of an input's choice, read on a connection of their own; or the error. */
export async function readChoices(sql: string): Promise<{ ok: true; values: string[]; type: string; more: boolean } | { ok: false; error: SqlError }> {
  const response = await send('/values', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ sql, params: params() }),
  });
  if (response.headers.get('x-sql-error') === 'true') return { ok: false, error: (await response.json()) as SqlError };
  if (!response.ok) throw await failure(response);
  return { ok: true, ...((await response.json()) as { values: string[]; type: string; more: boolean }) };
}

// the runs this page has asked for and not had the answer to: stopped when the page goes away
const active = new Set<string>();

/** Runs a cell's SQL as run `runId` (which `cancel` stops it by); answers with its first `rows` rows or its error. */
export async function run(
  sql: string,
  runId: string,
  rows = 2000,
  named: { view?: string | null; forget?: string | null; expect?: Expect | null } = {},
): Promise<Outcome> {
  active.add(runId);
  try {
    const response = await send('/run', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ sql, rows, run: runId, view: named.view || undefined, forget: named.forget || undefined, params: params(), expect: named.expect || undefined }),
    });
    return await outcome(response);
  } finally {
    active.delete(runId);
  }
}

/** What the grid filters and sorts a result by on the server: rows with `text` in any of `columns` (case aside), and
 * one column up or down, NULL last. */
export interface RefineSpec {
  filter: { text: string; columns: string[] } | null;
  sort: { column: string; descending: boolean } | null;
}

/** Runs the last statement of `sql`, a query, again filtered and sorted as `spec` says, as run `runId`; answers as
 * `run` does. */
export async function refine(sql: string, spec: RefineSpec, runId: string, rows = 2000): Promise<Outcome> {
  active.add(runId);
  try {
    const response = await send('/refine', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ sql, rows, run: runId, params: params(), filter: spec.filter, sort: spec.sort }),
    });
    return await outcome(response);
  } finally {
    active.delete(runId);
  }
}

/** A chart of a result by its columns' places, as the server works it out. */
export interface ChartBy {
  x: number;
  y: number[];
  by: number | null;
  aggregate: Aggregate;
}

/** A chart of every row of the last statement of `sql`, a query, filtered and sorted as `spec` says, worked out by
 * the engine as run `runId`: the rows `plotServer` draws. */
export async function chartRows(sql: string, spec: RefineSpec | null, chart: ChartBy, runId: string): Promise<Outcome> {
  active.add(runId);
  try {
    const response = await send('/chart', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ sql, run: runId, params: params(), filter: spec?.filter ?? null, sort: spec?.sort ?? null, chart }),
    });
    return await outcome(response);
  } finally {
    active.delete(runId);
  }
}

/** What running another notebook did: its cells run, in order, and where it stopped if it did. */
export interface NotebookRun {
  steps: { path: string; cell: number; depth: number; kind: 'query' | 'statement' | 'notebook'; view?: string; ms: number }[];
  error?: { path: string; cell?: number; message: string; kind?: string; line?: number; column?: number };
}

/** Runs notebook `path` of the folder on this connection, with `args` for its inputs, from notebook `from` (null:
 * Untitled), as run `runId`. */
export async function runNotebook(path: string, args: Record<string, string>, from: string | null, runId: string): Promise<NotebookRun> {
  active.add(runId);
  try {
    const response = await send('/run-notebook', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ path, args, params: params(), from: from ?? undefined, run: runId }),
    });
    if (!response.ok) throw await failure(response);
    return (await response.json()) as NotebookRun;
  } finally {
    active.delete(runId);
  }
}

/** The next `rows` rows of an open result. A result that another run closed is an ApiError with status 410. */
export async function nextPage(id: number, rows = 5000): Promise<Outcome> {
  return outcome(await send(`/results/${id}?rows=${rows}`));
}

export async function closeResult(id: number): Promise<void> {
  await send(`/results/${id}`, { method: 'DELETE' }).catch(() => undefined);
}

/** Stops run `runId`, running or waiting for its turn; without one, the query running now, whoever's it is. */
export async function cancel(runId?: string): Promise<void> {
  await send('/cancel', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: runId ? JSON.stringify({ run: runId }) : '',
  }).catch(() => undefined);
}

/** Stops this page's runs as it goes away (a reload, a closed tab), so the next page doesn't wait behind them. */
export function cancelOnLeave() {
  if (!token) return;
  for (const runId of active) {
    // keepalive: the request goes out though the page is closing
    fetch('/api/cancel', {
      method: 'POST',
      keepalive: true,
      headers: { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' },
      body: JSON.stringify({ run: runId }),
    }).catch(() => undefined);
  }
}

export type CellKind = 'sql' | 'markdown' | 'input' | 'run';

/** What an input cell holds and how it is picked: typed, or one of the values of a query (whose kind it takes). */
export interface InputSpec {
  type: 'text' | 'number' | 'date' | 'boolean' | 'choice';
  /** for a choice: the query whose first column gives the values */
  sql?: string;
  /** for a choice: the kind of those values, found when they were read */
  of?: 'text' | 'number' | 'date';
  /** what the Inputs panel calls it; `$name` when missing */
  label?: string;
  /** a line under it in the Inputs panel */
  help?: string;
  /** for a number: the smallest and the largest value it takes */
  min?: number;
  max?: number;
  /** shown in the Inputs panel alone, not as a cell among the others */
  panel?: boolean;
}

export interface NotebookCell {
  id: string;
  kind: CellKind;
  source: string;
  /** what is folded away in the page: the SQL, the result */
  collapsed?: { source?: boolean; output?: boolean };
  /** how a SQL cell's result shows: the tab open (Table when missing), the chart picked (suggested when missing) */
  view?: CellView;
  /** what a SQL cell expects of its result; a result that doesn't hold to it fails the cell */
  expect?: Expect;
  /** a SQL cell's name: its rows are a temporary view of that name for later cells; an input's, which SQL reads as
   * `$name` */
  name?: string;
  /** an input cell's kind; its value is `source` */
  input?: InputSpec;
  /** a run cell's values for the inputs of the notebook it runs (its path is `source`), by name */
  args?: Record<string, string>;
  /** a SQL cell's result as the file keeps it, when the notebook keeps results */
  output?: SavedOutput;
}

/** A SQL cell's result as the file keeps it: its first rows as an Arrow IPC stream in base64 (`rows`: how many the
 * result had, or had loaded when not `done`), or its error; when it ran (ISO) and how long it took. */
export type SavedOutput =
  | { arrow: string; rows: number; done: boolean; query: boolean; ms: number; ran: string }
  | { error: SqlError; ms: number; ran: string };

export interface CellView {
  tab?: 'chart' | 'plan';
  chart?: ChartSpec;
  /** the table's columns hidden, by name */
  hidden?: string[];
}

export interface NotebookFile {
  format: 'pintaildb-notebook/2';
  database?: string | null;
  /** whether the file keeps each SQL cell's result (its `output`) */
  results?: boolean;
  /** when `pintaildb notebook schedule` runs it: a cron line, in UTC */
  schedule?: string;
  /** the connections it reads with, by name: their credentials are kept by the engine, not in the file */
  connections?: string[];
  cells: NotebookCell[];
}

export interface Listed {
  path: string;
  modified: number;
  size: number;
}

/** `unattended`: the page asks by itself, and nobody used it since it last did; the server doesn't count it as use
 * (`--stop-after`). */
export async function listNotebooks(unattended = false): Promise<Listed[]> {
  const response = await send('/notebooks', unattended ? { headers: { 'X-PintailDB-Unattended': '1' } } : {});
  if (!response.ok) throw await failure(response);
  return (await response.json()).notebooks;
}

const notebookUrl = (path: string) => `/notebooks/${path.split('/').map(encodeURIComponent).join('/')}`;

/** A notebook and its version, and the database it was saved with when that isn't the open one; null when there is
 * no such file yet. */
export async function readNotebook(
  path: string,
): Promise<{ notebook: NotebookFile; version: string; other_database: string | null } | null> {
  const response = await send(notebookUrl(path));
  if (response.status === 404) return null;
  if (!response.ok) throw await failure(response);
  return response.json();
}

/** Thrown by saveNotebook when the file changed since `base` was read. */
export class Conflict extends Error {
  constructor(readonly version: string | null) {
    super('The notebook file changed since it was opened.');
  }
}

/** Saves a notebook if its file is still at `base` (null: if there is no file yet); answers with the new version. */
export async function saveNotebook(path: string, notebook: NotebookFile, base: string | null): Promise<string> {
  const response = await send(notebookUrl(path), {
    method: 'PUT',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ notebook, base_version: base }),
  });
  if (response.status === 409) throw new Conflict((await response.json()).version ?? null);
  if (!response.ok) throw await failure(response);
  return (await response.json()).version;
}

/** Moves (or with `copy`, copies) notebook `from` to `to`; answers with the version of `to`. A Conflict when `from`
 * changed since `base`, an ApiError 409 when `to` is taken. */
export async function renameNotebook(from: string, to: string, base: string, copy = false): Promise<string> {
  const response = await send('/rename', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ from, to, base_version: base, copy }),
  });
  if (response.status === 409) {
    const body = await response.json().catch(() => ({}));
    if ('version' in body) throw new Conflict(body.version ?? null);
    throw new ApiError(409, body.error ?? 'A notebook of that name is already there.');
  }
  if (!response.ok) throw await failure(response);
  return (await response.json()).version;
}

/** Moves notebook `path` to the trash, if its file is still at `version`; what it is called there, or null when there
 * was no file any more. */
export async function deleteNotebook(path: string, version: string): Promise<number | null> {
  const response = await send(`${notebookUrl(path)}?version=${encodeURIComponent(version)}`, { method: 'DELETE' });
  if (response.status === 409) throw new Conflict((await response.json()).version ?? null);
  if (response.status === 404) return null;
  if (!response.ok) throw await failure(response);
  return (await response.json()).id;
}

/** When each earlier version of notebook `path` was saved (ms, which names it), the newest first. */
export async function listVersions(path: string): Promise<number[]> {
  const response = await send(`/versions?path=${encodeURIComponent(path)}`);
  if (!response.ok) throw await failure(response);
  return (await response.json()).versions;
}

export interface ChangeLine {
  kind: 'plain' | 'head' | 'added' | 'removed' | 'hunk';
  text: string;
}

/** What changed from version `id` to the notebook's file as it is. */
export async function versionChanges(path: string, id: number): Promise<ChangeLine[]> {
  const response = await send(`/versions/changes?path=${encodeURIComponent(path)}&id=${id}`);
  if (!response.ok) throw await failure(response);
  return (await response.json()).changes;
}

/** Makes the notebook what it was at version `id`, if its file is still at `base`. */
export async function restoreVersion(path: string, id: number, base: string): Promise<void> {
  const response = await send('/versions/restore', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ path, id, base_version: base }),
  });
  if (response.status === 409) throw new Conflict((await response.json()).version ?? null);
  if (!response.ok) throw await failure(response);
}

export interface Trashed {
  /** when it was deleted (ms), which names it */
  id: number;
  path: string;
}

/** The notebooks deleted, the latest first, and how many days each is kept. */
export async function listTrash(): Promise<{ trash: Trashed[]; days: number }> {
  const response = await send('/trash');
  if (!response.ok) throw await failure(response);
  return response.json();
}

/** Puts a deleted notebook back; its path, another than it had when that is taken. */
export async function restoreTrashed(id: number): Promise<string> {
  const response = await send(`/trash/${id}/restore`, { method: 'POST' });
  if (!response.ok) throw await failure(response);
  return (await response.json()).path;
}

/** Removes a deleted notebook for good. */
export async function removeTrashed(id: number): Promise<void> {
  const response = await send(`/trash/${id}`, { method: 'DELETE' });
  if (!response.ok) throw await failure(response);
}

export interface SchemaColumn {
  name: string;
  type: string;
  /** NULL isn't allowed */
  not_null?: boolean;
  /** the column is (part of) the table's primary key, or of a unique one */
  key?: 'primary key' | 'unique';
  /** its default, as SQL */
  default?: string;
  comment?: string;
}

export interface SchemaTable {
  database: string;
  schema: string;
  name: string;
  view: boolean;
  columns: SchemaColumn[];
  /** a table's row count, as the catalog keeps it */
  rows?: number;
  comment?: string;
}

export interface Schema {
  tables: SchemaTable[];
  functions: string[];
  /** the SQL keywords; `reserved` are those a name must be quoted to be */
  keywords: { all: string[]; reserved: string[] };
  /** the transaction a cell began and none has ended: `aborted`, it can only be rolled back; `changed`, it wrote to a
   * database */
  transaction: { aborted: boolean; changed: boolean } | null;
}

/** The first rows of a table or view, and a table's row count. */
export interface Peek {
  columns: SchemaColumn[];
  rows: (string | null)[][];
  count: number | null;
}

/** A column's profile, worked out by the server over the table's rows (or a sample of them). */
export interface TableProfile extends Profile {
  type: string;
  /** the table's rows, when `rows` were a sample of them */
  sampled_from?: number;
}

export async function profileColumn(t: SchemaTable, column: string): Promise<TableProfile> {
  const q = new URLSearchParams({ database: t.database, schema: t.schema, name: t.name, column });
  const response = await send(`/profile?${q}`);
  if (response.headers.get('x-sql-error') === 'true') {
    const e = (await response.json()) as SqlError;
    throw new Error(`${e.kind} Error: ${e.message}`);
  }
  if (!response.ok) throw await failure(response);
  return { more: false, ...((await response.json()) as Omit<TableProfile, 'more'>) };
}

export async function peekTable(t: SchemaTable): Promise<Peek> {
  const q = new URLSearchParams({ database: t.database, schema: t.schema, name: t.name, view: String(t.view) });
  const response = await send(`/peek?${q}`);
  if (response.headers.get('x-sql-error') === 'true') {
    const e = (await response.json()) as SqlError;
    throw new Error(`${e.kind} Error: ${e.message}`);
  }
  if (!response.ok) throw await failure(response);
  return response.json();
}

/** The tables and views with their columns, the notebook's temporary ones too, its open transaction, and the function
 * names. */
export async function schema(): Promise<Schema> {
  const response = await send('/schema');
  if (!response.ok) throw await failure(response);
  return response.json();
}

export type PlanOutcome = { ok: true; plan: string } | { ok: false; error: SqlError };

async function sqlJson<T>(response: Response): Promise<{ ok: true; body: T } | { ok: false; error: SqlError }> {
  if (response.headers.get('x-sql-error') === 'true') return { ok: false, error: (await response.json()) as SqlError };
  if (!response.ok) throw await failure(response);
  return { ok: true, body: (await response.json()) as T };
}

/** The plan of a cell's last statement; `analyze` runs it and times each operator. */
export async function explain(sql: string, analyze: boolean): Promise<PlanOutcome> {
  const answer = await sqlJson<{ plan: string }>(
    await send('/explain', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ sql, analyze, params: params() }),
    }),
  );
  return answer.ok ? { ok: true, plan: answer.body.plan } : answer;
}

export type ExportFormat = 'csv' | 'parquet' | 'json';

export type ExportOutcome = { ok: true; url: string; bytes: number } | { ok: false; error: SqlError };

/** Writes the whole result of a cell's last statement to a file; answers with a link good for one download. */
export async function exportResult(sql: string, format: ExportFormat, name: string): Promise<ExportOutcome> {
  const answer = await sqlJson<{ url: string; bytes: number }>(
    await send('/export', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ sql, format, name, params: params() }),
    }),
  );
  return answer.ok ? { ok: true, ...answer.body } : answer;
}

// The Untitled notebook, kept by the server in the user's data folder (when `info().keeps_state`).

async function json<T>(path: string, init: RequestInit = {}): Promise<T> {
  const response = await send(path, init.body ? { ...init, headers: { 'Content-Type': 'application/json' } } : init);
  if (!response.ok) throw await failure(response);
  return response.json();
}

export interface Untitled {
  cells: NotebookCell[];
  /** ms since 1970, when it was last changed */
  at: number;
}

export async function getUntitled(): Promise<Untitled | null> {
  return (await json<{ untitled: Untitled | null }>('/untitled')).untitled;
}

/** Keeps the Untitled notebook; null forgets it. */
/** `sql` laid out: clauses on lines of their own, keywords in capitals; the tokens as they are. */
export async function formatSql(sql: string): Promise<string> {
  return (await json<{ sql: string }>('/format', { method: 'POST', body: JSON.stringify({ sql }) })).sql;
}

// Connections: the engine's persistent secrets, for cloud storage and web files.

export interface ConnectionOption {
  key: string;
  label: string;
  secret: boolean;
  boolean: boolean;
  required: boolean;
  hint: string;
}

export interface ConnectionKind {
  type: string;
  label: string;
  prefixes: string[];
  providers: { name: string; label: string; options: ConnectionOption[] }[];
}

export interface Connection {
  name: string;
  type: string;
  provider: string;
  persistent: boolean;
  scope: string[];
  /** its options, secrets as `redacted` */
  details: [string, string][];
}

export interface Connections {
  connections: Connection[];
  /** where persistent ones are kept */
  directory: string | null;
  kinds: ConnectionKind[];
}

export interface NewConnection {
  name: string;
  type: string;
  provider: string;
  scope: string[];
  options: Record<string, string>;
}

export interface ConnectionCheck {
  type?: string;
  /** the connection the URL would use; none when no scope matches */
  connection?: string;
  files?: string[];
  more?: boolean;
  error?: string;
}

export async function connections(): Promise<Connections> {
  return json<Connections>('/connections');
}

export async function addConnection(connection: NewConnection): Promise<void> {
  const response = await send('/connections', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(connection),
  });
  if (!response.ok) throw await failure(response);
}

export async function removeConnection(name: string): Promise<void> {
  const response = await send(`/connections/${encodeURIComponent(name)}`, { method: 'DELETE' });
  if (!response.ok) throw await failure(response);
}

export async function checkConnection(path: string): Promise<ConnectionCheck> {
  return json<ConnectionCheck>('/connections/check', { method: 'POST', body: JSON.stringify({ path }) });
}

/** The data files a cell reads by name, which a drop on the page takes. */
export const DATA_FILES = ['csv', 'tsv', 'parquet', 'json', 'jsonl', 'ndjson'];

/** Copies a data file dropped on the page into the notebook folder; answers the name a cell reads it by there (the
 * file's own, or `name-2.csv` when another file has that name). */
export async function addFile(file: File): Promise<string> {
  const response = await send(`/files/${encodeURIComponent(file.name)}`, {
    method: 'PUT',
    headers: { 'Content-Type': 'application/octet-stream' },
    body: file,
  });
  if (!response.ok) throw await failure(response);
  return ((await response.json()) as { name: string }).name;
}

export async function putUntitled(untitled: Untitled | null): Promise<void> {
  const response = await send('/untitled', {
    method: 'PUT',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ untitled }),
  });
  if (!response.ok) throw await failure(response);
}
