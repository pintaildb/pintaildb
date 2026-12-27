import { expect, type Locator, type Page } from '@playwright/test';
import { rmSync } from 'node:fs';
import { join } from 'node:path';

/** Forgets the Untitled notebook the server keeps, so a test starts as on a first visit. */
export function forgetState() {
  const data = process.env.NOTEBOOK_DATA;
  if (!data) throw new Error('NOTEBOOK_DATA is not set: run the tests with `npm run e2e`');
  rmSync(join(data, 'untitled.json'), { force: true });
}

/** Opens the notebook page with the server's token; each test starts on the sample Untitled notebook, with no
 * Untitled cells kept (the tests run one at a time). */
export async function open(page: Page, { fresh = true } = {}): Promise<void> {
  const url = process.env.NOTEBOOK_URL;
  if (!url) throw new Error('NOTEBOOK_URL is not set: run the tests with `npm run e2e`');
  if (fresh) forgetState();
  await page.goto(url);
  await expect(page.locator('section.cell').first()).toBeVisible();
}

export function cell(page: Page, index: number): Locator {
  return page.locator('section.cell').nth(index);
}

/** Puts `sql` in a cell's editor in place of what is there. */
export async function write(target: Locator, sql: string): Promise<void> {
  const editor = target.locator('.cm-content');
  await editor.click();
  await editor.press('ControlOrMeta+a');
  await editor.press('Delete');
  await editor.pressSequentially(sql, { delay: 0 });
}

/** Writes `sql` in the cell and runs it with its Run button; waits for it to stop running. */
export async function runIn(target: Locator, sql: string): Promise<void> {
  await write(target, sql);
  await target.getByRole('button', { name: 'Run cell' }).click();
  await expect(target.getByRole('button', { name: 'Stop the query' })).toHaveCount(0);
}

/** The text of the line above a cell's result: rows, columns, time, or the error's place. */
export function meta(target: Locator): Locator {
  return target.locator('.meta');
}

/** Puts the inputs and tables in the sidebar's Data pane and shows it (they start in a panel on the right). */
export async function dataInSidebar(page: Page): Promise<void> {
  await page.getByRole('button', { name: 'Notebook menu' }).click();
  await page.getByRole('menuitemradio', { name: 'Layout: Data in the sidebar' }).click();
  await page.locator('.switch').getByRole('button', { name: /^Data/ }).click();
}
