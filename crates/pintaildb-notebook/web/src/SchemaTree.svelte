<script lang="ts">
  // The tables and views, each with its columns: their types, keys, NOT NULL, defaults and comments, and a column's
  // profile on request. The filter finds tables and columns by name; a click puts the name in the cell being edited,
  // and "Query" adds a cell that selects from the table. The bin drops a table or view, once asked again.
  import { closeResult, run, type SchemaColumn, type SchemaTable } from './api.svelte';
  import { catalog, refreshCatalog } from './catalog.svelte';
  import { mainDatabase, quoter } from './completion';
  import { newId } from './notebook';
  import TableColumnProfile from './TableColumnProfile.svelte';
  import TablePeek from './TablePeek.svelte';

  interface Props {
    oninsert: (text: string) => void;
    onquery: (sql: string) => void;
    /** the section is folded to its heading; without `onfold` it doesn't fold */
    folded?: boolean;
    onfold?: () => void;
    /** hides the panel the tree is in */
    onclose?: () => void;
  }
  let { oninsert, onquery, folded = false, onfold, onclose }: Props = $props();

  // the column whose profile shows under it, by table and column name
  let profiling = $state<string | null>(null);
  const fmt = new Intl.NumberFormat();
  /** a row count in a few characters: 12 rows, 50K rows, 2.5M rows (not the locale's short form, which can read "2m") */
  function rowCount(n: number): string {
    const short = (x: number, unit: string) => `${x < 10 ? Number(x.toFixed(1)) : Math.round(x)}${unit}`;
    const text = n < 1000 ? String(n) : n < 1e6 ? short(n / 1e3, 'K') : n < 1e9 ? short(n / 1e6, 'M') : short(n / 1e9, 'B');
    return `${text} ${n === 1 ? 'row' : 'rows'}`;
  }
  /** a column's NOT NULL, default and comment, as one line */
  const about = (c: SchemaColumn) =>
    [c.not_null && c.key !== 'primary key' ? 'not null' : '', c.default !== undefined ? `default ${c.default}` : '', c.comment ?? '']
      .filter(Boolean)
      .join(' · ');
  const tableTitle = (t: SchemaTable) =>
    [`${t.view ? 'View' : 'Table'} ${qualified(t)}`, t.rows !== undefined ? `${fmt.format(t.rows)} ${t.rows === 1 ? 'row' : 'rows'}` : '', t.comment ?? '']
      .filter(Boolean)
      .join('\n');

  let filter = $state('');
  // the table whose first rows show beside the sidebar, and the button it opened from
  let peeking = $state<{ id: string; table: SchemaTable; from: HTMLElement } | null>(null);
  const selectFrom = (t: SchemaTable) => `SELECT *\nFROM ${qualified(t)}\nLIMIT 100;`;
  let open = $state<Record<string, boolean>>({});

  const key = (t: SchemaTable) => `${t.database}.${t.schema}.${t.name}`;
  // a name that is a keyword (`order`) or isn't plain lower case is quoted, so the SQL it makes runs
  const ident = $derived(quoter(catalog.schema.keywords.reserved));
  const main = $derived(mainDatabase(catalog.schema.tables));
  function qualified(t: SchemaTable): string {
    if (t.database === main || t.database === 'temp') return t.schema === 'main' ? ident(t.name) : `${ident(t.schema)}.${ident(t.name)}`;
    return `${ident(t.database)}.${ident(t.schema)}.${ident(t.name)}`;
  }

  /** database.schema.name, quoted where needed: the one table it names, whatever the search path */
  const full = (t: SchemaTable) => `${ident(t.database)}.${ident(t.schema)}.${ident(t.name)}`;

  // the table or view asked about before it is dropped; `error` is why the drop failed
  let dropping = $state<{ id: string; table: SchemaTable; busy: boolean; error: string | null } | null>(null);
  function askDrop(id: string, table: SchemaTable) {
    dropping = dropping?.id === id ? null : { id, table, busy: false, error: null };
  }
  function cancelDrop() {
    const id = dropping?.id;
    dropping = null;
    if (id) document.getElementById(`drop-${id}`)?.focus();
  }
  async function drop() {
    const d = dropping;
    if (!d || d.busy) return;
    d.busy = true;
    d.error = null;
    try {
      const out = await run(`DROP ${d.table.view ? 'VIEW' : 'TABLE'} ${full(d.table)}`, newId());
      if (!out.ok) {
        d.error = out.error.message;
        return;
      }
      closeResult(out.page.id).catch(() => {});
      if (peeking?.id === d.id) peeking = null;
      if (dropping === d) dropping = null;
      await refreshCatalog();
      document.getElementById('schema-filter')?.focus();
    } catch (e) {
      d.error = e instanceof Error ? e.message : String(e);
    } finally {
      d.busy = false;
    }
  }
  /** puts the focus on the element when it shows */
  function focusNow(node: HTMLElement) {
    node.focus();
  }

  // the main database's main schema first, then the others by name; tables by name, case aside
  const byName = new Intl.Collator(undefined, { sensitivity: 'base', numeric: true });
  const place = (t: SchemaTable) => (t.database === main ? (t.schema === 'main' ? '' : `\u0001${t.schema}`) : `\u0002${t.database}.${t.schema}`);
  const sorted = $derived(
    [...catalog.schema.tables].sort((a, b) => byName.compare(place(a), place(b)) || byName.compare(a.name, b.name)),
  );
  /** where a table is, for a heading: its schema in the main database, else database.schema */
  const where = (t: SchemaTable) => (t.database === 'temp' ? 'temporary · this session' : t.database === main ? t.schema : `${t.database}.${t.schema}`);

  // a table shows when its name matches, with all its columns, or when columns match, with just those, opened
  const shown = $derived.by(() => {
    const q = filter.trim().toLowerCase();
    return sorted
      .map((t) => {
        if (!q || t.name.toLowerCase().includes(q)) return { table: t, columns: t.columns, found: false };
        const columns = t.columns.filter((c) => c.name.toLowerCase().includes(q));
        return columns.length ? { table: t, columns, found: true } : null;
      })
      .filter((x) => x !== null);
  });
  const total = $derived(catalog.schema.tables.length);
  // with more than one schema, or one that isn't main, each schema gets a heading
  const headed = $derived(new Set(sorted.map(place)).size > 1 || sorted.some((t) => place(t) !== ''));
