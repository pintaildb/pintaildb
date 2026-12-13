// The notebook in the page: its cells, and small helpers around them.

import type { CellKind, CellView, Expect, InputSpec, NotebookCell, NotebookFile, Param, SavedOutput } from './api.svelte';
import type { Aggregate, ChartKind, Stack } from './chart';

export function newId(): string {
  const bytes = new Uint8Array(6);
  crypto.getRandomValues(bytes);
  return Array.from(bytes, (b) => b.toString(36).padStart(2, '0')).join('').slice(0, 10);
}

export function newCell(kind: CellKind = 'sql', source = ''): NotebookCell {
  return { id: newId(), kind, source };
}

/** The notebook as its file holds it. `database` is the one it was saved with, which a save keeps; null records the
 * database open now (a new notebook, or one moved to this database). `outputs`, when the notebook keeps results: each
 * SQL cell's result, by cell id. */
export function toFile(
  cells: NotebookCell[],
  database: string | null = null,
  outputs: Record<string, SavedOutput | null> | null = null,
  schedule: string | null = null,
  connections: string[] = [],
): NotebookFile {
  return {
    format: 'pintaildb-notebook/2',
    database,
    ...(outputs ? { results: true } : {}),
    ...(schedule ? { schedule } : {}),
    ...(connections.length ? { connections: [...connections] } : {}),
    cells: cells.map(({ id, kind, source, collapsed, view, expect, name, input, args }) => {
      const kept = kind === 'sql' && outputs?.[id] ? { output: outputs[id]! } : {};
      // only what is folded, and nothing when nothing is
      const folded = { ...(collapsed?.source ? { source: true } : {}), ...(collapsed?.output ? { output: true } : {}) };
      const shown = kind === 'sql' ? cleanView(view) : null;
      const named = (kind === 'sql' || kind === 'input') && name && cellName(name) === null ? { name } : {};
      const spec = kind === 'input' ? { input: cleanInput(input) } : {};
      const given = kind === 'run' && args && Object.keys(args).length ? { args: { ...args } } : {};
      const expected = kind === 'sql' && expect ? { expect: { of: expect.of, op: expect.op, value: expect.value } } : {};
      return { id, kind, source, ...(Object.keys(folded).length ? { collapsed: folded } : {}), ...(shown ? { view: shown } : {}), ...expected, ...named, ...spec, ...given, ...kept };
    }),
  };
}

/** An expectation in words, as the server says it: `rows = 0`, `the first value ≥ 1000`. */
export function describeExpect(e: Expect): string {
  const op = { '=': '=', '!=': '≠', '<': '<', '<=': '≤', '>': '>', '>=': '≥' }[e.op];
  return e.of === 'rows' ? `rows ${op} ${e.value.trim()}` : `the first value ${op} ${e.value}`;
}

/** An expectation short, for the chip that shows it: `rows = 0`, `value ≥ 1000`. */
export function shortExpect(e: Expect): string {
  const op = { '=': '=', '!=': '≠', '<': '<', '<=': '≤', '>': '>', '>=': '≥' }[e.op];
  return `${e.of === 'rows' ? 'rows' : 'value'} ${op} ${e.value.trim()}`;
}

/** What is wrong with an expectation; null when nothing. */
export function expectError(e: Expect): string | null {
  if (e.of === 'rows' && !/^\s*\d+\s*$/.test(e.value)) return 'Rows are compared with a whole number.';
  return null;
}

const SCHEDULE_WORDS = ['@hourly', '@daily', '@midnight', '@weekly', '@monthly', '@yearly', '@annually'];
const MONTH_NAMES = ['jan', 'feb', 'mar', 'apr', 'may', 'jun', 'jul', 'aug', 'sep', 'oct', 'nov', 'dec'];
const DAY_NAMES = ['sun', 'mon', 'tue', 'wed', 'thu', 'fri', 'sat'];

