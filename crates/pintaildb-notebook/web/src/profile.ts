// A column's profile, worked out in the page from the rows it holds: how many are NULL, how many values differ, the
// smallest and largest, the mean of numbers, and how the values spread (a histogram of numbers, else the commonest).

import type { Table } from 'apache-arrow';
import type { Column } from './format';

/** The most values counted one by one; past it the distinct count is "at least". */
export const MAX_DISTINCT = 100_000;
/** The commonest values shown. */
export const TOP = 8;
/** The bars of a histogram. */
export const BINS = 20;

export interface Profile {
  rows: number;
  nulls: number;
  distinct: number;
  /** there are more distinct values than were counted */
  more: boolean;
  /** the smallest and largest: numbers for a number column, else the text, which orders dates and times too */
  min: number | string | null;
  max: number | string | null;
  mean: number | null;
  /** numbers with many values: equal-width bars from min to max */
  histogram: { from: number; to: number; count: number }[] | null;
  /** else the commonest values, most first, and how many rows the rest are */
  top: { value: string; count: number }[];
  other: number;
}

/** The profile of column `ci` over the rows of `table`, or only those `rows` (by their place in the table). */
export function profile(table: Table, ci: number, column: Column, rows: number[] | null = null): Profile {
  const keep = rows ? new Uint8Array(table.numRows) : null;
  if (keep && rows) for (const r of rows) keep[r] = 1;
  const counts = new Map<string, number>();
  const numbers: number[] = [];
  let total = 0;
  let nulls = 0;
  let more = false;
  let sum = 0;
  let min: number | string | null = null;
  let max: number | string | null = null;
  let at = 0;
  for (const batch of table.batches) {
    const data = batch.data.children[ci];
    for (let i = 0; i < batch.numRows; i++) {
      if (keep && !keep[at + i]) continue;
      total++;
      if (!data.getValid(i)) {
        nulls++;
        continue;
      }
      const text = column.text(data, i);
      if (text === null) {
        nulls++;
        continue;
      }
      const seen = counts.get(text);
      if (seen !== undefined) counts.set(text, seen + 1);
      else if (counts.size < MAX_DISTINCT) counts.set(text, 1);
      else more = true;
      if (column.numeric) {
        const n = column.float ? column.float(data, i) : Number(text);
        if (!Number.isFinite(n)) continue;
        numbers.push(n);
        sum += n;
        if (min === null || n < (min as number)) min = n;
        if (max === null || n > (max as number)) max = n;
      } else {
        if (min === null || text < (min as string)) min = text;
        if (max === null || text > (max as string)) max = text;
      }
    }
    at += batch.numRows;
  }
  let histogram: Profile['histogram'] = null;
  if (column.numeric && counts.size > TOP + 4 && typeof min === 'number' && typeof max === 'number' && max > min) {
    const lo = min;
    const width = (max - lo) / BINS;
    histogram = Array.from({ length: BINS }, (_, b) => ({ from: lo + b * width, to: lo + (b + 1) * width, count: 0 }));
    for (const n of numbers) histogram[Math.min(BINS - 1, Math.floor((n - lo) / width))].count++;
  }
  const top = histogram
    ? []
    : [...counts]
        .sort((a, b) => b[1] - a[1] || (a[0] < b[0] ? -1 : 1))
        .slice(0, TOP)
        .map(([value, count]) => ({ value, count }));
  const shown = top.reduce((s, t) => s + t.count, 0);
  return {
    rows: total,
    nulls,
    distinct: counts.size,
    more,
    min,
    max,
    mean: column.numeric && numbers.length ? sum / numbers.length : null,
    histogram,
    top,
    other: histogram ? 0 : total - nulls - shown,
  };
}
