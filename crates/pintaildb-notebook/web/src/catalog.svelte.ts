// The catalog the page knows: read from the server at start and again after a cell runs, for the schema tree and
// the editors' completions.

import { schema as fetchSchema, type Schema, type SchemaColumn, type SchemaTable } from './api.svelte';

export const catalog = $state<{ schema: Schema; loading: boolean; error: string | null }>({
  schema: { tables: [], functions: [], keywords: { all: [], reserved: [] } },
  loading: false,
  error: null,
});

// The views of named cells, made on the notebook's connection: the server's catalog (read on a connection of its
// own) can't see them, so the page adds them as the cells run.
const cellViews = new Map<string, SchemaColumn[]>();
let served: Schema = catalog.schema;

function withCellViews(schema: Schema): Schema {
  const named = new Set([...cellViews.keys()].map((n) => n.toLowerCase()));
  const tables: SchemaTable[] = [
    ...schema.tables.filter((t) => !(t.database === 'temp' && named.has(t.name.toLowerCase()))),
    ...[...cellViews].map(([name, columns]) => ({ database: 'temp', schema: 'main', name, view: true, columns })),
  ];
  return { ...schema, tables };
}

/** A named cell made view `name` with these columns; `forget`, a name it had before, is gone. */
export function setCellView(name: string | null, columns: SchemaColumn[], forget?: string | null) {
  if (forget && forget !== name) cellViews.delete(forget);
  if (name) cellViews.set(name, columns);
  catalog.schema = withCellViews(served);
}

/** The session started again: no named cell has its view any more. */
export function forgetCellViews() {
  cellViews.clear();
  catalog.schema = withCellViews(served);
}

let pending: Promise<void> | null = null;
let again = false;

/**
 * Reads the catalog again. A call while a read is under way gets one more read after it, as that read may have
 * started before what the call follows (a run that made a table); calls meanwhile share that one.
 */
export function refreshCatalog(): Promise<void> {
  if (pending) {
    again = true;
    return pending;
  }
  catalog.loading = true;
  pending = (async () => {
    do {
      again = false;
      try {
        served = await fetchSchema();
        catalog.schema = withCellViews(served);
        catalog.error = null;
      } catch (e: unknown) {
        catalog.error = e instanceof Error ? e.message : String(e);
      }
    } while (again);
  })().finally(() => {
    catalog.loading = false;
    pending = null;
  });
  return pending;
}