/** What is wrong with cron line `line`, as `pintaildb notebook schedule` reads it (`schedule.rs`); null when nothing. */
export function scheduleError(line: string): string | null {
  const text = line.trim();
  if (text.startsWith('@')) return SCHEDULE_WORDS.includes(text.toLowerCase()) ? null : `There is no schedule ${text}.`;
  const fields = text.split(/\s+/).filter(Boolean);
  if (fields.length !== 5) return 'Give five fields: minute, hour, day of the month, month, day of the week.';
  const specs: [string, number, number, string[], number][] = [
    ['minute', 0, 59, [], 0],
    ['hour', 0, 23, [], 0],
    ['day of the month', 1, 31, [], 0],
    ['month', 1, 12, MONTH_NAMES, 1],
    ['day of the week', 0, 7, DAY_NAMES, 0],
  ];
  for (let i = 0; i < 5; i++) {
    const [what, low, high, names, first] = specs[i];
    const value = (v: string): number | string => {
      const named = names.indexOf(v.toLowerCase());
      if (named >= 0) return named + first;
      if (!/^\d+$/.test(v)) return `${what}: "${v}" is not a number`;
      const n = Number(v);
      return n < low || n > high ? `${what}: ${n} is not from ${low} to ${high}` : n;
    };
    for (const item of fields[i].split(',')) {
      const [range, step, more] = item.split('/');
      if (more !== undefined || (step !== undefined && !/^[1-9]\d*$/.test(step))) return `${what}: "${item}" has a wrong step.`;
      if (range === '*') continue;
      const ends = range.split('-');
      if (ends.length > 2) return `${what}: "${range}" is not a range.`;
      const read = ends.map(value);
      const bad = read.find((r) => typeof r === 'string');
      if (bad !== undefined) return `${bad}.`;
      if (read.length === 2 && (read[0] as number) > (read[1] as number)) return `${what}: ${range} goes backwards.`;
    }
  }
  return null;
}

/** The most rows of a result the file keeps, and the most bytes of one (fewer rows when they are wider), and of all. */
export const SAVED_ROWS = 1000;
export const SAVED_BYTES = 512 * 1024;
export const SAVED_TOTAL_BYTES = 8 * 1024 * 1024;

/** Bytes as base64, and back. */
export function toBase64(bytes: Uint8Array): string {
  let text = '';
  for (let i = 0; i < bytes.length; i += 0x8000) text += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
  return btoa(text);
}
export function fromBase64(text: string): Uint8Array {
  const raw = atob(text);
  const bytes = new Uint8Array(raw.length);
  for (let i = 0; i < raw.length; i++) bytes[i] = raw.charCodeAt(i);
  return bytes;
}

/** Why `name` can't name a cell (null when it can): a plain SQL name, as the server takes. */
export function cellName(name: string): string | null {
  if (!name) return 'A name is needed';
  if (name.length > 63) return 'At most 63 characters';
  if (!/^[A-Za-z_][A-Za-z0-9_]*$/.test(name)) return 'Letters, digits and _, not starting with a digit';
  return null;
}

const INPUT_TYPES = ['text', 'number', 'date', 'boolean', 'choice'];
const VALUE_TYPES = ['text', 'number', 'date'];

/** An input cell's kind as far as it makes sense; text when it doesn't. */
export function cleanInput(input: unknown): InputSpec {
  const i = (input && typeof input === 'object' ? input : {}) as Record<string, unknown>;
  const type = INPUT_TYPES.includes(i.type as string) ? (i.type as InputSpec['type']) : 'text';
  const text = (v: unknown) => (typeof v === 'string' && v.trim() ? v.trim() : undefined);
  const finite = (v: unknown) => (typeof v === 'number' && Number.isFinite(v) ? v : undefined);
  const label = text(i.label);
  const help = text(i.help);
  const min = type === 'number' ? finite(i.min) : undefined;
  const max = type === 'number' ? finite(i.max) : undefined;
  const shared = {
    ...(label ? { label } : {}),
    ...(help ? { help } : {}),
    ...(min !== undefined ? { min } : {}),
    ...(max !== undefined && (min === undefined || max >= min) ? { max } : {}),
    ...(i.panel === true ? { panel: true } : {}),
  };
  if (type !== 'choice') return { type, ...shared };
  return {
    type,
    sql: typeof i.sql === 'string' ? i.sql : '',
    ...(VALUE_TYPES.includes(i.of as string) ? { of: i.of as InputSpec['of'] } : {}),
    ...shared,
  };
}

