// Nothing is lost: a notebook's earlier versions compared and restored, a deleted notebook put back from the trash.
import AxeBuilder from '@axe-core/playwright';
import { expect, test, type Page } from '@playwright/test';
import { cell, open, write } from './helpers';

async function create(page: Page, name: string) {
  await page.getByRole('button', { name: 'New', exact: true }).click();
  await page.locator('#notebook-name').fill(name);
  await page.locator('#notebook-name').press('Enter');
  await expect(page.locator('.title')).toHaveText(`${name}.pnb`);
}

async function menu(page: Page, item: string) {
  await page.getByRole('button', { name: 'Notebook menu' }).click();
  await page.getByRole('menuitem', { name: item }).click();
}

/** Puts `sql` in the first cell and waits for it to be in the file. */
async function saved(page: Page, sql: string) {
  await write(cell(page, 0), sql);
  await page.keyboard.press('ControlOrMeta+s');
  await expect(page.locator('.save')).toHaveText('Saved');
}

for (const scheme of ['light', 'dark'] as const) {
  test(`an earlier version is compared and restored, and the restore undone, in ${scheme}`, async ({ page }) => {
    await page.emulateMedia({ colorScheme: scheme });
    await open(page);
    await create(page, `e2e-history-${scheme}`);
    const dialog = page.getByRole('dialog');
    await menu(page, 'History…');
    await expect(dialog).toContainText('None yet');
    await page.keyboard.press('Escape');

    // a save keeps the first text it replaces; a dropped cell keeps the one with the cell in it
    await saved(page, "SELECT 'the good one' AS q");
    await page.getByRole('button', { name: '+ SQL' }).last().click();
    await saved(page, "SELECT 'the good one' AS q");
    await cell(page, 0).hover();
    await cell(page, 0).getByRole('button', { name: /more/i }).click();
    await page.getByRole('menuitem', { name: /^Delete/ }).click();
    await page.keyboard.press('ControlOrMeta+s');
    await expect(page.locator('.save')).toHaveText('Saved');
    await expect(page.locator('section.cell')).toHaveCount(1);

    await menu(page, 'History…');
    await expect(dialog.locator('.added, .removed').filter({ hasText: 'the good one' })).toHaveClass(/removed/);
    const found = await new AxeBuilder({ page }).withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa']).analyze();
    expect(found.violations).toEqual([]);
    const before = await dialog.getByRole('group', { name: 'Versions' }).getByRole('button').count();
    await dialog.getByRole('button', { name: 'Restore this version' }).click();
    await expect(dialog).toHaveCount(0);
    await expect(page.locator('section.cell')).toHaveCount(2);
    await expect(cell(page, 0).locator('.cm-content')).toHaveText("SELECT 'the good one' AS q");
    await expect(page.locator('.save')).toHaveText('Saved');

    // what it replaced is a version too
    await menu(page, 'History…');
    await expect(dialog.getByRole('group', { name: 'Versions' }).getByRole('button')).toHaveCount(before + 1);
    await dialog.getByRole('button', { name: 'Restore this version' }).click();
    await expect(page.locator('section.cell')).toHaveCount(1);
  });
}

test('a deleted notebook comes back by Undo and from the trash, and goes for good when asked twice', async ({ page }) => {
  await open(page);
  await create(page, 'e2e-trash');
  await saved(page, 'SELECT 7 AS kept');
  const dialog = page.getByRole('dialog');
  const remove = async () => {
    await menu(page, 'Delete…');
    await dialog.getByRole('button', { name: 'Delete' }).click();
    await expect(page.locator('.title')).toHaveText('Untitled');
  };
  await remove();
  await page.locator('.toast').getByRole('button', { name: 'Undo' }).click();
  await expect(page.locator('.title')).toHaveText('e2e-trash.pnb');
  await expect(cell(page, 0).locator('.cm-content')).toHaveText('SELECT 7 AS kept');

  await remove();
  await page.locator('.side').getByRole('button', { name: 'Trash' }).click();
  await dialog.getByRole('button', { name: 'Restore e2e-trash.pnb' }).click();
  await expect(page.locator('.title')).toHaveText('e2e-trash.pnb');

  await remove();
  await page.locator('.side').getByRole('button', { name: 'Trash' }).click();
  await dialog.getByRole('button', { name: 'Delete e2e-trash.pnb forever' }).click();
  await expect(dialog).toContainText('e2e-trash.pnb');
  await dialog.getByRole('button', { name: 'Really delete e2e-trash.pnb forever' }).click();
  await expect(dialog).not.toContainText('e2e-trash.pnb');
});
