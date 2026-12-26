// What the notebook's session holds: an open transaction, ended from the header, and the temporary tables.
import AxeBuilder from '@axe-core/playwright';
import { expect, test, type Page } from '@playwright/test';
import { cell, meta, runIn, showData } from './helpers';
import { startServer } from './server';

const accessible = async (page: Page) => {
  const found = await new AxeBuilder({ page }).withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa']).analyze();
  expect(found.violations).toEqual([]);
};

for (const scheme of ['light', 'dark'] as const) {
  test(`an open transaction shows, and is committed or rolled back, in ${scheme}`, async ({ page }) => {
    const server = await startServer();
    try {
      await page.emulateMedia({ colorScheme: scheme });
      await page.goto(server.url);
      const badge = page.getByRole('button', { name: /^Transaction/ });
      const choices = page.getByRole('group', { name: /transaction/i });
      await runIn(cell(page, 0), 'CREATE TABLE a AS SELECT 1 AS x');
      await expect(badge).toHaveCount(0);
      await runIn(cell(page, 0), 'BEGIN');
      await expect(badge).toHaveText('Transaction open');
      await badge.click();
      await expect(choices).toContainText('changed nothing');
      await page.keyboard.press('Escape');
      await runIn(cell(page, 0), 'INSERT INTO a VALUES (2)');

      // the dialogs that would lose the changes say so
      await page.getByRole('button', { name: 'Notebook menu' }).click();
      await page.getByRole('menuitem', { name: 'Restart the session…' }).click();
      await expect(page.getByRole('dialog')).toContainText('its changes are lost');
      await page.keyboard.press('Escape');

      await badge.click();
      await expect(choices).toContainText('lost unless it is committed');
      await accessible(page);
      // on a phone's width the header's buttons and the choices stay on the screen
      await page.setViewportSize({ width: 420, height: 800 });
      for (const shown of [badge, choices, page.getByRole('button', { name: 'Notebook menu' }), page.getByRole('button', { name: 'Show or hide the sidebar' })]) {
        await expect(shown).toBeInViewport({ ratio: 1 });
      }
      await accessible(page);
      await page.setViewportSize({ width: 1280, height: 900 });
      await choices.getByRole('button', { name: 'Commit' }).click();
      await expect(badge).toHaveCount(0);

      // a failed one can only be rolled back, and then queries run again
      await runIn(cell(page, 0), 'BEGIN; DELETE FROM a');
      await runIn(cell(page, 0), "SELECT 'x'::INTEGER");
      await expect(badge).toHaveText('Transaction failed');
      await badge.click();
      await expect(choices.getByRole('button', { name: 'Commit' })).toHaveCount(0);
      await choices.getByRole('button', { name: 'Roll back' }).click();
      await expect(badge).toHaveCount(0);
      await runIn(cell(page, 0), 'FROM a');
      await expect(meta(cell(page, 0))).toContainText('2 rows');
    } finally {
      server.end();
    }
  });
}

test('temporary tables show in the Tables panel, and drop', async ({ page }) => {
  const server = await startServer();
  try {
    await page.setViewportSize({ width: 1300, height: 800 });
    await page.goto(server.url);
    await showData(page);
    const tree = page.getByRole('list', { name: 'Tables and columns' });
    await runIn(cell(page, 0), 'CREATE TABLE kept AS SELECT 1 AS a; CREATE TEMP TABLE short_lived AS SELECT 2 AS b');
    await expect(tree).toContainText('temporary · this session');
    await tree.getByRole('button', { name: 'Columns of short_lived' }).click();
    await expect(tree.getByRole('list', { name: 'Columns of short_lived' })).toContainText('integer');
    // it is still listed when the page is opened again
    await page.reload();
    await expect(tree).toContainText('short_lived');
    await tree.getByText('short_lived').hover();
    await tree.getByRole('button', { name: 'Drop short_lived' }).click();
    await tree.getByRole('button', { name: 'Drop', exact: true }).click();
    await expect(tree).not.toContainText('short_lived');
    await expect(tree).toContainText('kept');
  } finally {
    server.end();
  }
});