/** Why `value` is no value of the number input `spec`: outside its range; null when it is one (or empty). */
export function outOfRange(spec: InputSpec, value: string): string | null {
  if (spec.type !== 'number' || value.trim() === '') return null;
  const n = Number(value);
  if (!Number.isFinite(n)) return null;
  const { min, max } = spec;
  if (min !== undefined && max !== undefined && (n < min || n > max)) return `Between ${min} and ${max}`;
  if (min !== undefined && n < min) return `At least ${min}`;
  if (max !== undefined && n > max) return `At most ${max}`;
  return null;
}

/** The kind an input `$name` likely has, from how `sql` uses it: a number in arithmetic, a LIMIT or a cast to a
 * number; a date in a cast to a date or next to an interval; text otherwise. */
export function guessKind(sql: string, name: string): InputSpec['type'] {
  const at = `\\$${name}(?![\\w$])`;
  const has = (pattern: string) => new RegExp(pattern, 'i').test(sql);
  if (has(`${at}\\s*::\\s*date\\b`) || has(`\\bdate\\s*\\(?\\s*${at}`) || has(`${at}\\s*[-+]\\s*interval\\b`)) return 'date';
  if (has(`${at}\\s*::\\s*boolean\\b`)) return 'boolean';
  if (
    has(`${at}\\s*::\\s*(tinyint|smallint|int|integer|bigint|hugeint|float|real|double|decimal|numeric)\\b`) ||
    has(`\\b(limit|offset)\\s+${at}`) ||
    has(`[-+*/%]\\s*${at}`) ||
    has(`${at}\\s*[-+*/%]`)
  )
    return 'number';
  return 'text';
}

/** The inputs of `cells` as the server takes them: those with a name that can be one, the first of a name. An empty
 * number, date or choice is NULL. */
export function paramsOf(cells: NotebookCell[]): Param[] {
  const seen = new Set<string>();
  const out: Param[] = [];
  for (const c of cells) {
    if (c.kind !== 'input' || !c.name || cellName(c.name) !== null || seen.has(c.name)) continue;
    seen.add(c.name);
    const spec = cleanInput(c.input);
    const type = spec.type === 'choice' ? (spec.of ?? 'text') : spec.type;
    const empty = c.source === '' && (type !== 'text' || spec.type === 'choice');
    out.push({ name: c.name, type, value: empty ? null : type === 'boolean' ? String(c.source === 'true') : c.source });
  }
  return out;
}

/** Whether `sql` reads the input `name` as `$name` (strings, quoted names and comments set aside). */
export function uses(sql: string, name: string): boolean {
  const plain = sql
    .replace(/'(?:[^']|'')*'/g, "''")
    .replace(/"(?:[^"]|"")*"/g, '""')
    .replace(/--[^\n]*/g, '')
    .replace(/\/\*[\s\S]*?\*\//g, '');
  return new RegExp(`(?<![\\w$])\\$${name}(?![\\w$])`).test(plain);
}

/** The SQL cells that read the input `id` as `$name`, and those that read their names in turn, and the run cells
 * that give it to the notebook they run, in the notebook's order. */
export function usersOf(cells: NotebookCell[], id: string): string[] {
  const name = cells.find((c) => c.id === id)?.name;
  if (!name) return [];
  const found = new Set<string>();
  for (const c of cells) {
    if (c.kind === 'run' && Object.values(c.args ?? {}).some((v) => v.trim() === `$${name}`)) found.add(c.id);
    if (c.kind !== 'sql' || !uses(c.source, name)) continue;
    found.add(c.id);
    if (c.name) for (const r of readersOf(cells, c.id)) found.add(r);
  }
  return cells.filter((c) => found.has(c.id)).map((c) => c.id);
}

