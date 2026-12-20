// Restarting the session from the page: what the cells set up is gone, the database stays, and all can run again.
import AxeBuilder from '@axe-core/playwright';
import { expect, test, type Page } from '@playwright/test';
import { cell, meta, runIn } from './helpers';
import { startServer } from './server';

async function ask(page: Page) {
  await page.getByRole('button', { name: 'Notebook menu' }).click();
  await page.getByRole('menuitem', { name: 'Restart the session…' }).click();
}

test('a restart forgets the session, marks the results, and runs all again', async ({ page }) => {
  const server = await startServer();
  try {
    await page.goto(server.url);
    const dialog = page.getByRole('dialog');
    await runIn(cell(page, 0), 'CREATE OR REPLACE TEMP TABLE t AS SELECT 42 AS x; FROM t');
    await expect(meta(cell(page, 0))).toContainText('1 row');
    await page.getByRole('button', { name: '+ SQL' }).last().click();
    await runIn(cell(page, 1), 'SELECT x + 1 AS y FROM t');
    await expect(meta(cell(page, 1))).toContainText('1 row');

    // Cancel has the focus, so Enter by accident restarts nothing
    await ask(page);
    await expect(dialog.getByRole('button', { name: 'Cancel' })).toBeFocused();
    const found = await new AxeBuilder({ page }).withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa']).analyze();
    expect(found.violations).toEqual([]);
    await dialog.getByRole('button', { name: 'Restart', exact: true }).click();
    await expect(dialog).toHaveCount(0);
    await expect(page.locator('.toast')).toContainText('restarted');
    // the results stay, marked as from before
    await expect(page.getByText('ran before the session was restarted')).toHaveCount(2);
    await cell(page, 1).getByRole('button', { name: 'Run cell' }).click();
    await expect(cell(page, 1)).toContainText('does not exist');

    // from the top, all is there again
    await ask(page);
    await dialog.getByRole('button', { name: 'Restart and run all' }).click();
    await expect(meta(cell(page, 1))).toContainText('1 row');
    await expect(page.getByText('ran before the session was restarted')).toHaveCount(0);
  } finally {
    server.end();
  }
});

test('a restart ends the query that runs and the cells that wait', async ({ page }) => {
  const server = await startServer();
  try {
    await page.goto(server.url);
    const dialog = page.getByRole('dialog');
    // the last cell's query is endless while the variable is set, and short without it
    await runIn(cell(page, 0), 'SELECT 1 AS a');
    await page.getByRole('button', { name: '+ SQL' }).last().click();
    await runIn(cell(page, 1), "SET VARIABLE n = 100000000000; SELECT 2 AS b");
    await page.getByRole('button', { name: '+ SQL' }).last().click();
    await cell(page, 2).locator('.cm-content').click();
    await page.keyboard.insertText("SELECT count(*) AS c FROM range(coalesce(getvariable('n'), 10)::BIGINT) a, range(1000) b");
    await cell(page, 2).getByRole('button', { name: 'Run cell' }).click();
    await expect(cell(page, 2).getByRole('button', { name: 'Stop the query' })).toBeVisible();
    await cell(page, 0).getByRole('button', { name: 'Run cell' }).click();
    await expect(cell(page, 0).getByRole('button', { name: 'Take the cell out of the queue' })).toBeVisible();

    await ask(page);
    await expect(dialog).toContainText('The query running here ends');
    await dialog.getByRole('button', { name: 'Restart', exact: true }).click();
    await expect(dialog).toHaveCount(0);
    await expect(page.getByRole('button', { name: 'Stop the query' })).toHaveCount(0);
    await expect(page.getByRole('button', { name: 'Run cell' })).toHaveCount(3);
    // the variable is gone, so the query is a short one now
    await cell(page, 2).getByRole('button', { name: 'Run cell' }).click();
    await expect(meta(cell(page, 2))).toContainText('1 row');
  } finally {
    server.end();
  }
});
