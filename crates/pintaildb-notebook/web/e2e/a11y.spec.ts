// Accessibility: axe finds no WCAG 2.1 A/AA problems on the notebook's views, in light and in dark.
import AxeBuilder from '@axe-core/playwright';
import { expect, test, type Page } from '@playwright/test';
import { cell, dataInSidebar, open, runIn } from './helpers';

async function problems(page: Page, where: string): Promise<string[]> {
  const result = await new AxeBuilder({ page }).withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa']).analyze();
  return result.violations.map(
    (v) => `${where}: ${v.id} (${v.impact}) ${v.help}\n    ${v.nodes.slice(0, 4).map((n) => `${n.target.join(' ')} ${n.failureSummary?.split('\n')[1] ?? ''}`).join('\n    ')}`,
  );
}

for (const scheme of ['light', 'dark'] as const) {
  test(`no axe problems in ${scheme}`, async ({ page }) => {
    await page.emulateMedia({ colorScheme: scheme });
    await open(page);
    const found: string[] = [];
    found.push(...(await problems(page, 'start')));

    const first = cell(page, 0);
    await runIn(first, "SELECT range AS n, 'row ' || range AS label, range * 1.5 AS amount, NULL AS nothing FROM range(50)");
    found.push(...(await problems(page, 'table')));

    await runIn(first, 'SELECT nope');
    found.push(...(await problems(page, 'error')));

    await runIn(first, 'SELECT range % 5 AS k, range * 2 AS v FROM range(100)');
    await first.getByRole('tab', { name: 'Chart' }).click();
    await expect(first.locator('.chart svg, .chart canvas').first()).toBeVisible();
    found.push(...(await problems(page, 'chart')));

    await first.getByRole('tab', { name: 'Plan' }).click();
    await first.getByRole('button', { name: 'Explain', exact: true }).click();
    await expect(first.locator('pre.tree')).toBeVisible();
    await first.locator('summary', { hasText: 'Export' }).click();
    found.push(...(await problems(page, 'plan and export menu')));
    await first.locator('summary', { hasText: 'Export' }).click();

    await page.getByRole('button', { name: 'Notebook menu' }).click();
    await page.getByRole('menuitem', { name: 'Keyboard shortcuts' }).click();
    found.push(...(await problems(page, 'shortcuts dialog')));
    await page.keyboard.press('Escape');

    await page.getByRole('button', { name: 'Notebook menu' }).click();
    await page.getByRole('menuitem', { name: 'Stop the notebook server…' }).click();
    found.push(...(await problems(page, 'stop dialog')));
    await page.keyboard.press('Escape');

    await page.getByRole('button', { name: 'New', exact: true }).click();
    found.push(...(await problems(page, 'new notebook dialog')));

    expect(found, found.join('\n')).toEqual([]);
  });
}

// each colour set has its own light and dark sides: the contrast of both is checked over a table, a chip and the menu
for (const colour of ['Indigo', 'Amber', 'Contrast']) {
  test(`no axe problems in the ${colour} colours, and they stay over a reload`, async ({ page }) => {
    await open(page);
    await page.getByRole('button', { name: 'Notebook menu' }).click();
    await page.getByRole('menuitemradio', { name: `Colour: ${colour}` }).click();
    const found: string[] = [];
    for (const scheme of ['light', 'dark'] as const) {
      await page.emulateMedia({ colorScheme: scheme });
      await page.reload();
      await expect(page.locator('html')).toHaveAttribute('data-palette', colour.toLowerCase());
      await runIn(cell(page, 0), 'SELECT range AS n, 1.5 AS amount FROM range(5)');
      found.push(...(await problems(page, `${scheme} table`)));
      found.push(...(await problems(page, `${scheme} data panel`)));
      await page.getByRole('button', { name: 'Notebook menu' }).click();
      found.push(...(await problems(page, `${scheme} menu`)));
      await page.keyboard.press('Escape');
    }
    expect(found).toEqual([]);
  });
}

for (const scheme of ['light', 'dark'] as const) {
  test(`no axe problems with the data in the sidebar, in ${scheme}`, async ({ page }) => {
    await page.emulateMedia({ colorScheme: scheme });
    await open(page);
    await dataInSidebar(page);
    expect(await problems(page, 'data pane')).toEqual([]);
  });
}
