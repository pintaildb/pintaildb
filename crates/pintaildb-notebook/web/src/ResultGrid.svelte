<script lang="ts">
  // The rows of a result, drawn only where they are in view (rows and columns both), so millions of rows or a
  // thousand columns scroll as smoothly as ten. Near the end of the rows it has, it asks for more (`onmore`) until
  // the result is done. Once the scrollbar stands for the rows in proportion, a scrollbar left at the bottom would
  // ask for more forever: then each scroll asks for one page at most, and a button for the next.
  import type { Table } from 'apache-arrow';
  import type { Snippet } from 'svelte';
  import { columnOf, real, type Column } from './format';
  import ColumnProfile from './ColumnProfile.svelte';
  import { profile } from './profile';
  import { markdownTable, toClipboard, tsv } from './copy';
  import type { RefineSpec } from './api.svelte';

  interface Props {
    table: Table;
    done: boolean;
    loading: boolean;
    onmore: () => void;
    /** what the table is, for screen readers */
    label?: string;
    /** the height chosen with the handle, which the cell keeps over a run again; null: the default */
    height?: number | null;
    /** how many columns are out of view to the right, for the cell to say */
    hiddenRight?: number;
    /** the columns hidden, by name: kept by the cell, and in the notebook file */
    hidden?: string[];
    onhidden?: (names: string[]) => void;
    /** drawn first in the toolbar (the cell's tabs), and last (its Export): one bar over the table */
    lead?: Snippet;
    trail?: Snippet;
    /** filters and sorts on the server: the query runs again, and its rows come back as `table` (a query's result) */
    onrefine?: (spec: RefineSpec | null) => void;
    /** whether `table` is the query run again, filtered and sorted already; one is on its way; why one failed */
    refined?: boolean;
    refining?: boolean;
    refineNote?: string | null;
  }
  let { table, done, loading, onmore, label = 'Result', height: chosen = $bindable(null), hiddenRight = $bindable(0), hidden = [], onhidden, lead, trail, onrefine, refined = false, refining = false, refineNote = null }: Props = $props();
  // the Columns menu's search, with many columns
  let findColumn = $state('');

  const ROW = 28;
  const HEAD = 44;
  // ten rows to start, so a SELECT * isn't a screen high; the handle under the grid makes it taller
  const DEFAULT_HEIGHT = HEAD + 10 * ROW + 2;
  const MIN_HEIGHT = HEAD + 3 * ROW + 2;
  const OVERSCAN = 8;
  const OVERSCAN_COLUMNS = 2;
  // browsers cap an element's height at about 16.7 million px (600,000 rows of 28 px); past MAX_SCROLL the scrollbar
  // stands for the rows in proportion instead of one pixel a pixel
  const MAX_SCROLL = 8_000_000;

  let scrollTop = $state(0);
  let scrollLeft = $state(0);
  // a scroll since the last page was asked for
  let scrolled = $state(false);
  let viewWidth = $state(1200);

  const columns: Column[] = $derived(table.schema.fields.map(columnOf));
  // a hidden column has no width and isn't drawn, copied or moved to; at least one column stays shown
  const hiddenSet = $derived(new Set(hidden));
  const isHidden = (ci: number) => hiddenSet.has(columns[ci]?.name);
  const kept = $derived(columns.map((_, ci) => ci).filter((ci) => !isHidden(ci)));
  const hiddenCount = $derived(columns.length - kept.length);
  function setHidden(name: string, hide: boolean) {
    const next = hide ? [...new Set([...hidden, name])] : hidden.filter((n) => n !== name);
    if (columns.every((c) => next.includes(c.name))) return;
    if (profiled !== null && columns[profiled]?.name === name && hide) profiled = null;
    if (selected && columns[selected.column]?.name === name && hide) selected = null;
    onhidden?.(next);
  }
  /** The visible column `steps` away from `ci` (towards the nearest end when there is none). */
  function stepColumn(ci: number, steps: number): number {
    const at = kept.indexOf(ci);
    if (at < 0) return kept[0] ?? 0;
    return kept[Math.max(0, Math.min(kept.length - 1, at + steps))];
  }
  const rowCount = $derived(table.numRows);
  // where each chunk starts, to find a row's chunk
  const starts = $derived.by(() => {
    const out: number[] = [];
    let at = 0;
    for (const batch of table.batches) {
      out.push(at);
      at += batch.numRows;
    }
    return out;
  });

  function chunkOf(row: number): number {
    let lo = 0;
    let hi = starts.length - 1;
    while (lo < hi) {
      const mid = (lo + hi + 1) >> 1;
      if (starts[mid] <= row) lo = mid;
      else hi = mid - 1;
    }
    return lo;
  }

  function text(column: number, row: number): string | null {
    const chunk = chunkOf(row);
    const data = table.batches[chunk].data.children[column];
    return columns[column].text(data, row - starts[chunk]);
  }

  // How a column of numbers shows in the grid (the text the chart and the tooltip read stays as it is): a REAL or
  // DOUBLE column with the same number of decimals on every row, as many as its values need once rounded to 12
  // significant digits (3,151,307.81, not 3151307.81000001; a REAL to its shortest text), and the thousands of floats and decimals grouped.
  // Integers aren't grouped: they are often ids and years.
  const MAX_DECIMALS = 10;
  const decimalsOf = $derived.by(() =>
    columns.map((c, ci): number | null => {
      if (!c.float) return null;
      let most = 0;
      for (let r = 0; r < Math.min(rowCount, 200); r++) {
        const chunk = chunkOf(r);
        const data = table.batches[chunk].data.children[ci];
        const at = r - starts[chunk];
        if (!data.getValid(at)) continue;
        const v = c.float(data, at);
        if (!Number.isFinite(v) || v === 0) continue;
        // too big or too small for plain decimals: shown as the engine writes them
        if (Math.abs(v) >= 1e15 || Math.abs(v) < 1e-6) return null;
        const text = c.single ? real(v) : String(Number(v.toPrecision(12)));
        if (text.includes('e')) return null;
        most = Math.max(most, text.split('.')[1]?.length ?? 0);
      }
      return Math.min(most, MAX_DECIMALS);
    }),
  );
  const numberFormats = $derived(
    decimalsOf.map((d) => (d === null ? null : new Intl.NumberFormat(undefined, { minimumFractionDigits: d, maximumFractionDigits: d }))),
  );
  const grouping = new Intl.NumberFormat();
  const groupSign = grouping.formatToParts(1000).find((p) => p.type === 'group')?.value ?? ',';
  const decimalSign = grouping.formatToParts(1.5).find((p) => p.type === 'decimal')?.value ?? '.';

  /** what the grid shows for a value: `text`, with the column's decimals and grouping for numbers */
  function shown(column: number, row: number): string | null {
    const raw = text(column, row);
    if (raw === null) return null;
    const c = columns[column];
    const format = numberFormats[column];
    if (format && c.float) {
      const chunk = chunkOf(row);
      const v = c.float(table.batches[chunk].data.children[column], row - starts[chunk]);
      return Number.isFinite(v) ? format.format(v) : raw;
    }
    if (c.decimal) {
      const [whole, fraction] = raw.split('.');
      const grouped = whole.replace(/\B(?=(\d{3})+(?!\d))/g, groupSign);
      return fraction === undefined ? grouped : `${grouped}${decimalSign}${fraction}`;
    }
    return raw;
  }

  /** the value in full (null for NULL): what is copied and opened */
  function valueOf(column: number, row: number): string | null {
    const full = columns[column].full;
    if (!full) return text(column, row);
    const chunk = chunkOf(row);
    return full(table.batches[chunk].data.children[column], row - starts[chunk]);
  }
  /** the value in full, for its tooltip */
  function fullText(column: number, row: number): string {
    return valueOf(column, row) ?? 'NULL';
  }

  // Sorting and filtering on the server: when the page hasn't all the rows of a query's result, they would only
  // look through the rows loaded, so the query runs again, filtered and sorted, and its rows are the ones shown.
  // Once a result is that, it stays so (a filter that keeps few rows has all of them, and is still the server's).
  const server = $derived(!!onrefine && (refined || !done));
  function askServer() {
    if (!server) return;
    const columnsIn = filterColumn >= 0 && filterColumn < columns.length ? [filterColumn] : kept;
    const spec: RefineSpec = {
      filter: filter ? { text: filter, columns: columnsIn.map((ci) => columns[ci].name) } : null,
      sort: sort && sort.column < columns.length ? { column: columns[sort.column].name, descending: sort.descending } : null,
    };
    if (grid) grid.scrollTop = 0;
    onrefine!(spec.filter || spec.sort ? spec : null);
  }

  // Sorting, in the page: the rows loaded so far, by one column; NULL last either way. `order` maps the row
  // shown at a place to the row of the result.
  let sort = $state<{ column: number; descending: boolean } | null>(null);
  const sortOrder = $derived.by((): number[] | null => {
    if (server || !sort || sort.column >= columns.length) return null;
    const { column, descending } = sort;
    const c = columns[column];
    const keys: Array<number | string | null> = new Array(rowCount);
    table.batches.forEach((batch, chunk) => {
      const data = batch.data.children[column];
      for (let i = 0; i < batch.numRows; i++) {
        let key: number | string | null = null;
        if (data.getValid(i)) {
          if (c.float) key = c.float(data, i);
          else {
            const t = c.text(data, i);
            const n = c.numeric && t !== null ? Number(t) : NaN;
            key = Number.isNaN(n) ? t : n;
          }
        }
        keys[starts[chunk] + i] = key;
      }
    });
    const by = descending ? -1 : 1;
    return Array.from({ length: rowCount }, (_, i) => i).sort((a, b) => {
      const x = keys[a];
      const y = keys[b];
      if (x === null || y === null) return x === y ? a - b : x === null ? 1 : -1;
      const d = x < y ? -1 : x > y ? 1 : 0;
      return d === 0 ? a - b : d * by;
    });
  });
  // the column whose profile shows under the table
  let profiled = $state<number | null>(null);

  // Filtering, in the page too: the rows loaded whose text has the words typed in it, in any column or the one
  // picked; case aside, NULL never matches. The typing settles for a moment before the rows are looked through.
  let filterTyped = $state('');
  let filter = $state('');
  let filterColumn = $state(-1);
  let filterTimer: ReturnType<typeof setTimeout> | undefined;
  function typeFilter(value: string) {
    filterTyped = value;
    clearTimeout(filterTimer);
    // the server runs the query again for each: the typing settles for longer first
    filterTimer = setTimeout(() => setFilter(value), value ? (server ? 450 : 150) : 0);
  }
  function setFilter(value: string) {
    clearTimeout(filterTimer);
    filterTyped = value;
    const next = value.trim().toLowerCase();
    const changed = next !== filter;
    filter = next;
    selected = null;
    if (grid) grid.scrollTop = 0;
    if (changed) askServer();
  }
  const filtering = $derived(filter !== '');
  const order = $derived.by((): number[] | null => {
    if (server) return null;
    if (!filter) return sortOrder;
    const wanted = filterColumn >= 0 && filterColumn < columns.length ? [filterColumn] : kept;
    const keep = new Uint8Array(rowCount);
    table.batches.forEach((batch, chunk) => {
      const at = starts[chunk];
      for (const ci of wanted) {
        const data = batch.data.children[ci];
        const c = columns[ci];
        for (let i = 0; i < batch.numRows; i++) {
          if (keep[at + i] || !data.getValid(i)) continue;
          const t = c.text(data, i);
          if (t !== null && t.toLowerCase().includes(filter)) keep[at + i] = 1;
        }
      }
    });
    const out: number[] = [];
    if (sortOrder) for (const r of sortOrder) keep[r] && out.push(r);
    else for (let r = 0; r < rowCount; r++) if (keep[r]) out.push(r);
    return out;
  });
  // the rows shown: all those loaded, or the ones the filter keeps
  const shownCount = $derived(order ? order.length : rowCount);
  /** the row of the result shown at place `at` */
  const rowAt = (at: number) => (order ? order[at] : at);
  /** none, then up, then down, then none again */
  function sortBy(column: number) {
    selected = null;
    if (sort?.column !== column) sort = { column, descending: false };
    else if (!sort.descending) sort = { column, descending: true };
    else sort = null;
    askServer();
  }

  // widths from the head and the first rows, in px; or as dragged by the header's edge, by column name, so a run
  // again keeps them
  let customWidths = $state<Record<string, number>>({});
  function measure(ci: number, rows: number, most: number): number {
    const c = columns[ci];
    // the name, the sort arrow, and the profile button beside it
    let longest = Math.max(c.name.length + (sort?.column === ci ? 2 : 0), c.type.length * 0.85) + 3;
    for (let r = 0; r < rows; r++) longest = Math.max(longest, (shown(ci, r) ?? 'NULL').length);
    return Math.round(Math.min(most, Math.max(72, longest * 7.6 + 26)));
  }
  const autoWidths = $derived(columns.map((_, ci) => measure(ci, Math.min(rowCount, 200), 380)));
  const widths = $derived(columns.map((c, ci) => (isHidden(ci) ? 0 : (customWidths[c.name] ?? autoWidths[ci]))));
  let widthDrag: { x: number; from: number; name: string } | null = null;
  function gripDown(e: PointerEvent, ci: number) {
    if (e.button !== 0) return;
    e.preventDefault();
    e.stopPropagation();
    widthDrag = { x: e.clientX, from: widths[ci], name: columns[ci].name };
    (e.currentTarget as HTMLElement).setPointerCapture(e.pointerId);
  }
  function gripMove(e: PointerEvent) {
    if (widthDrag) customWidths[widthDrag.name] = Math.round(Math.max(48, Math.min(1200, widthDrag.from + e.clientX - widthDrag.x)));
  }
  /** a double-click on the edge: as wide as the loaded values need (up to 2,000 rows looked at), at most 900 px */
  function fitWidth(ci: number) {
    customWidths[columns[ci].name] = measure(ci, Math.min(rowCount, 2000), 900);
  }

  // The cell picked with a click or the arrows (its place, not its row of the result): ⌘C copies its value, Enter
  // opens it in full under the table.
  let selected = $state<{ at: number; column: number } | null>(null);
  // the other corner of a range picked with Shift (a click, or the arrows); null: the one cell
  let extent = $state<{ at: number; column: number } | null>(null);
  let opened = $state(false);
  let copied = $state(false);
  let grid = $state<HTMLDivElement>();
  const picked = $derived(selected && selected.at < shownCount && selected.column < columns.length ? selected : null);
  function pick(at: number, column: number) {
    selected = { at, column };
    extent = null;
    reveal(at, column);
  }
  function extend(at: number, column: number) {
    if (!picked) return pick(at, column);
    extent = { at, column };
    reveal(at, column);
  }
  /** The range picked, corners in order; null for one cell or none. */
  const range = $derived.by(() => {
    if (!picked || !extent || extent.at >= shownCount || extent.column >= columns.length) return null;
    if (extent.at === picked.at && extent.column === picked.column) return null;
    return {
      top: Math.min(picked.at, extent.at),
      bottom: Math.max(picked.at, extent.at),
      left: Math.min(picked.column, extent.column),
      right: Math.max(picked.column, extent.column),
    };
  });
  const inRange = (at: number, column: number) =>
    !!range && at >= range.top && at <= range.bottom && column >= range.left && column <= range.right;
  /** The values of places `top` to `bottom` and columns `left` to `right`: rows of text, NULL as null. */
  function block(top: number, bottom: number, left: number, right: number): (string | null)[][] {
    const out: (string | null)[][] = [];
    for (let at = top; at <= bottom; at++) {
      const r = rowAt(at);
      const row: (string | null)[] = [];
      for (let c = left; c <= right; c++) if (!isHidden(c)) row.push(valueOf(c, r));
      out.push(row);
    }
    return out;
  }
  // the most rows Copy table puts on the clipboard
  const MAX_COPY_ROWS = 100_000;
  let copyNote = $state<string | null>(null);
  let copyMenu = $state<HTMLDetailsElement>();
  async function copyText(text: string, note: string) {
    try {
      await toClipboard(text);
      copyNote = note;
    } catch {
      copyNote = "The browser didn't allow the copy";
    }
    setTimeout(() => (copyNote = null), 2000);
  }
  let columnsMenu = $state<HTMLDetailsElement>();
  // the Columns menu, as the Copy menu: closes on a click elsewhere or Escape
  $effect(() => {
    const menu = columnsMenu;
    if (!menu) return;
    const away = (e: Event) => {
      if (menu.open && !menu.contains(e.target as Node)) menu.open = false;
    };
    const key = (e: KeyboardEvent) => {
      if (e.key === 'Escape' && menu.open) {
        e.stopPropagation();
        menu.open = false;
      }
    };
    window.addEventListener('pointerdown', away);
    menu.addEventListener('keydown', key);
    return () => {
      window.removeEventListener('pointerdown', away);
      menu.removeEventListener('keydown', key);
    };
  });
  // the Copy menu closes on a click elsewhere or Escape
  $effect(() => {
    const menu = copyMenu;
    if (!menu) return;
    const away = (e: Event) => {
      if (menu.open && !menu.contains(e.target as Node)) menu.open = false;
    };
    const key = (e: KeyboardEvent) => {
      if (e.key === 'Escape' && menu.open) {
        e.stopPropagation();
        menu.open = false;
      }
    };
    window.addEventListener('pointerdown', away);
    menu.addEventListener('keydown', key);
    return () => {
      window.removeEventListener('pointerdown', away);
      menu.removeEventListener('keydown', key);
    };
  });
  /** Copies the rows shown (sorted and filtered as they are), with the column names, as TSV or a Markdown table. */
  function copyTable(as: 'tsv' | 'markdown') {
    if (copyMenu) copyMenu.open = false;
    const n = Math.min(shownCount, MAX_COPY_ROWS);
    const names = kept.map((ci) => columns[ci].name);
    const rows = block(0, n - 1, 0, columns.length - 1);
    const text = as === 'tsv' ? tsv([names, ...rows]) : markdownTable(names, rows);
    const cut = shownCount > n ? ` (the first ${fmt.format(n)})` : '';
    copyText(text, `Copied ${fmt.format(n)} ${n === 1 ? 'row' : 'rows'}${cut} as ${as === 'tsv' ? 'tab-separated text' : 'a Markdown table'}`);
  }
  /** Scrolls the grid so a cell is in view, below the head and right of the row numbers. */
  function reveal(at: number, column: number) {
    if (!grid) return;
    if (!proportional) {
      const top = at * ROW;
      const view = grid.clientHeight - HEAD;
      if (top < grid.scrollTop) grid.scrollTop = top;
      else if (top + ROW > grid.scrollTop + view) grid.scrollTop = top + ROW - view;
    }
    const view = grid.clientWidth - numberWidth;
    if (lefts[column] < grid.scrollLeft) grid.scrollLeft = lefts[column];
    else if (lefts[column + 1] > grid.scrollLeft + view) grid.scrollLeft = lefts[column + 1] - view;
  }
  async function copy() {
    if (!picked) return;
    if (range) {
      const rows = block(range.top, range.bottom, range.left, range.right);
      copyText(tsv(rows), `Copied ${rows.length} × ${rows[0]?.length ?? 0} cells`);
      return;
    }
    try {
      await toClipboard(valueOf(picked.column, rowAt(picked.at)) ?? '');
      copied = true;
      setTimeout(() => (copied = false), 1500);
    } catch {
      copied = false;
    }
  }
  function gridKeys(e: KeyboardEvent) {
    if (!picked) return;
    const mod = e.metaKey || e.ctrlKey;
    if (mod && e.key.toLowerCase() === 'c' && !window.getSelection()?.toString()) {
      e.preventDefault();
      copy();
      return;
    }
    if (mod || e.altKey) return;
    const { at, column } = picked;
    const move: Record<string, [number, number]> = { ArrowUp: [-1, 0], ArrowDown: [1, 0], ArrowLeft: [0, -1], ArrowRight: [0, 1] };
    if (move[e.key]) {
      e.preventDefault();
      const [dr, dc] = move[e.key];
      const from = e.shiftKey && extent ? extent : { at, column };
      const to = [Math.max(0, Math.min(shownCount - 1, from.at + dr)), stepColumn(from.column, dc)] as const;
      if (e.shiftKey) extend(...to);
      else pick(...to);
    } else if (e.key === 'Enter') {
      e.preventDefault();
      opened = true;
    } else if (e.key === 'Escape') {
      e.preventDefault();
      if (opened) opened = false;
      else if (extent) extent = null;
      else selected = null;
    }
  }
  /** The opened value: JSON (and lists of numbers or text written as JSON) pretty-printed, anything else as it is. */
  const openedText = $derived.by(() => {
    if (!picked || !opened) return '';
    const v = valueOf(picked.column, rowAt(picked.at));
    if (v === null) return 'NULL';
    if (/^\s*[[{]/.test(v)) {
      try {
        return JSON.stringify(JSON.parse(v), null, 2);
      } catch {
        // a STRUCT or a MAP as PintailDB writes them isn't JSON: as it is
      }
    }
    return v;
  });
  const fmt = new Intl.NumberFormat();
  const numberWidth = $derived(Math.max(44, fmt.format(rowCount).length * 8 + 22));
  // where each column starts, after the row numbers
  const lefts = $derived.by(() => {
    const out = [0];
    for (const w of widths) out.push(out[out.length - 1] + w);
    return out;
  });
  const totalWidth = $derived(numberWidth + lefts[lefts.length - 1]);
  // the columns in view, and a few either side
  const firstColumn = $derived.by(() => {
    let c = 0;
    while (c < widths.length && lefts[c + 1] <= scrollLeft) c++;
    return Math.max(0, c - OVERSCAN_COLUMNS);
  });
  const lastColumn = $derived.by(() => {
    let c = firstColumn;
    while (c < widths.length && lefts[c] < scrollLeft + viewWidth) c++;
    return Math.min(widths.length, c + OVERSCAN_COLUMNS);
  });
  const shownColumns = $derived(Array.from({ length: lastColumn - firstColumn }, (_, i) => firstColumn + i).filter((ci) => !isHidden(ci)));
  // the height that shows every row
  const fit = $derived(HEAD + Math.max(shownCount, 1) * ROW + 2);
  const height = $derived(Math.min(fit, chosen ?? DEFAULT_HEIGHT));
  // the tallest the handle makes it: every row, but no taller than the window
  const tallest = () => Math.max(MIN_HEIGHT, Math.min(fit, window.innerHeight - 120));
  const resizable = $derived(fit > MIN_HEIGHT);
  function resize(to: number) {
    chosen = Math.round(Math.max(MIN_HEIGHT, Math.min(tallest(), to)));
  }
  let drag: { y: number; from: number } | null = null;
  function handleDown(e: PointerEvent) {
    if (e.button !== 0) return;
    e.preventDefault();
    drag = { y: e.clientY, from: height };
    (e.currentTarget as HTMLElement).setPointerCapture(e.pointerId);
  }
  function handleMove(e: PointerEvent) {
    if (drag) resize(drag.from + e.clientY - drag.y);
  }
  function handleKeys(e: KeyboardEvent) {
    const to = e.key === 'ArrowDown' ? height + 3 * ROW : e.key === 'ArrowUp' ? height - 3 * ROW : e.key === 'Home' ? MIN_HEIGHT : e.key === 'End' ? tallest() : null;
    if (to === null) return;
    e.preventDefault();
    resize(to);
  }
  const bodyHeight = $derived(Math.min(shownCount * ROW, MAX_SCROLL));
  // the row at the top of the view, fractional; one pixel a pixel until the rows outgrow MAX_SCROLL
  const topRow = $derived.by(() => {
    if (shownCount * ROW <= MAX_SCROLL) return scrollTop / ROW;
    const view = height - HEAD;
    const range = Math.max(1, bodyHeight + HEAD - height);
    return Math.min(1, scrollTop / range) * Math.max(0, shownCount - view / ROW);
  });
  const first = $derived(Math.max(0, Math.floor(topRow) - OVERSCAN));
  const last = $derived(Math.min(shownCount, Math.ceil(topRow + height / ROW) + OVERSCAN));
  // where the first drawn row goes, so that row topRow sits at the top of the view
  const offset = $derived(scrollTop - (topRow - first) * ROW);
  const visible = $derived(Array.from({ length: Math.max(0, last - first) }, (_, i) => first + i));

  // columns cut off at either edge: a shadow there says there is more, and the cell says how many to the right
  const moreLeft = $derived(scrollLeft > 0);
  $effect(() => {
    const edge = scrollLeft + viewWidth - numberWidth + 1;
    let n = 0;
    for (let c = lefts.length - 2; c >= 0 && lefts[c + 1] > edge; c--) if (!isHidden(c)) n++;
    hiddenRight = n;
  });

  const proportional = $derived(shownCount * ROW > MAX_SCROLL);
  $effect(() => {
    // a filter looks through the rows loaded: more are asked for with the button, not by scrolling, which could
    // read the whole result looking for rows that match
    if (done || loading || (filtering && !server) || last < rowCount - 400) return;
    if (proportional && !scrolled) return;
    scrolled = false;
    onmore();
  });
</script>

<div class="wrap" class:full={!!lead}>
{#if rowCount > 0 || lead || trail}
  <div class="bar">
  {@render lead?.()}
  {#if rowCount > 1 || filtering}
  <div class="filter" role="search">
    <svg class="glass" viewBox="0 0 16 16" width="15" height="15" aria-hidden="true"><circle cx="7" cy="7" r="4.5" fill="none" stroke="currentColor" stroke-width="1.5" /><path d="M10.5 10.5 14 14" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" /></svg>
    <input
      type="search"
      placeholder="Filter rows"
      aria-label="Filter the rows loaded"
      value={filterTyped}
      oninput={(e) => typeFilter(e.currentTarget.value)}
      onkeydown={(e) => {
        if (e.key === 'Escape' && filterTyped) {
          e.preventDefault();
          e.stopPropagation();
          setFilter('');
        } else if (e.key === 'Enter') {
          e.preventDefault();
          setFilter(filterTyped);
        }
      }} />
    <span class="divide" aria-hidden="true"></span>
    <select aria-label="Filter in" value={filterColumn} onchange={(e) => ((filterColumn = Number(e.currentTarget.value)), (selected = null), filter && askServer())}>
      <option value={-1}>in any column</option>
      {#each columns as c, i (i)}<option value={i}>in {c.name}</option>{/each}
    </select>
  </div>
  {/if}
  <div class="actions">
  {#if copyNote}<span class="copied" role="status">{copyNote}</span>{/if}
  {#if rowCount > 0}
  <details class="copy columns" bind:this={columnsMenu}>
    <summary class="tool" title="Columns" aria-label={hiddenCount ? `Columns, ${hiddenCount} hidden` : 'Columns'}
      ><svg viewBox="0 0 16 16" width="15" height="15" aria-hidden="true"><rect x="2" y="2.5" width="12" height="11" rx="1.5" fill="none" stroke="currentColor" stroke-width="1.4" /><path d="M6 2.5v11M10 2.5v11" stroke="currentColor" stroke-width="1.4" /></svg><span class="sr-only">Columns</span>{#if hiddenCount}<span class="hid">{hiddenCount} hidden</span>{/if}</summary>
    <div class="menu" role="group" aria-label="Columns shown">
      {#if columns.length > 5}
        <label class="find"
          ><svg viewBox="0 0 16 16" width="13" height="13" aria-hidden="true"><circle cx="7" cy="7" r="4.5" fill="none" stroke="currentColor" stroke-width="1.5" /><path d="M10.5 10.5 14 14" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" /></svg
          ><input type="search" placeholder="Find a column" aria-label="Find a column" bind:value={findColumn} /></label>
      {/if}
      {#each columns as c, ci (ci)}
        {#if !findColumn.trim() || c.name.toLowerCase().includes(findColumn.trim().toLowerCase())}
          <label class="col" class:off={isHidden(ci)}><input type="checkbox" checked={!isHidden(ci)} disabled={!isHidden(ci) && kept.length === 1} onchange={(e) => setHidden(c.name, !e.currentTarget.checked)} /> <span>{c.name}</span><span class="type">{c.type}</span></label>
        {/if}
      {/each}
      <div class="foot">
        {#if hiddenCount}<button type="button" class="all" onclick={() => onhidden?.([])}>Show all</button>{/if}
        <span>{hiddenCount ? `${hiddenCount} of ${columns.length} hidden` : `${columns.length} ${columns.length === 1 ? 'column' : 'columns'}`}</span>
      </div>
      <p>Hidden columns aren't shown, copied, filtered on or put in a report; the notebook keeps which.</p>
    </div>
  </details>
  <span class="divider" aria-hidden="true"></span>
  <details class="copy" bind:this={copyMenu}>
    <summary class="tool" title="Copy"
      ><svg viewBox="0 0 16 16" width="15" height="15" aria-hidden="true"><rect x="5" y="5" width="8.5" height="8.5" rx="1.5" fill="none" stroke="currentColor" stroke-width="1.4" /><path d="M3 10.5V3.5A1 1 0 0 1 4 2.5h6.5" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" /></svg><span class="sr-only">Copy</span><svg class="caret" viewBox="0 0 10 10" width="9" height="9" aria-hidden="true"><path d="M2 3.5 5 6.5 8 3.5" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" /></svg></summary>
    <div class="menu">
      <button type="button" onclick={() => copyTable('tsv')}>Tab-separated text<span class="why">for a spreadsheet</span></button>
      <button type="button" onclick={() => copyTable('markdown')}>Markdown table<span class="why">for a doc</span></button>
      <p>The {filtering ? `${fmt.format(shownCount)} rows the filter keeps` : done ? 'rows' : 'rows loaded so far'}{shownCount > MAX_COPY_ROWS ? ` (the first ${fmt.format(MAX_COPY_ROWS)})` : ''}, {kept.length} shown {kept.length === 1 ? 'column' : 'columns'}, with their names. Shift+click or Shift+arrows pick cells; ⌘/Ctrl+C copies them.</p>
    </div>
  </details>
  {/if}
  {@render trail?.()}
  </div>
  </div>
{/if}
<!-- the rows shown wait for the query run again: dimmed until its rows come -->
<div class="frame" class:refining aria-busy={refining}>
<!-- the table scrolls itself: it takes focus so the keyboard can scroll it (arrows, Page Up/Down, Home/End), and
     moves the picked cell with the arrows; its cells are picked with a click and need no focus of their own -->
<!-- svelte-ignore a11y_no_noninteractive_tabindex, a11y_no_noninteractive_element_interactions -->
<div
  class="grid"
  style:height="{height}px"
  bind:this={grid}
  bind:clientWidth={viewWidth}
  onkeydown={gridKeys}
  onscroll={(e) => {
    const grid = e.currentTarget as HTMLElement;
    if (grid.scrollTop !== scrollTop) scrolled = true;
    scrollTop = grid.scrollTop;
    scrollLeft = grid.scrollLeft;
  }}
  role="table" aria-label={label} aria-rowcount={shownCount + 1} aria-colcount={columns.length + 1} tabindex="0">
  <div class="inner" style:width="{totalWidth}px" style:height="{HEAD + bodyHeight}px">
    <div class="head" style:height="{HEAD}px" role="row" aria-rowindex="1">
      <div class="num" style:width="{numberWidth}px" role="columnheader" aria-colindex="1"><span class="sr">Row</span></div>
      <div class="gap" style:width="{lefts[firstColumn]}px"></div>
      {#each shownColumns as ci (ci)}
        {@const c = columns[ci]}
        {@const sorted = sort?.column === ci ? (sort.descending ? 'descending' : 'ascending') : 'none'}
        <div class="th" class:right={c.numeric} style:width="{widths[ci]}px" role="columnheader" aria-colindex={ci + 2} aria-sort={sorted}>
          <button
            type="button"
            class="sortby"
            title="{c.name} {c.type} · sort {server ? 'all the rows: the query runs again' : 'the loaded rows'} ({sorted === 'none' ? 'up' : sorted === 'ascending' ? 'down' : 'back to the order of the result'})"
            onclick={() => sortBy(ci)}>
            <span class="name">{#if sorted !== 'none'}<span class="arrow" aria-hidden="true">{sorted === 'ascending' ? '↑' : '↓'}</span>{/if}{c.name}</span><span class="type">{c.type}</span>
          </button>
          <button
            type="button"
            class="prof"
            class:on={profiled === ci}
            aria-label="Profile of {c.name}"
            aria-pressed={profiled === ci}
            title="Profile: NULLs, distinct values, min, max, how the values spread"
            onclick={() => (profiled = profiled === ci ? null : ci)}><svg viewBox="0 0 12 12" width="12" height="12" aria-hidden="true"><path d="M1.5 11V7M4.5 11V3M7.5 11V5.5M10.5 11V8.5" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" /></svg></button>
          <!-- svelte-ignore a11y_no_static_element_interactions -->
          <div
            class="grip"
            title="Drag to resize · double-click to fit"
            onpointerdown={(e) => gripDown(e, ci)}
            onpointermove={gripMove}
            onpointerup={() => (widthDrag = null)}
            onpointercancel={() => (widthDrag = null)}
            ondblclick={() => fitWidth(ci)}></div>
        </div>
      {/each}
    </div>
    <div class="rows" style:transform="translateY({offset}px)">
      {#each visible as at (at)}
        {@const r = rowAt(at)}
        <div class="row" role="row" aria-rowindex={at + 2} style:height="{ROW}px">
          <!-- the row's number in the result, which a sort keeps -->
          <div class="num" style:width="{numberWidth}px" role="rowheader" aria-colindex="1">{fmt.format(r + 1)}</div>
          <div class="gap" style:width="{lefts[firstColumn]}px"></div>
          {#each shownColumns as ci (ci)}
            {@const c = columns[ci]}
            {@const value = shown(ci, r)}
            {@const on = picked?.at === at && picked.column === ci}
            <!-- svelte-ignore a11y_click_events_have_key_events, a11y_interactive_supports_focus -->
            <div
              class="td"
              class:right={c.numeric}
              class:null={value === null}
              class:picked={on}
              class:inrange={inRange(at, ci)}
              style:width="{widths[ci]}px"
              role="cell"
              aria-colindex={ci + 2}
              title={c.full || c.decimal ? fullText(ci, r) : (value ?? 'NULL')}
              onmousedown={(e) => {
                // Shift picks a range of cells, not the text of the page
                if (e.shiftKey) e.preventDefault();
              }}
              onclick={(e) => (e.shiftKey ? extend(at, ci) : pick(at, ci))}
              ondblclick={() => ((selected = { at, column: ci }), (opened = true))}>
              {value ?? 'NULL'}
            </div>
          {/each}
        </div>
      {/each}
    </div>
  </div>
</div>
<div class="edge left" class:on={moreLeft} style:left="{numberWidth + 1}px"></div>
<div class="edge right" class:on={hiddenRight > 0}></div>
</div>
{#if resizable}
  <!-- svelte-ignore a11y_no_noninteractive_tabindex, a11y_no_noninteractive_element_interactions -->
  <div
    class="handle"
    role="separator"
    aria-orientation="horizontal"
    aria-label="Table height"
    aria-valuemin={MIN_HEIGHT}
    aria-valuemax={fit}
    aria-valuenow={height}
    tabindex="0"
    title="Drag to resize · double-click to fit the rows"
    onpointerdown={handleDown}
    onpointermove={handleMove}
    onpointerup={() => (drag = null)}
    onpointercancel={() => (drag = null)}
    ondblclick={() => resize(height >= tallest() ? DEFAULT_HEIGHT : tallest())}
    onkeydown={handleKeys}></div>
{/if}
</div>
{#if server && (filtering || sort || refining || refineNote)}
  <div class="more" role="status">
    {#if refining}
      <span class="spin" aria-hidden="true"></span> {filtering || sort ? 'Filtering and sorting all the rows: the query runs again…' : 'Reading the rows again…'}
    {:else if refineNote}
      <span class="bad">{refineNote}</span>
    {:else}
      {#if filtering}{done ? fmt.format(rowCount) : `${fmt.format(rowCount)} so far of the`} {rowCount === 1 && done ? 'row' : 'rows'} of the result {rowCount === 1 && done ? 'has' : 'have'} “{filterTyped.trim()}”{filterColumn >= 0 && filterColumn < columns.length ? ` in ${columns[filterColumn].name}` : ''}{sort && sort.column < columns.length ? `, sorted by ${columns[sort.column].name} ${sort.descending ? '↓' : '↑'}` : ''}{:else if sort && sort.column < columns.length}All the rows of the result, sorted by {columns[sort.column].name} {sort.descending ? '↓' : '↑'}{/if}: the query ran again, filtered and sorted.
    {/if}
    {#if filtering}<button type="button" onclick={() => setFilter('')}>Clear filter</button>{/if}
    {#if sort}<button type="button" onclick={() => ((sort = null), (selected = null), askServer())}>Clear sort</button>{/if}
  </div>
{:else if filtering}
  <div class="more" role="status">
    {fmt.format(shownCount)} of {done ? `the ${fmt.format(rowCount)} rows` : `the ${fmt.format(rowCount)} rows loaded so far`} {shownCount === 1 ? 'has' : 'have'} “{filterTyped.trim()}”{filterColumn >= 0 && filterColumn < columns.length ? ` in ${columns[filterColumn].name}` : ''}.
    {#if !done}<button type="button" onclick={onmore} disabled={loading}>{loading ? 'Loading…' : 'Load more'}</button>{/if}
    <button type="button" onclick={() => setFilter('')}>Clear filter</button>
  </div>
{/if}
{#if !server && sort && sortOrder}
  <div class="more" role="status">
    Sorted by {columns[sort.column].name} {sort.descending ? '↓' : '↑'} in the page, {done ? `all ${fmt.format(rowCount)} rows` : `the ${fmt.format(rowCount)} rows loaded so far`}.
    <button type="button" onclick={() => ((sort = null), (selected = null))}>Clear sort</button>
  </div>
{/if}
{#if picked}
  <div class="more pick" aria-live="polite">
    {#if copied}Copied.{:else if range}{range.bottom - range.top + 1} {range.bottom === range.top ? 'row' : 'rows'} × {range.right - range.left + 1} {range.right === range.left ? 'column' : 'columns'} · ⌘/Ctrl+C copies them, tab-separated · Esc{:else}{columns[picked.column].name}, row {fmt.format(rowAt(picked.at) + 1)} · ⌘/Ctrl+C copies · Shift+click picks a range · Enter opens · Esc{/if}
  </div>
{/if}
{#if profiled !== null && profiled < columns.length}
  <ColumnProfile
    p={profile(table, profiled, columns[profiled], filtering ? order : null)}
    column={columns[profiled]}
    of={filtering ? `of the ${fmt.format(shownCount)} rows the filter keeps` : done ? `of all ${fmt.format(rowCount)} rows` : `of the ${fmt.format(rowCount)} rows loaded so far`}
    onclose={() => (profiled = null)} />
{/if}
{#if picked && opened && !range}
  <div class="value" role="region" aria-label="The value of {columns[picked.column].name}, row {rowAt(picked.at) + 1}">
    <div class="vhead">
      <b>{columns[picked.column].name}</b><span class="type">{columns[picked.column].type}</span><span>row {fmt.format(rowAt(picked.at) + 1)}</span>
      <span class="sp"></span>
      <button type="button" onclick={copy}>{copied ? 'Copied' : 'Copy'}</button>
      <button type="button" aria-label="Close the value" onclick={() => ((opened = false), grid?.focus())}>✕</button>
    </div>
    <!-- a long value scrolls: it takes focus so the keyboard can scroll it -->
    <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
    <pre tabindex="0" class:null={openedText === 'NULL'}>{openedText}</pre>
  </div>
{/if}
{#if !done && proportional && !filtering}
  <div class="more">
    {fmt.format(rowCount)} rows loaded; scroll down or ask for more.
    <button type="button" onclick={onmore} disabled={loading}>{loading ? 'Loading…' : 'Load more'}</button>
  </div>
{/if}

<style>
  .more .spin { display: inline-block; width: 11px; height: 11px; border: 2px solid var(--line); border-top-color: var(--ink); border-radius: 50%; animation: spin 0.8s linear infinite; vertical-align: -1px; }
  @keyframes spin { to { transform: rotate(360deg); } }
  @media (prefers-reduced-motion: reduce) { .more .spin { animation: none; } }
  .more .bad { color: var(--err); }
  .frame.refining .grid { opacity: 0.5; transition: opacity 0.15s; }
  .wrap { width: fit-content; max-width: 100%; min-width: min(100%, 420px); }
  /* with the cell's tabs in its bar, the bar spans the cell; the table under it stays as wide as its columns */
  .wrap.full { width: auto; }
  .bar { display: flex; align-items: center; gap: 6px 10px; margin-bottom: 8px; flex-wrap: wrap; }
  /* Columns, Copy and Export keep together at the right, also when the bar wraps */
  .actions { display: flex; align-items: center; gap: 2px; margin-left: auto; }
  .copied { color: var(--mute); font-size: 12.5px; }
  .copy { position: relative; }
  .copy .menu button:focus-visible, .prof:focus-visible { outline: 2px solid var(--acc); outline-offset: 1px; }
  .copy[open] { z-index: 6; }
  /* the count of hidden columns: a blue pill on the button */
  .columns .hid { font: 600 11px Inter, system-ui, sans-serif; color: var(--bg); background: var(--cell-on-bar); border-radius: 9px; padding: 1px 6px; }
  .divider { width: 1px; height: 20px; background: var(--line); margin: 0 4px; }
  .columns .menu { max-height: 360px; overflow: auto; width: 280px; }
  .columns .find { display: flex; align-items: center; gap: 6px; height: 30px; border: 1px solid var(--line); border-radius: 7px; padding: 0 8px; margin: 2px 2px 4px; color: var(--mute); }
  .columns .find input { flex: 1; min-width: 0; border: 0; outline: none; background: none; color: var(--ink); font: 13px Inter, system-ui, sans-serif; }
  .columns .find:focus-within { border-color: var(--acc); }
  .columns .col { display: flex; align-items: center; gap: 8px; padding: 6px 8px; font-size: 13px; cursor: pointer; border-radius: 6px; }
  .columns .col:hover { background: var(--active); }
  .columns .col input { accent-color: var(--cell-on-bar); }
  .columns .col span:first-of-type { flex: 1; min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .columns .col.off span:first-of-type { color: var(--mute); text-decoration: line-through; }
  .columns .type { font: 11px var(--mono); color: var(--type); }
  .columns .col input:focus-visible { outline: 2px solid var(--acc); outline-offset: 1px; }
  .columns .foot { display: flex; align-items: center; justify-content: space-between; gap: 8px; border-top: 1px solid var(--line); margin-top: 4px; padding: 4px 4px 0; font-size: 12px; color: var(--mute); }
  .columns .foot span { margin-left: auto; padding: 4px 6px; }
  .copy .menu .all { width: auto; color: var(--acc); font-weight: 500; font-size: 12.5px; padding: 4px 6px; }
  .copy .menu { position: absolute; right: 0; top: calc(100% + 4px); z-index: 5; width: 280px; background: var(--bg); border: 1px solid var(--line); border-radius: 10px; padding: 4px; box-shadow: 0 8px 28px rgb(0 0 0 / 0.12); }
  .copy .menu button { display: flex; align-items: center; justify-content: space-between; gap: 8px; width: 100%; text-align: left; border: 0; background: none; color: var(--ink); font: 13px Inter, system-ui, sans-serif; padding: 8px 10px; border-radius: 6px; cursor: pointer; }
  .copy .menu button:hover { background: var(--active); }
  .copy .menu .why { font-size: 11.5px; color: var(--mute); }
  .copy .menu p { margin: 4px 10px 6px; font-size: 11.5px; line-height: 1.45; color: var(--mute); }
  .prof { position: absolute; top: 5px; right: 8px; z-index: 1; width: 18px; height: 18px; display: grid; place-items: center; border: 0; border-radius: 4px; padding: 0; background: none; color: var(--mute); opacity: 0.45; cursor: pointer; }
  .th:hover .prof, .prof:focus-visible { opacity: 1; }
  .prof:hover { background: var(--active); color: var(--ink); }
  .prof.on { opacity: 1; color: var(--cell-on-bar); }
  .td.inrange { background: var(--cell-on-tint); }
  /* one box: the glass, what to find, and where */
  .filter { display: flex; align-items: center; flex: 1 1 180px; max-width: 360px; min-width: 180px; height: 32px; border: 1px solid var(--line); border-radius: 8px; background: var(--bg); overflow: hidden; }
  .filter:focus-within { border-color: var(--acc); box-shadow: 0 0 0 2px var(--cell-on-cursor-line); }
  .filter .glass { flex: none; margin: 0 6px 0 10px; color: var(--mute); }
  .filter input { flex: 1; min-width: 72px; height: 100%; border: 0; outline: none; background: none; font: 13px Inter, system-ui, sans-serif; color: var(--ink); padding: 0; }
  .filter .divide { width: 1px; align-self: stretch; background: var(--line); }
  .filter select { flex: 0 1 auto; height: 100%; max-width: 130px; border: 0; background: var(--panel); color: var(--mute); font: 13px Inter, system-ui, sans-serif; padding: 0 8px; cursor: pointer; }
  .filter select:focus-visible { outline: 2px solid var(--acc); outline-offset: -2px; }
  .frame { position: relative; }
  .grid { width: fit-content; max-width: 100%; overflow: auto; border: 1px solid var(--line); border-radius: 8px; position: relative; font-size: 13px; outline: none; }
  .grid:focus-visible { border-color: var(--ink); }
  .inner { position: relative; }
  .head { position: sticky; top: 0; z-index: 2; display: flex; background: var(--panel); border-bottom: 1px solid var(--line); }
  .rows { position: absolute; top: 44px; left: 0; will-change: transform; }
  .row { display: flex; border-bottom: 1px solid var(--line); }
  .row:hover { background: var(--active); }
  .th, .td, .num { flex: none; padding: 0 10px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .th { position: relative; padding: 0; border-right: 1px solid var(--line); }
  .sortby { all: unset; box-sizing: border-box; display: flex; flex-direction: column; justify-content: center; width: 100%; height: 100%; padding: 0 28px 0 10px; cursor: pointer; }
  .th.right .sortby { align-items: flex-end; }
  .sortby:hover .name { text-decoration: underline; text-decoration-color: var(--mute); }
  .sortby:focus-visible { outline: 2px solid var(--acc); outline-offset: -2px; }
  .arrow { color: var(--cell-on-bar); margin-right: 4px; }
  /* the header's right edge: drag to resize the column */
  .grip { position: absolute; top: 0; right: 0; width: 6px; height: 100%; cursor: col-resize; touch-action: none; }
  .grip:hover { background: var(--cell-on-line); }
  .td { cursor: cell; }
  .td.picked { box-shadow: inset 0 0 0 2px var(--cell-on-bar); background: var(--cell-on-tint); }
  .value { margin-top: 6px; border: 1px solid var(--line); border-radius: 8px; background: var(--panel); font-size: 13px; }
  .vhead { display: flex; align-items: center; gap: 8px; padding: 6px 10px; border-bottom: 1px solid var(--line); }
  .vhead .sp { flex: 1; }
  .vhead button { font: 500 13px Inter, system-ui, sans-serif; border: 1px solid var(--line); background: var(--bg); color: var(--ink); border-radius: 6px; padding: 2px 10px; cursor: pointer; }
  .value pre { margin: 0; padding: 10px 12px; max-height: 260px; overflow: auto; font: 12.5px/1.45 var(--mono); white-space: pre-wrap; overflow-wrap: anywhere; outline: none; }
  .value pre.null { color: var(--mute); font-style: italic; }
  .value pre:focus-visible { box-shadow: inset 0 0 0 2px var(--acc); }
  .pick { font-size: 12px; }
  .name { font-weight: 600; overflow: hidden; text-overflow: ellipsis; max-width: 100%; }
  .type { font: 11px var(--mono); color: var(--mute); }
  .td { line-height: 28px; font-variant-numeric: tabular-nums; border-right: 1px solid var(--line); }
  .td.right { text-align: right; }
  .td.null { color: var(--mute); font-style: italic; }
  .num { line-height: 28px; color: var(--mute); text-align: right; font-variant-numeric: tabular-nums; border-right: 1px solid var(--line); position: sticky; left: 0; background: var(--result); z-index: 1; }
  .head .num { background: var(--panel); }
  .gap { flex: none; }
  .more { display: flex; align-items: center; gap: 10px; font-size: 13px; color: var(--mute); padding: 6px 2px 0; }
  .more button { font: 500 13px Inter, system-ui, sans-serif; border: 1px solid var(--line); background: var(--bg); color: var(--ink); border-radius: 6px; padding: 3px 10px; cursor: pointer; }
  .more button:disabled { opacity: 0.5; cursor: default; }
  /* a soft shadow on an edge with columns past it */
  .edge { position: absolute; top: 1px; bottom: 1px; width: 18px; pointer-events: none; opacity: 0; transition: opacity 0.15s; z-index: 3; }
  .edge.on { opacity: 1; }
  .edge.left { background: linear-gradient(to right, light-dark(rgb(0 0 0 / 0.12), rgb(0 0 0 / 0.55)), transparent); }
  .edge.right { right: 1px; border-radius: 0 7px 7px 0; background: linear-gradient(to left, light-dark(rgb(0 0 0 / 0.12), rgb(0 0 0 / 0.55)), transparent); }
  /* the grip under the grid: drag it, or arrows when focused */
  .handle { height: 10px; margin-top: 1px; cursor: ns-resize; touch-action: none; display: grid; place-items: center; border-radius: 4px; outline: none; }
  .handle::after { content: ''; width: 36px; height: 3px; border-radius: 2px; background: var(--line); transition: background 0.12s; }
  .handle:hover::after, .handle:focus-visible::after { background: var(--mute); }
  .handle:focus-visible { box-shadow: 0 0 0 2px var(--acc); }
  @media (prefers-reduced-motion: reduce) { .edge, .handle::after { transition: none; } }
  .sr { position: absolute; width: 1px; height: 1px; overflow: hidden; clip-path: inset(50%); white-space: nowrap; }
</style>