const AGGREGATES = ['none', 'sum', 'avg', 'count', 'min', 'max'];
const KINDS = ['auto', 'column', 'bar', 'line', 'area', 'scatter', 'pie'];
const STACKS = ['none', 'normal', 'percent'];

/** A cell's view as far as it makes sense (a file may have been written by hand, or by a later version): the parts
 * that don't are dropped, and null when nothing is left. */
export function cleanView(view: unknown): CellView | null {
  if (!view || typeof view !== 'object') return null;
  const v = view as Record<string, unknown>;
  const out: CellView = {};
  if (v.tab === 'chart' || v.tab === 'plan') out.tab = v.tab;
  const c = v.chart as Record<string, unknown> | undefined;
  const place = (n: unknown) => Number.isInteger(n) && (n as number) >= 0;
  if (
    c &&
    typeof c === 'object' &&
    place(c.x) &&
    Array.isArray(c.y) &&
    c.y.every(place) &&
    AGGREGATES.includes(c.aggregate as string) &&
    KINDS.includes(c.kind as string) &&
    typeof c.of === 'string' &&
    (c.by === undefined || c.by === null || place(c.by)) &&
    (c.stack === undefined || STACKS.includes(c.stack as string))
  ) {
    out.chart = {
      x: c.x as number,
      y: c.y as number[],
      aggregate: c.aggregate as Aggregate,
      kind: c.kind as ChartKind,
      by: (c.by as number | null | undefined) ?? null,
      ...(c.stack ? { stack: c.stack as Stack } : {}),
      of: c.of,
    };
  }
  if (Array.isArray(v.hidden)) {
    const hidden = [...new Set(v.hidden.filter((n): n is string => typeof n === 'string'))];
    if (hidden.length) out.hidden = hidden;
  }
  return Object.keys(out).length ? out : null;
}

/** Whether `sql` reads the cell named `name`: after FROM, JOIN or a comma of a FROM list (strings and comments set
 * aside), `name`, `"name"` or `temp.main.name`. */
export function reads(sql: string, name: string): boolean {
  const plain = sql
    .replace(/'(?:[^']|'')*'/g, "''")
    .replace(/--[^\n]*/g, '')
    .replace(/\/\*[\s\S]*?\*\//g, '');
  const n = name.replace(/[$]/g, '\\$&');
  return new RegExp(`(?:\\bfrom|\\bjoin|,)\\s+(?:temp\\.(?:main\\.)?)?(?:"${n}"|${n})(?![\\w$])`, 'i').test(plain);
}

/** The SQL cells that read the cell `id`'s name, and those that read theirs in turn, in the notebook's order. */
export function readersOf(cells: NotebookCell[], id: string): string[] {
  const found = new Set<string>();
  const names = [cells.find((c) => c.id === id)?.name].filter((n): n is string => !!n);
  while (names.length) {
    const name = names.pop()!;
    for (const c of cells) {
      if (c.kind !== 'sql' || c.id === id || found.has(c.id) || !reads(c.source, name)) continue;
      found.add(c.id);
      if (c.name) names.push(c.name);
    }
  }
  return cells.filter((c) => found.has(c.id)).map((c) => c.id);
}

/** The cells `ids`, in an order to run them in: a named SQL cell before the SQL cells that read it (after FROM or
 * JOIN), and otherwise in the notebook's order. Cells that read each other in a ring keep the notebook's order. */
export function runOrder(cells: NotebookCell[], ids: Iterable<string>): NotebookCell[] {
  const wanted = new Set(ids);
  const left = cells.filter((c) => wanted.has(c.id));
  // the cells of `left` each cell reads
  const before = new Map(
    left.map((c) => [c.id, c.kind === 'sql' ? left.filter((o) => o.id !== c.id && o.kind === 'sql' && !!o.name && reads(c.source, o.name)) : []]),
  );
  const out: NotebookCell[] = [];
  const done = new Set<string>();
  while (left.length) {
    // the first cell, in the notebook's order, whose sources have run; the first of all when a ring leaves none
    let i = left.findIndex((c) => before.get(c.id)!.every((o) => done.has(o.id)));
    if (i < 0) i = 0;
    const [next] = left.splice(i, 1);
    out.push(next);
    done.add(next.id);
  }
  return out;
}

