// The catalog as the namespace @codemirror/lang-sql completes from: the tables of the database most of them are in,
// by schema (the `main` schema's also unqualified), and every database's by database and schema.

import type { Completion } from '@codemirror/autocomplete';
import type { SQLNamespace } from '@codemirror/lang-sql';
import type { SchemaTable } from './api.svelte';

/** A function that writes a name as SQL: as it is when it can be, else in double quotes. */
export type Quote = (name: string) => string;

/** Quotes a name that isn't a plain lower-case identifier, or that is one of the `reserved` keywords. */
export function quoter(reserved: string[]): Quote {
  const words = new Set(reserved.map((w) => w.toLowerCase()));
  return (name) => (/^[a-z_][a-z0-9_$]*$/.test(name) && !words.has(name) ? name : `"${name.replaceAll('"', '""')}"`);
}

/** A completion of `name` that inserts it quoted when it must be. */
function named(name: string, quote: Quote, rest: Omit<Completion, 'label'>): Completion {
  const sql = quote(name);
  return sql === name ? { label: name, ...rest } : { label: name, apply: sql, ...rest };
}

function columns(table: SchemaTable, quote: Quote): Completion[] {
  return table.columns.map((c) => named(c.name, quote, { type: 'property', detail: c.type.toLowerCase() }));
}

function tableCompletion(table: SchemaTable, quote: Quote): Completion {
  return named(table.name, quote, { type: table.view ? 'variable' : 'type', detail: table.view ? 'view' : 'table' });
}

/** The database most tables are in, which unqualified names most likely mean. */
export function mainDatabase(tables: SchemaTable[]): string | undefined {
  const counts = new Map<string, number>();
  for (const t of tables) if (t.database !== 'temp' && t.database !== 'system') counts.set(t.database, (counts.get(t.database) ?? 0) + 1);
  return [...counts].sort((a, b) => b[1] - a[1])[0]?.[0];
}

export function completionNamespace(tables: SchemaTable[], quote: Quote): { namespace: SQLNamespace; defaultSchema?: string } {
  const main = mainDatabase(tables);
  const namespace: Record<string, Record<string, SQLNamespace>> = {};
  const byDatabase: Record<string, Record<string, Record<string, SQLNamespace>>> = {};
  for (const t of tables) {
    const entry = { self: tableCompletion(t, quote), children: columns(t, quote) };
    if (t.database === main || t.database === 'temp') (namespace[t.schema] ??= {})[t.name] = entry;
    ((byDatabase[t.database] ??= {})[t.schema] ??= {})[t.name] = entry;
  }
  const all: Record<string, SQLNamespace> = { ...namespace };
  for (const [database, schemas] of Object.entries(byDatabase)) {
    if (!(database in all)) all[database] = { self: { label: database, type: 'namespace', detail: 'database' }, children: schemas };
  }
  return { namespace: all, defaultSchema: namespace.main ? 'main' : undefined };
}

/** The most column names offered without a table to qualify them. */
const MAX_LOOSE_COLUMNS = 5000;

/** A name to offer at any word, with the tables it is a column of (none for a table or a function). */
export interface Loose {
  completion: Completion;
  tables: string[];
}

/**
 * Names to offer at any word, beside lang-sql's own: functions, the main database's tables, and every column by its
 * name, so a column completes before the query names its table. (lang-sql's schema completion also offers nothing
 * at a word its dialect calls a type, like `line` or `date`, the start of many table names.)
 */
export function looseCompletions(tables: SchemaTable[], functions: string[], quote: Quote): Loose[] {
  const main = mainDatabase(tables);
  const out: Loose[] = [];
  // a column's type and the tables it is in go beside it in the list ("varchar · orders"), not in a box of its own
  const seen = new Map<string, Loose & { type: string; shown: string[] }>();
  for (const t of tables) {
    if (t.database !== main && t.database !== 'temp') continue;
    if (t.schema === 'main') out.push({ completion: tableCompletion(t, quote), tables: [] });
    for (const c of t.columns) {
      const known = seen.get(c.name);
      if (known) {
        // a name in several tables: the type says which only when they agree
        if (known.type !== c.type.toLowerCase()) known.type = '';
        known.shown.push(t.name);
        known.tables.push(t.name.toLowerCase());
      } else if (seen.size < MAX_LOOSE_COLUMNS) {
        const completion = named(c.name, quote, { type: 'property' });
        seen.set(c.name, { completion, tables: [t.name.toLowerCase()], type: c.type.toLowerCase(), shown: [t.name] });
      }
    }
  }
  for (const { completion, tables: names, type, shown } of seen.values()) {
    const where = shown.length > 2 ? `${shown.slice(0, 2).join(', ')} +${shown.length - 2}` : shown.join(', ');
    completion.detail = [type, where].filter(Boolean).join(' · ');
    out.push({ completion, tables: names });
  }
  for (const name of functions) out.push({ completion: { label: name, type: 'function', boost: -1 }, tables: [] });
  return out;
}

/**
 * The loose names ranked for a cell: the columns of tables the cell names first, then tables and functions, then
 * other columns. `words` are the cell's words, lower-cased.
 */
export function ranked(loose: Loose[], words: Set<string>): Completion[] {
  return loose.map(({ completion, tables }) => {
    if (!tables.length) return completion;
    return { ...completion, boost: tables.some((t) => words.has(t)) ? 2 : -2 };
  });
}
