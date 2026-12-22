// A result's values as text to paste: tab-separated (for spreadsheets) or a Markdown table.

/** Rows as tab-separated text, as spreadsheets paste it: a value with a tab, a line break or a quote is quoted, its
 * quotes doubled; NULL is empty. */
export function tsv(rows: (string | null)[][]): string {
  const cell = (v: string | null) => (v === null ? '' : /[\t\n\r"]/.test(v) ? `"${v.replaceAll('"', '""')}"` : v);
  return rows.map((row) => row.map(cell).join('\t')).join('\n');
}

/** A Markdown table of `names` and `rows`: `|` escaped, line breaks as spaces, NULL as NULL. */
export function markdownTable(names: string[], rows: (string | null)[][]): string {
  const cell = (v: string | null) => (v === null ? 'NULL' : v.replace(/\r?\n|\r/g, ' ').replaceAll('|', '\\|'));
  const line = (values: string[]) => `| ${values.join(' | ')} |`;
  return [line(names.map(cell)), line(names.map(() => '---')), ...rows.map((r) => line(r.map(cell)))].join('\n');
}

/** Puts `text` on the clipboard. A browser offers `navigator.clipboard` only over HTTPS and on this computer's own
 * addresses, so a page opened at another one (`--listen`) copies from a text field, as before there was one. */
export async function toClipboard(text: string): Promise<void> {
  if (navigator.clipboard) return navigator.clipboard.writeText(text);
  const focused = document.activeElement as HTMLElement | null;
  const field = document.createElement('textarea');
  field.value = text;
  field.readOnly = true;
  field.setAttribute('aria-hidden', 'true');
  field.style.cssText = 'position: fixed; top: 0; left: 0; opacity: 0';
  document.body.append(field);
  field.select();
  const copied = document.execCommand('copy');
  field.remove();
  focused?.focus({ preventScroll: true });
  if (!copied) throw new Error('the browser refused the copy');
}