</script>

<div class="head">
  <h2>
    {#if onfold}
      <button class="fold" type="button" onclick={() => onfold?.()} aria-expanded={!folded} aria-controls="side-tables"
        ><svg class="fchev" class:shut={folded} viewBox="0 0 10 10" width="10" height="10" aria-hidden="true"><path d="M2 3.5 5 6.5 8 3.5" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" /></svg>Tables</button>
    {:else}
      Tables
    {/if}
  </h2>
  <span class="tools">
    <button class="small" type="button" onclick={() => refreshCatalog()} disabled={catalog.loading} title="Read the catalog again">
      {catalog.loading ? '…' : 'Refresh'}
    </button>
    {#if onclose}
      <button class="small icon" type="button" onclick={onclose} aria-label="Hide the tables" title="Hide the tables">✕</button>
    {/if}
  </span>
</div>
{#if !folded}
  <div id="side-tables">
    {#if total > 0}
      <input type="search" placeholder="Find a table or column" aria-label="Find a table or column" bind:value={filter} id="schema-filter" />
    {/if}
    <ul class="tree" aria-label="Tables and columns">
      {#each shown as { table, columns, found }, i (key(table))}
        {@const id = key(table)}
        {@const expanded = found || !!open[id]}
        {#if headed && (i === 0 || place(shown[i - 1].table) !== place(table))}
          <li class="schema">{where(table)}</li>
        {/if}
        <li>
          <div class="row">
            <button class="chev" type="button" onclick={() => (open[id] = !open[id])} aria-label="Columns of {table.name}" aria-expanded={expanded} aria-controls="columns-{id}" disabled={found}>
              {expanded ? '▾' : '▸'}
            </button>
            <button class="name" type="button" onclick={() => oninsert(qualified(table))} title="Insert {qualified(table)}&#10;{tableTitle(table)}">
              <span class="kind" title={table.view ? 'view' : 'table'}>{table.view ? 'V' : 'T'}</span>
              {table.name}
            </button>
            {#if table.rows !== undefined}
              <span class="rows" title="{fmt.format(table.rows)} {table.rows === 1 ? 'row' : 'rows'}">{rowCount(table.rows)}</span>
            {/if}
            {#if table.database !== 'temp'}
              <button
                class="query peekb"
                class:on={peeking?.id === id}
                type="button"
                aria-label="First rows of {table.name}"
                aria-expanded={peeking?.id === id}
                title="Show the first rows of {table.name}"
                onclick={(e) => (peeking = peeking?.id === id ? null : { id, table, from: e.currentTarget })}
                ><svg viewBox="0 0 16 16" width="14" height="14" aria-hidden="true"><path d="M1.5 8s2.5-4.5 6.5-4.5S14.5 8 14.5 8 12 12.5 8 12.5 1.5 8 1.5 8Z" fill="none" stroke="currentColor" stroke-width="1.4" /><circle cx="8" cy="8" r="2" fill="currentColor" /></svg></button>
            {/if}
            <button class="query" type="button" onclick={() => onquery(selectFrom(table))} aria-label="Add a cell that selects from {table.name}" title="Add a cell that selects from {table.name}">Query</button>
            {#if table.database !== 'temp' || !table.view}
              <button
                class="query dropb"
                class:on={dropping?.id === id}
                id="drop-{id}"
                type="button"
                aria-label="Drop {table.name}"
                aria-expanded={dropping?.id === id}
                title="Drop the {table.database === 'temp' ? 'temporary table' : table.view ? 'view' : 'table'} {table.name}"
                onclick={() => askDrop(id, table)}
                ><svg viewBox="0 0 16 16" width="14" height="14" aria-hidden="true"><path d="M2.5 4.25h11M6.25 4.25V2.75h3.5v1.5M4 4.25l.75 9h6.5l.75-9M6.75 6.75v4.5M9.25 6.75v4.5" fill="none" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" stroke-linejoin="round" /></svg></button>
            {/if}
          </div>
          {#if dropping?.id === id}
            {@const d = dropping}
            <!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
            <div
              class="confirm"
              role="alertdialog"
              aria-label="Drop {table.name}?"
              aria-describedby="drop-why-{id}"
              tabindex="-1"
              onkeydown={(e) => {
                if (e.key === 'Escape') {
                  e.preventDefault();
                  e.stopPropagation();
                  cancelDrop();
                }
              }}>
              <p id="drop-why-{id}">
                Drop the {table.view ? 'view' : 'table'} <code>{qualified(table)}</code>{#if !table.view && table.rows}{' '}and its {fmt.format(table.rows)} {table.rows === 1 ? 'row' : 'rows'}{/if}? It can't be undone.
              </p>
              {#if d.error}<p class="problem" role="alert">{d.error}</p>{/if}
              <div class="acts">
                <button class="small" type="button" onclick={cancelDrop} use:focusNow>Cancel</button>
                <button class="small danger" type="button" onclick={drop} disabled={d.busy}>{d.busy ? 'Dropping…' : 'Drop'}</button>
              </div>
            </div>
          {/if}
          {#if expanded}
            {#if table.comment}<p class="comment">{table.comment}</p>{/if}
            <ul id="columns-{id}" aria-label="Columns of {table.name}">
              {#each columns as c (c.name)}
                {@const pid = `${id}.${c.name}`}
                {@const line = about(c)}
                <li>
                  <div class="crow">
                    <button class="col" type="button" onclick={() => oninsert(ident(c.name))} title="Insert {c.name}{line ? `\n${line}` : ''}">
                      <span class="cname">{c.name}</span>
                      {#if c.key}<span class="key" title={c.key}>{c.key === 'primary key' ? 'PK' : 'UQ'}</span>{/if}
                      <span class="type">{c.type.toLowerCase()}</span>
                    </button>
                    {#if table.database !== 'temp'}
                      <button
                        class="query profb"
                        class:on={profiling === pid}
                        type="button"
                        aria-label="Profile of {c.name}"
                        aria-expanded={profiling === pid}
                        title="Profile {c.name}: NULLs, distinct values, min, max and how the values spread"
                        onclick={() => (profiling = profiling === pid ? null : pid)}
                        ><svg viewBox="0 0 16 16" width="13" height="13" aria-hidden="true"><path d="M2.5 13.5V9M6.5 13.5V4M10.5 13.5V7M14 13.5H1.5" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" /></svg></button>
                    {/if}
                  </div>
                  {#if line}<p class="about">{line}</p>{/if}
                  {#if profiling === pid}
                    <TableColumnProfile {table} column={c} />
                  {/if}
                </li>
              {/each}
            </ul>
          {/if}
        </li>
      {:else}
        <li class="empty">
          {#if catalog.error}Can't read the catalog: {catalog.error}{:else if filter}No table or column matches.{:else}No tables yet.{/if}
        </li>
      {/each}
    </ul>
  </div>
{/if}
{#if peeking}
  {#key peeking.id}
    <TablePeek
      table={peeking.table}
      from={peeking.from}
      onquery={() => {
        const t = peeking!.table;
        peeking = null;
        onquery(selectFrom(t));
      }}
      onclose={() => (peeking = null)} />
  {/key}
{/if}

<style>
  .head { display: flex; align-items: center; justify-content: space-between; margin: 4px 0 6px; }
  .tools { display: flex; gap: 4px; }
  .small.icon { padding: 3px 7px; }
  .rows { flex: none; color: var(--mute); font-size: 11.5px; font-variant-numeric: tabular-nums; padding: 0 4px; }
  .comment { margin: 0 0 2px 28px; color: var(--mute); font-size: 12px; }
  .crow { display: flex; align-items: center; }
  .crow:hover .query, .profb.on { opacity: 1; }
  .profb { display: grid; place-items: center; padding: 4px 5px; }
  .profb.on { color: var(--cell-on-bar); }
  .key { flex: none; font: 600 9.5px var(--mono); color: var(--acc); border: 1px solid currentColor; border-radius: 3px; padding: 0 3px; line-height: 13px; }
  .about { margin: -2px 0 2px 6px; color: var(--mute); font-size: 11.5px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  h2 { font: 600 13px Inter, system-ui, sans-serif; color: var(--mute); margin: 0; }
  .small { font: 500 13px Inter, sans-serif; border: 1px solid var(--line); background: var(--bg); color: var(--ink); border-radius: 6px; padding: 3px 10px; cursor: pointer; }
  .small:hover { border-color: var(--ink); }
  input { width: 100%; font: 16px Inter, system-ui, sans-serif; padding: 6px 10px; border: 1px solid var(--line); border-radius: 8px; background: var(--bg); color: var(--ink); margin-bottom: 8px; }
  .tree, .tree ul { list-style: none; margin: 0; padding: 0; }
  .tree { margin-bottom: 4px; }
  .tree ul { padding-left: 22px; }
  .row { display: flex; align-items: center; }
  button { border: 0; background: none; color: var(--ink); font: inherit; cursor: pointer; border-radius: 6px; }
  button:hover:not(:disabled) { background: var(--active); }
  button:focus-visible { outline: 2px solid var(--acc); }
  .chev { width: 22px; height: 28px; color: var(--mute); flex: none; padding: 0; }
  .chev:disabled { cursor: default; }
  .name { flex: 1; min-width: 0; text-align: left; padding: 5px 6px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .kind { display: inline-grid; place-items: center; width: 16px; height: 16px; border-radius: 4px; font: 600 10px var(--mono); background: var(--active); color: var(--mute); margin-right: 4px; }
  .schema { font: 600 11.5px Inter, system-ui, sans-serif; color: var(--mute); padding: 8px 6px 2px; letter-spacing: 0.02em; }
  .fold { display: flex; align-items: center; gap: 6px; color: inherit; padding: 2px 4px 2px 2px; margin-left: -2px; border-radius: 4px; }
  .fold:hover:not(:disabled) { background: none; color: var(--ink); }
  .fchev { flex: none; transition: transform 0.12s; }
  .fchev.shut { transform: rotate(-90deg); }
  .query { font-size: 12px; color: var(--mute); padding: 4px 6px; opacity: 0; }
  .row:hover .query, .query:focus-visible, .peekb.on { opacity: 1; }
  .peekb { display: grid; place-items: center; padding: 4px 5px; }
  .peekb.on { color: var(--cell-on-bar); }
  .dropb { display: grid; place-items: center; padding: 4px 5px; }
  .dropb:hover:not(:disabled), .dropb.on { color: var(--err); opacity: 1; }
  .confirm { margin: 2px 0 6px 22px; padding: 8px 10px; border: 1px solid var(--line); border-radius: 8px; background: var(--bg); font-size: 12.5px; }
  .confirm p { margin: 0 0 8px; color: var(--ink); overflow-wrap: anywhere; }
  .confirm code { font: 12px var(--mono); }
  .confirm .problem { color: var(--err); }
  .acts { display: flex; justify-content: flex-end; gap: 6px; }
  .small.danger { color: var(--err); border-color: var(--err); }
  .small.danger:hover:not(:disabled) { background: var(--errbg); border-color: var(--err); }
  .small:disabled { opacity: 0.6; cursor: default; }
  .col { flex: 1; min-width: 0; display: flex; align-items: center; gap: 6px; padding: 3px 6px; font: 12.5px var(--mono); text-align: left; }
  .cname { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .type { color: var(--type); flex: none; font-size: 11.5px; margin-left: auto; }
  .empty { color: var(--mute); font-size: 13px; padding: 4px 8px; }
  @media (hover: none) { .query { opacity: 1; } }
</style>