/** What SQL cell `id` reads: the inputs it reads as `$name` and the named SQL cells it reads, and what those read in
 * turn (a named cell is a view, so its inputs are read when it is), in the notebook's order. */
export function sourcesOf(cells: NotebookCell[], id: string): { id: string; name: string; kind: 'input' | 'sql' }[] {
  const found = new Set<string>();
  const todo = [id];
  while (todo.length) {
    const next = todo.pop();
    const c = cells.find((x) => x.id === next);
    if (!c || c.kind !== 'sql') continue;
    for (const o of cells) {
      if (o.id === id || found.has(o.id) || !o.name) continue;
      const hit = o.kind === 'input' ? uses(c.source, o.name) : o.kind === 'sql' && reads(c.source, o.name);
      if (!hit) continue;
      found.add(o.id);
      if (o.kind === 'sql') todo.push(o.id);
    }
  }
  return cells
    .filter((c) => found.has(c.id))
    .map((c) => ({ id: c.id, name: c.name!, kind: c.kind === 'input' ? ('input' as const) : ('sql' as const) }));
}

/** A line of the notebook's outline: a Markdown heading (levels 1 to 3), or a named SQL cell, a level under the
 * heading before it. */
export interface OutlineItem {
  id: string;
  level: number;
  text: string;
  named: boolean;
}

/** The outline of `cells`: their Markdown headings (not those in code blocks) and their named SQL cells, in order. */
export function outlineOf(cells: NotebookCell[]): OutlineItem[] {
  const out: OutlineItem[] = [];
  let level = 0;
  for (const c of cells) {
    if (c.kind === 'markdown') {
      let fenced = false;
      for (const line of c.source.split('\n')) {
        if (/^\s{0,3}(```|~~~)/.test(line)) fenced = !fenced;
        const m = fenced ? null : /^\s{0,3}(#{1,3})\s+(.+?)\s*#*\s*$/.exec(line);
        if (m) {
          level = m[1].length;
          out.push({ id: c.id, level, text: m[2].replace(/[*_`]/g, ''), named: false });
        }
      }
    } else if (c.kind === 'sql' && c.name) {
      out.push({ id: c.id, level: Math.min(level + 1, 4), text: c.name, named: true });
    }
  }
  return out;
}

/** A path the server takes: ends in .pnb, no leading slash, no `..`. */
export function cleanPath(name: string): string | null {
  let path = name.trim().replace(/\\/g, '/').replace(/^\/+/, '');
  if (!path) return null;
  if (!path.endsWith('.pnb')) path += '.pnb';
  if (path.split('/').some((part) => !part || part === '..' || part.startsWith('.'))) return null;
  return path;
}

/** Moves what this browser kept under the names from before the rename to pintaildb, unless there is a newer value. */
function renameKept() {
  const old = 'pintail-notebook-';
  try {
    for (const key of Object.keys(localStorage).filter((k) => k.startsWith(old))) {
      const renamed = `pintaildb-notebook-${key.slice(old.length)}`;
      const value = localStorage.getItem(key);
      if (value !== null && localStorage.getItem(renamed) === null) localStorage.setItem(renamed, value);
      localStorage.removeItem(key);
    }
  } catch {
    // storage refused: what is left stays under its old name
  }
}
renameKept();

/** Storage that may be missing or refuse: read and write never throw. */
export const store = {
  get<T>(key: string, fallback: T): T {
    try {
      const raw = localStorage.getItem(key);
      return raw === null ? fallback : (JSON.parse(raw) as T);
    } catch {
      return fallback;
    }
  },
  /** false when the browser refused (its storage is full): the value then lives as long as the page */
  set(key: string, value: unknown): boolean {
    try {
      localStorage.setItem(key, JSON.stringify(value));
      return true;
    } catch {
      return false;
    }
  },
  remove(key: string) {
    try {
      localStorage.removeItem(key);
    } catch {
      // nothing kept to remove
    }
  },
};
