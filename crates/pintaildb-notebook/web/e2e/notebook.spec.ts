// The notebook from the browser: run, scroll, stop, save, explore, chart, export.
import { expect, test, type Locator } from '@playwright/test';
import { mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { cell, dataInSidebar, meta, open, runIn, write } from './helpers';

/** A notebook file as saved, each cell's source (a list of its lines in the file) as one string. */
function readNotebook(path: string) {
  const notebook = JSON.parse(readFileSync(path, 'utf8'));
  for (const c of notebook.cells ?? []) if (Array.isArray(c.source)) c.source = c.source.join('\n');
  return notebook;
}

test('a query shows its rows, and an error its place', async ({ page }) => {
  await open(page);
  const first = cell(page, 0);
  await runIn(first, "SELECT range AS n, 'row ' || range AS label FROM range(3)");
  await expect(meta(first)).toContainText('3 rows · 2 columns');
  await expect(first.getByRole('columnheader', { name: /label/ })).toBeVisible();
  await expect(first.getByRole('cell', { name: 'row 2' })).toBeVisible();

  await runIn(first, 'SELECT 1;\nSELECT nope FROM range(1)');
  await expect(meta(first)).toContainText('Error at line 2, column 8');
  await expect(first.locator('.err')).toContainText('nope');
  await expect(first.locator('.cm-sql-error')).toHaveText('nope');
});

test('a million rows scroll to the last one', async ({ page }) => {
  await open(page);
  const first = cell(page, 0);
  await runIn(first, 'SELECT range AS n FROM range(1000000)');
  await expect(meta(first)).toContainText('rows');
  const grid = first.getByRole('table');
  // scroll to the bottom until every row is loaded and the last one is drawn
  await expect(async () => {
    await grid.evaluate((g) => g.scrollTo({ top: g.scrollHeight }));
    await expect(first.getByRole('cell', { name: '999999', exact: true })).toBeVisible({ timeout: 1000 });
  }).toPass({ timeout: 45_000 });
  await expect(meta(first)).toContainText('1,000,000 rows');
});

test('a result scrolls to its last row after another cell ran', async ({ page }) => {
  await open(page);
  const first = cell(page, 0);
  await runIn(first, 'SELECT range AS n FROM range(300000)');
  await expect(meta(first)).toContainText('rows so far');
  await page.getByRole('button', { name: '+ SQL' }).last().click();
  const second = cell(page, 1);
  await runIn(second, 'SELECT 42 AS answer');
  await expect(second.getByRole('cell', { name: '42' })).toBeVisible();
  // the first result's rest was kept: it scrolls on to its end
  const grid = first.getByRole('table');
  await expect(async () => {
    await grid.evaluate((g) => g.scrollTo({ top: g.scrollHeight }));
    await expect(first.getByRole('cell', { name: '299999', exact: true })).toBeVisible({ timeout: 1000 });
  }).toPass({ timeout: 30_000 });
  await expect(meta(first)).toContainText('300,000 rows');
  await expect(meta(first)).not.toContainText('run the cell again');
});

test('a chart of a result the page has not all of is worked out of every row by the database', async ({ page }) => {
  await open(page);
  const first = cell(page, 0);
  await runIn(first, "SELECT 'k' || (range % 3) AS k, range AS n FROM range(600000)");
  await expect(meta(first)).toContainText('rows so far');
  await first.getByRole('tab', { name: 'Chart' }).click();
  await expect(first.getByLabel('Aggregate')).toHaveValue('sum');
  await expect(first.locator('.note')).toContainText('Charted from all 600,000 rows of the result', { timeout: 20_000 });
  await expect(first.locator('.warn')).toHaveCount(0);
  await expect(first.locator('.chart')).toContainText('k2');
  // another aggregate asks again; the grid's result still reads on
  await first.getByLabel('Aggregate').selectOption('count');
  await expect(first.locator('.note')).toContainText('Charted from all 600,000 rows');
  await expect(first.locator('.chart')).toContainText('200K');
  await first.getByRole('tab', { name: 'Table' }).click();
  await first.getByRole('table').evaluate((g) => g.scrollTo({ top: g.scrollHeight }));
  await expect(meta(first)).not.toContainText('run the cell again');
});

test('Stop ends a query that runs on', async ({ page }) => {
  await open(page);
  const first = cell(page, 0);
  await write(first, 'SELECT count(*) FROM range(1000000000000)');
  await first.getByRole('button', { name: 'Run cell' }).click();
  await expect(meta(first)).toContainText('Running');
  await first.getByRole('button', { name: 'Stop the query' }).click();
  await expect(meta(first)).toContainText('Stopped after');
  // the kernel is free again
  await runIn(first, 'SELECT 42 AS answer');
  await expect(first.getByRole('cell', { name: '42' })).toBeVisible();
});

test('a notebook saves itself and opens again', async ({ page }) => {
  await open(page);
  await page.getByRole('button', { name: 'New', exact: true }).click();
  await page.locator('#notebook-name').fill('e2e-saved');
  await page.locator('#notebook-name').press('Enter');
  await expect(page.locator('.title')).toHaveText('e2e-saved.pnb');
  await write(cell(page, 0), 'SELECT 7 AS seven');
  await expect(page.locator('.save')).toHaveText('Saved');
  const file = readNotebook(`${process.env.NOTEBOOK_DIR}/e2e-saved.pnb`);
  expect(file.cells[0].source).toBe('SELECT 7 AS seven');

  await page.reload();
  await expect(page.locator('.title')).toHaveText('e2e-saved.pnb');
  await expect(cell(page, 0).locator('.cm-content')).toHaveText('SELECT 7 AS seven');
  await page.getByRole('button', { name: 'Run all' }).click();
  await expect(cell(page, 0).getByRole('cell', { name: '7', exact: true })).toBeVisible();
});

test('columns and bars stack, also to 100%', async ({ page }) => {
  await open(page);
  const first = cell(page, 0);
  await runIn(first, "SELECT * FROM (VALUES ('a', 'north', 10), ('a', 'south', 30), ('b', 'north', 20), ('b', 'south', 20)) t(shop, region, sold)");
  await first.getByRole('tab', { name: 'Chart' }).click();
  const stack = first.getByLabel('Stack');
  // one series: nothing to stack
  await expect(stack).toBeDisabled();
  await expect(stack).toHaveAttribute('title', /split by a column/);
  await first.getByLabel('Split by').selectOption('region');
  await expect(stack).toBeEnabled();
  await stack.selectOption('stacked');
  await expect(first.locator('.chart svg, .chart canvas').first()).toBeVisible();
  // 100%: the axis is a share of each x
  await stack.selectOption('100% stacked');
  await expect(first.locator('.chart')).toContainText('% of');
  await expect(first.locator('.chart')).toContainText('100%');
  await first.getByRole('combobox', { name: 'Chart' }).selectOption('bar');
  await expect(stack).toHaveValue('percent');
  // a line doesn't stack: the choice shows as side by side, and comes back with bars
  await first.getByRole('combobox', { name: 'Chart' }).selectOption('line');
  await expect(stack).toBeDisabled();
  await expect(stack).toHaveValue('none');
  await first.getByRole('combobox', { name: 'Chart' }).selectOption('column');
  await expect(stack).toHaveValue('percent');
  // the legend works from the keyboard: Enter hides a series and shows it again
  const north = first.locator('.chart').getByRole('button', { name: 'north' });
  await expect(north).toHaveAttribute('aria-pressed', 'true');
  await north.focus();
  await page.keyboard.press('Enter');
  await expect(north).toHaveAttribute('aria-pressed', 'false');
  await page.keyboard.press('Enter');
  await expect(north).toHaveAttribute('aria-pressed', 'true');
});

test('find a column, chart it, see the plan, export it', async ({ page }) => {
  await open(page);
  const first = cell(page, 0);
  await runIn(
    first,
    "CREATE OR REPLACE TABLE sales AS SELECT DATE '2024-01-01' + INTERVAL (range % 90) DAY AS sold_on, ['north', 'south'][range % 2 + 1] AS region, (range % 17) * 1.5 AS amount FROM range(2000)",
  );
  // the schema tree has the new table; the filter finds its column
  await page.getByLabel('Find a table or column').fill('amount');
  const tree = page.getByRole('list', { name: 'Tables and columns' });
  await expect(tree.getByRole('button', { name: /^amount/ })).toBeVisible();
  await tree.getByRole('button', { name: 'Add a cell that selects from sales' }).click();
  const query = cell(page, 1);
  await expect(query.locator('.cm-content')).toContainText('FROM sales');

  await runIn(query, 'SELECT sold_on, region, amount FROM sales ORDER BY sold_on');
  await expect(meta(query)).toContainText('2,000 rows');

  // chart: dates across, summed per day, a line per region
  await query.getByRole('tab', { name: 'Chart' }).click();
  await query.getByLabel('Split by').selectOption('region');
  await expect(query.getByLabel('Aggregate')).toHaveValue('sum');
  await expect(query.locator('.chart svg, .chart canvas').first()).toBeVisible();
  await expect(query.locator('.chart')).toContainText('north');

  // the plan of the cell's statement
  await query.getByRole('tab', { name: 'Plan' }).click();
  await query.getByRole('button', { name: 'Explain', exact: true }).click();
  await expect(query.locator('pre.tree')).toContainText(/scan/i);

  // export: the browser downloads the whole result as CSV
  await query.locator('summary', { hasText: 'Export' }).click();
  const downloading = page.waitForEvent('download');
  await query.getByRole('button', { name: 'CSV' }).click();
  const download = await downloading;
  expect(download.suggestedFilename()).toMatch(/\.csv$/);
  const text = readFileSync(await download.path(), 'utf8');
  expect(text.split('\n')[0]).toBe('sold_on,region,amount');
  expect(text.trim().split('\n')).toHaveLength(2001);
});

test('completion offers the catalog', async ({ page }) => {
  await open(page);
  const first = cell(page, 0);
  await runIn(first, 'CREATE OR REPLACE TABLE lineitem_e2e (l_shipdate DATE, l_quantity INTEGER)');
  // typing a letter opens the completions (Ctrl+Space is the input-source key on macOS)
  await write(first, 'SELECT l_shi');
  await first.locator('.cm-content').press('p');
  await expect(page.locator('.cm-tooltip-autocomplete')).toContainText('l_shipdate');
  // a column says its type and table in the list, with no box beside it
  await expect(page.locator('.cm-tooltip-autocomplete li', { hasText: 'l_shipdate' })).toContainText('date · lineitem_e2e');
  await expect(page.locator('.cm-completionInfo')).toHaveCount(0);
  await first.locator('.cm-content').press('Escape');
  await write(first, 'SELECT * FROM lin');
  await first.locator('.cm-content').press('e');
  await expect(page.locator('.cm-tooltip-autocomplete')).toContainText('lineitem_e2e');
});

test('a cell folds its SQL and its result, and the file keeps the folds', async ({ page }) => {
  await open(page);
  await page.getByRole('button', { name: 'New', exact: true }).click();
  await page.locator('#notebook-name').fill('e2e-folds');
  await page.locator('#notebook-name').press('Enter');
  await expect(page.locator('.title')).toHaveText('e2e-folds.pnb');
  const first = cell(page, 0);
  await runIn(first, 'SELECT range AS n\nFROM range(30)');
  await first.getByRole('button', { name: 'Fold the result' }).click();
  await expect(first.getByRole('table')).toHaveCount(0);
  await expect(meta(first)).toContainText('30 rows');
  await first.getByRole('button', { name: 'Fold the SQL' }).click();
  await expect(first.locator('.cm-editor')).toBeHidden();
  await expect(first.locator('.folded')).toContainText('SELECT range AS n');
  await expect(first.locator('.folded')).toContainText('2 lines');
  await expect(page.locator('.save')).toHaveText('Saved');
  const file = readNotebook(`${process.env.NOTEBOOK_DIR}/e2e-folds.pnb`);
  expect(file.cells[0].collapsed).toEqual({ source: true, output: true });

  // opened again: still folded; a run shows the line, not the rows
  await page.reload();
  await expect(page.locator('.title')).toHaveText('e2e-folds.pnb');
  await expect(first.locator('.cm-editor')).toBeHidden();
  await page.getByRole('button', { name: 'Run all' }).click();
  await expect(meta(first)).toContainText('30 rows');
  await expect(first.getByRole('table')).toHaveCount(0);
  // a click on the folded SQL opens it to edit; the result unfolds by its toggle; the file then has no folds
  await first.locator('.folded').click();
  await expect(first.locator('.cm-editor')).toBeVisible();
  await expect(first.locator('.cm-content')).toBeFocused();
  await first.getByRole('button', { name: 'Show the result' }).click();
  await expect(first.getByRole('table')).toBeVisible();
  await expect(page.locator('.save')).toHaveText('Saved');
  await expect.poll(() => readNotebook(`${process.env.NOTEBOOK_DIR}/e2e-folds.pnb`).cells[0].collapsed).toBeUndefined();
});

test('an error that names candidates puts one in with a click; an edited cell says so briefly', async ({ page }) => {
  await open(page);
  const first = cell(page, 0);
  await runIn(first, "CREATE OR REPLACE TABLE fruit_e2e AS SELECT 'pear' AS name, 3 AS stock");
  await runIn(first, 'SELECT nme, stok FROM fruit_e2e');
  await first.getByRole('button', { name: 'Use name' }).click();
  await expect(first.locator('.cm-content')).toHaveText('SELECT name, stok FROM fruit_e2e');
  await first.getByRole('button', { name: 'Run cell' }).click();
  await first.getByRole('button', { name: 'Use stock' }).click();
  await expect(first.locator('.cm-content')).toHaveText('SELECT name, stock FROM fruit_e2e');
  await first.getByRole('button', { name: 'Run cell' }).click();
  await expect(meta(first)).toContainText('1 row');
  // a qualified name: only the column's part goes in
  await runIn(first, 'SELECT f.nme FROM fruit_e2e f');
  await first.getByRole('button', { name: /Use name/ }).click();
  await expect(first.locator('.cm-content')).toHaveText('SELECT f.name FROM fruit_e2e f');
  await first.getByRole('button', { name: 'Run cell' }).click();
  await expect(meta(first)).toContainText('1 row');
  // a table
  await runIn(first, 'SELECT * FROM fruit_e3e');
  await first.getByRole('button', { name: 'Use fruit_e2e' }).click();
  await expect(first.locator('.cm-content')).toHaveText('SELECT * FROM fruit_e2e');
  await first.getByRole('button', { name: 'Run cell' }).click();
  await expect(meta(first)).toContainText('1 row');

  // edited since it ran: one short line with a link that runs it
  await write(first, 'SELECT 5 AS five');
  // the list of suggestions, open or about to, would lie over the link
  await first.locator('.cm-content').press('Escape');
  await expect(first.locator('.outdated')).toHaveText('Out of date: edited since it ran');
  await first.getByRole('button', { name: 'Run again' }).click();
  await expect(first.getByRole('cell', { name: '5', exact: true })).toBeVisible();
  await expect(first.locator('.outdated')).toHaveCount(0);
});

test('the keyboard reaches the result tabs, and the theme switches', async ({ page }) => {
  await open(page);
  const first = cell(page, 0);
  await runIn(first, 'SELECT range AS n FROM range(5)');
  const table = first.getByRole('tab', { name: 'Table' });
  await table.focus();
  await table.press('ArrowRight');
  await expect(first.getByRole('tab', { name: 'Chart' })).toBeFocused();
  await expect(first.getByRole('tab', { name: 'Chart' })).toHaveAttribute('aria-selected', 'true');
  await page.keyboard.press('End');
  await expect(first.getByRole('tab', { name: 'Plan' })).toBeFocused();
  await expect(first.getByRole('tabpanel')).toContainText('Explain analyze');

  const html = page.locator('html');
  // a menu of the three, the current one ticked
  const menu = page.getByRole('button', { name: 'Notebook menu' });
  await menu.click();
  await expect(page.getByRole('menuitemradio', { name: 'Theme: System' })).toHaveAttribute('aria-checked', 'true');
  await page.getByRole('menuitemradio', { name: 'Theme: Light' }).click();
  await expect(html).toHaveCSS('color-scheme', 'light');
  await expect(page.locator('body')).toHaveCSS('background-color', 'rgb(255, 255, 255)');
  await menu.click();
  await page.getByRole('menuitemradio', { name: 'Theme: Dark' }).click();
  await expect(html).toHaveCSS('color-scheme', 'dark');
  await expect(page.locator('body')).toHaveCSS('background-color', 'rgb(15, 21, 22)');
  // the choice stays over a reload
  await page.reload();
  await expect(html).toHaveCSS('color-scheme', 'dark');

  // one set of colours: the menu offers the side only, and the SQL sits in a box of its own
  await menu.click();
  await expect(page.getByRole('menuitemradio', { name: 'Theme: Dark' })).toHaveAttribute('aria-checked', 'true');
  await expect(page.getByRole('menuitemradio', { name: /^Theme:/ })).toHaveCount(3);
  await expect(page.getByRole('menuitemradio', { name: /^Colour:/ })).toHaveCount(4);
  await page.keyboard.press('Escape');
  await expect(page.locator('.query').first()).toHaveCSS('background-color', 'rgb(21, 30, 31)');
});

test('a Markdown cell is edited and shown, and its HTML never runs', async ({ page }) => {
  await open(page);
  await page.locator('.add.end').getByRole('button', { name: '+ Markdown' }).click();
  const md = page.locator('section.cell.md').last();
  const editor = md.locator('.cm-content');
  await expect(editor).toBeFocused();
  await editor.pressSequentially('# Notes\n\nSome **bold** text <img src=x onerror="window.__ran=1">');
  // the Markdown support loads on its own chunk
  await expect(editor).toHaveAttribute('data-language', 'markdown');
  await editor.press('Escape');
  const shown = md.getByRole('article');
  await expect(shown.getByRole('heading', { name: 'Notes' })).toBeVisible();
  await expect(shown.locator('strong')).toHaveText('bold');
  await expect(shown).toContainText('<img src=x');
  expect(await page.evaluate(() => (window as unknown as { __ran?: number }).__ran)).toBeUndefined();
  // shown, it reads as part of the page: no line in the margin, until it is the cell picked
  await cell(page, 0).locator('.cm-content').click();
  await expect(md).not.toHaveClass(/(^| )on( |$)/);
  await shown.click();
  await expect(md).toHaveClass(/(^| )on( |$)/);
  await shown.press('Enter');
  await expect(md.locator('.cm-content')).toBeFocused();
  await expect(md).toHaveClass(/(^| )on( |$)/);
  await md.locator('.cm-content').press('Escape');
  await cell(page, 0).locator('.cm-content').click();
  await expect(md).not.toHaveClass(/(^| )on( |$)/);
  await md.getByRole('article').press('Enter');
  await expect(md.locator('.cm-content')).toBeFocused();
});

test('values show as the shell shows them', async ({ page }) => {
  await open(page);
  const first = cell(page, 0);
  await runIn(
    first,
    "SELECT 0.1::REAL AS r, 300861.51::DOUBLE * 1 AS d, 'infinity'::DATE AS i, '101'::BIT AS b, TIMETZ '12:00:00+05:30' AS z, TIMESTAMP_NS '2024-01-02 03:04:05.123456789' AS ns",
  );
  for (const text of ['0.1', '300,861.51', 'infinity', '101', '12:00:00+05:30', '2024-01-02 03:04:05.123456789']) {
    await expect(first.getByRole('cell', { name: text, exact: true })).toBeVisible();
  }
});

test('a cell run during another waits its turn, and Run all says where it stopped', async ({ page }) => {
  await open(page);
  const first = cell(page, 0);
  await write(first, 'SELECT count(*) FROM range(1000000000000)');
  await page.locator('.add.end').getByRole('button', { name: '+ SQL' }).click();
  const second = cell(page, 1);
  await write(second, 'SELECT 5 AS five');
  await first.getByRole('button', { name: 'Run cell' }).click();
  await expect(meta(first)).toContainText('Running');
  await second.getByRole('button', { name: 'Run cell' }).click();
  await expect(meta(second)).toContainText('Queued');
  // its Stop takes it out of the line; the first runs on
  await second.getByRole('button', { name: 'Take the cell out of the queue' }).click();
  await expect(meta(second)).toContainText('Stopped');
  await expect(meta(first)).toContainText('Running');
  await first.getByRole('button', { name: 'Stop the query' }).click();
  await expect(meta(first)).toContainText('Stopped after');

  await write(first, 'SELECT nope');
  await page.getByRole('button', { name: 'Run all' }).click();
  await expect(page.getByRole('status')).toContainText('Run all stopped at cell 1 (Binder Error)');
  await expect(meta(second)).toContainText('Stopped');
});

test('a result starts ten rows high, grows by its handle, and says when columns are out of view', async ({ page }) => {
  await open(page);
  const first = cell(page, 0);
  await runIn(first, "SELECT range AS n, repeat('x', 60) AS a, repeat('y', 60) AS b, repeat('z', 60) AS c, repeat('w', 60) AS d FROM range(100)");
  await expect(meta(first)).toContainText('100 rows');
  const grid = first.getByRole('table');
  // ten rows and the head
  expect((await grid.boundingBox())!.height).toBeLessThan(340);
  const handle = first.getByRole('separator', { name: 'Table height' });
  await handle.focus();
  await page.keyboard.press('ArrowDown');
  await expect.poll(async () => (await grid.boundingBox())!.height).toBeGreaterThan(400);
  await page.keyboard.press('Home');
  await expect.poll(async () => (await grid.boundingBox())!.height).toBeLessThan(140);
  // a drag
  const box = (await handle.boundingBox())!;
  await page.mouse.move(box.x + box.width / 2, box.y + 4);
  await page.mouse.down();
  await page.mouse.move(box.x + box.width / 2, box.y + 200, { steps: 4 });
  await page.mouse.up();
  await expect.poll(async () => (await grid.boundingBox())!.height).toBeGreaterThan(300);
  // the height stays over a run again
  const before = (await grid.boundingBox())!.height;
  await first.getByRole('button', { name: 'Run cell' }).click();
  await expect(meta(first)).toContainText('100 rows');
  expect(Math.abs((await grid.boundingBox())!.height - before)).toBeLessThan(2);

  // columns past the right edge: a shadow and a word in the meta line, gone once scrolled to the end
  await page.setViewportSize({ width: 900, height: 800 });
  await expect(meta(first)).toContainText('(scroll →)');
  await expect(first.locator('.edge.right')).toHaveClass(/on/);
  await grid.evaluate((g) => (g.scrollLeft = g.scrollWidth));
  await expect(meta(first)).not.toContainText('(scroll →)');
  await expect(first.locator('.edge.left')).toHaveClass(/on/);
});

test('the loaded rows sort by a header, a column widens by its edge, a value is copied and opened', async ({ page }) => {
  await page.context().grantPermissions(['clipboard-read', 'clipboard-write']);
  await open(page);
  const first = cell(page, 0);
  await runIn(
    first,
    `SELECT * FROM (VALUES (1, 'pear', 3.5, '{"a": 1, "b": [2, 3]}'), (2, 'apple', NULL, 'x'), (3, 'fig', 1.25, 'y')) t(id, fruit, price, doc)`,
  );
  const grid = first.getByRole('table');
  const firstCell = (column: number) => grid.locator('.row').first().locator('.td').nth(column);
  const header = (name: string) => grid.getByRole('columnheader', { name: new RegExp(name) });

  // sort: up, down, back; NULL stays last; the row numbers are the result's
  await header('fruit').locator('.sortby').click();
  await expect(header('fruit')).toHaveAttribute('aria-sort', 'ascending');
  await expect(firstCell(1)).toHaveText('apple');
  await expect(grid.locator('.row').first().locator('.num')).toHaveText('2');
  await expect(first.getByRole('status')).toContainText('Sorted by fruit ↑ in the page, all 3 rows');
  await header('price').locator('.sortby').click();
  await header('price').locator('.sortby').click();
  await expect(header('price')).toHaveAttribute('aria-sort', 'descending');
  await expect(firstCell(2)).toHaveText('3.50');
  await expect(grid.locator('.row').last().locator('.td').nth(2)).toHaveText('NULL');
  await header('price').locator('.sortby').click();
  await expect(header('price')).toHaveAttribute('aria-sort', 'none');
  await expect(firstCell(1)).toHaveText('pear');

  // resize a column by dragging its header's edge; a double-click fits it
  const th = header('fruit');
  const before = (await th.boundingBox())!.width;
  const grip = (await th.locator('.grip').boundingBox())!;
  await page.mouse.move(grip.x + 3, grip.y + 10);
  await page.mouse.down();
  await page.mouse.move(grip.x + 123, grip.y + 10, { steps: 4 });
  await page.mouse.up();
  await expect.poll(async () => (await th.boundingBox())!.width).toBeGreaterThan(before + 100);
  await th.locator('.grip').dblclick();
  await expect.poll(async () => (await th.boundingBox())!.width).toBeLessThan(before + 20);

  // pick a cell, move with the arrows, copy it, open it
  await firstCell(0).click();
  await expect(firstCell(0)).toHaveClass(/picked/);
  await page.keyboard.press('ArrowRight');
  await page.keyboard.press('ArrowRight');
  await page.keyboard.press('ArrowRight');
  await expect(firstCell(3)).toHaveClass(/picked/);
  await page.keyboard.press('ControlOrMeta+c');
  await expect(first.locator('.pick')).toContainText('Copied');
  expect(await page.evaluate(() => navigator.clipboard.readText())).toBe('{"a": 1, "b": [2, 3]}');
  await page.keyboard.press('Enter');
  const value = first.getByRole('region', { name: /The value of doc, row 1/ });
  await expect(value.locator('pre')).toHaveText('{\n  "a": 1,\n  "b": [\n    2,\n    3\n  ]\n}');
  await page.keyboard.press('Escape');
  await expect(value).toHaveCount(0);
  await page.keyboard.press('Escape');
  await expect(grid.locator('.picked')).toHaveCount(0);
});

test('the ⋯ menu changes, duplicates, clears and deletes a cell; a running cell shows it', async ({ page }) => {
  await open(page);
  const first = cell(page, 0);
  await runIn(first, 'SELECT 42 AS answer');
  await first.hover();
  await first.getByRole('button', { name: 'More for cell 1' }).click();
  // the keyboard moves in the menu; Escape closes it and goes back to ⋯
  await expect(page.getByRole('menuitem', { name: 'Change to Markdown' })).toBeFocused();
  await page.keyboard.press('ArrowDown');
  await expect(page.getByRole('menuitem', { name: 'Duplicate' })).toBeFocused();
  await page.keyboard.press('Escape');
  await expect(page.getByRole('menu')).toHaveCount(0);
  await expect(first.getByRole('button', { name: 'More for cell 1' })).toBeFocused();

  await first.getByRole('button', { name: 'More for cell 1' }).click();
  await page.getByRole('menuitem', { name: 'Duplicate' }).click();
  await expect(page.locator('section.cell')).toHaveCount(2);
  await expect(cell(page, 1).locator('.cm-content')).toHaveText('SELECT 42 AS answer');

  await first.hover();
  await first.getByRole('button', { name: 'More for cell 1' }).click();
  await page.getByRole('menuitem', { name: 'Clear output' }).click();
  await expect(first.locator('.result')).toHaveCount(0);
  await first.hover();
  await first.getByRole('button', { name: 'More for cell 1' }).click();
  await expect(page.getByRole('menuitem', { name: 'Clear output' })).toBeDisabled();
  await page.keyboard.press('Escape');

  // a long query: the cell is marked running until it stops
  await write(cell(page, 1), 'SELECT count(*) FROM range(3000000000)');
  await cell(page, 1).getByRole('button', { name: 'Run cell' }).click();
  await expect(cell(page, 1)).toHaveClass(/running/);
  await expect(cell(page, 1).getByRole('button', { name: 'Stop the query' })).toHaveAttribute('title', /running \d/);
  await cell(page, 1).getByRole('button', { name: 'Stop the query' }).click();
  await expect(meta(cell(page, 1))).toContainText('Stopped');
  await expect(cell(page, 1)).not.toHaveClass(/running/);
});

test('deleted cells come back one by one', async ({ page }) => {
  await open(page);
  await write(cell(page, 0), 'SELECT 1');
  for (const sql of ['SELECT 2', 'SELECT 3']) {
    await page.locator('.add.end').getByRole('button', { name: '+ SQL' }).click();
    await write(cell(page, await page.locator('section.cell').count() - 1), sql);
  }
  for (const n of [2, 1]) {
    await cell(page, n).hover();
    await cell(page, n).getByRole('button', { name: `More for cell ${n + 1}` }).click();
    await page.getByRole('menuitem', { name: /^Delete/ }).click();
  }
  await expect(page.getByRole('status')).toContainText('2 cells deleted');
  await page.getByRole('status').getByRole('button', { name: 'Undo' }).click();
  await expect(page.locator('section.cell')).toHaveCount(2);
  // the focus outside the cells: Ctrl/⌘+Z undoes a delete there
  await page.locator('main#cells').focus();
  await page.keyboard.press('ControlOrMeta+z');
  await expect(page.locator('section.cell')).toHaveCount(3);
  await expect(cell(page, 2).locator('.cm-content')).toHaveText('SELECT 3');
});

test('a notebook is renamed and deleted, and Untitled stays in the list', async ({ page }) => {
  await open(page);
  await write(cell(page, 0), 'SELECT 11 AS kept');
  await page.getByRole('button', { name: 'New', exact: true }).click();
  await page.locator('#notebook-name').fill('e2e-moved/first');
  await page.locator('#notebook-name').press('Enter');
  await expect(page.locator('.title')).toHaveText('e2e-moved/first.pnb');

  await page.getByRole('button', { name: 'Notebook menu' }).click();
  await page.getByRole('menuitem', { name: 'Rename…' }).click();
  // the name is there without .pnb, selected: what is typed takes its place
  const name = page.locator('#notebook-name');
  await expect(name).toHaveValue('e2e-moved/first');
  expect(await name.evaluate((i: HTMLInputElement) => [i.selectionStart, i.selectionEnd])).toEqual([0, 'e2e-moved/first'.length]);
  await page.keyboard.type('e2e-renamed');
  await expect(name).toHaveValue('e2e-renamed');
  await name.press('Enter');
  await expect(page.locator('.title')).toHaveText('e2e-renamed.pnb');
  await expect(page.locator('.side').getByRole('button', { name: /^e2e-renamed\s/ })).toBeVisible();
  await expect(page.locator('.side').getByRole('button', { name: /^first e2e-moved\s/ })).toHaveCount(0);

  await page.getByRole('button', { name: 'Notebook menu' }).click();
  await page.getByRole('menuitem', { name: 'Delete…' }).click();
  await page.getByRole('dialog').getByRole('button', { name: 'Delete' }).click();
  await expect(page.locator('.title')).toHaveText('Untitled');
  await expect(page.locator('.side').getByRole('button', { name: /^e2e-renamed\s/ })).toHaveCount(0);
  await expect(cell(page, 0).locator('.cm-content')).toHaveText('SELECT 11 AS kept');
  await expect(page.locator('.side').getByRole('button', { name: 'Untitled (unsaved)' })).toBeVisible();
});

test('a refused link says so, stops retrying, and the new link saves the edits kept in the page', async ({ page }) => {
  await open(page);
  await page.getByRole('button', { name: 'New', exact: true }).click();
  await page.locator('#notebook-name').fill('e2e-relink');
  await page.locator('#notebook-name').press('Enter');
  await expect(page.locator('.title')).toHaveText('e2e-relink.pnb');
  // the server answers, but not to this page's token, as after a restart
  let refused = 0;
  await page.route('**/api/**', (route) => {
    refused++;
    return route.fulfill({ status: 401, contentType: 'application/json', body: '{"error":"open the link printed in the terminal; it carries the token"}' });
  });
  await write(cell(page, 0), 'SELECT 8 AS kept_in_page');
  await expect(page.getByRole('alert')).toContainText('started again, with a new link');
  await expect(page.locator('.conn')).toHaveText('needs the new link');
  await expect(page.locator('.save')).toHaveText('Not saved');
  // no retries against a token that can't work
  const tries = refused;
  await page.waitForTimeout(4500);
  expect(refused).toBe(tries);

  // a link to another port is another page
  const link = page.getByLabel('The link printed in the terminal');
  await link.fill('http://127.0.0.1:1/?token=abcdefabcdefabcdef');
  await page.getByRole('button', { name: 'Connect', exact: true }).click();
  await expect(page.getByRole('alert')).toContainText('open it in the browser instead');
  // the server takes the new link: the page goes on, and saves
  await page.unroute('**/api/**');
  await link.fill(process.env.NOTEBOOK_URL!);
  await page.getByRole('button', { name: 'Connect', exact: true }).click();
  await expect(page.locator('.save')).toHaveText('Saved');
  await expect(page.locator('.conn')).not.toHaveText('needs the new link');
  await expect(page.getByRole('alert')).toHaveCount(0);
  const file = readNotebook(`${process.env.NOTEBOOK_DIR}/e2e-relink.pnb`);
  expect(file.cells[0].source).toBe('SELECT 8 AS kept_in_page');
});

test('the notebook list shows a notebook made outside the page', async ({ page }) => {
  await open(page);
  const side = page.locator('.side');
  const file = `${process.env.NOTEBOOK_DIR}/e2e-from-disk.pnb`;
  writeFileSync(file, JSON.stringify({ format: 'pintaildb-notebook/1', cells: [{ id: 'a', kind: 'sql', source: 'SELECT 1' }] }));
  try {
    // coming back to the page reads the folder again
    await page.evaluate(() => window.dispatchEvent(new Event('focus')));
    await expect(side.getByRole('button', { name: /^e2e-from-disk\s/ })).toBeVisible();
    rmSync(file);
    await side.getByRole('button', { name: 'Read the notebook list again' }).click();
    await expect(side.getByRole('button', { name: /^e2e-from-disk\s/ })).toHaveCount(0);
  } finally {
    rmSync(file, { force: true });
  }
});

test('the sidebar: names without .pnb, tables by name per schema; the tables panel hides and stays hidden', async ({ page }) => {
  const nested = `${process.env.NOTEBOOK_DIR}/e2e-look/2026`;
  mkdirSync(nested, { recursive: true });
  writeFileSync(`${nested}/a-long-notebook-name.pnb`, JSON.stringify({ format: 'pintaildb-notebook/1', cells: [] }));
  try {
    await open(page);
    const side = page.locator('.side');
    // the name, then its folder, then how long ago it changed; the full path on hover
    const item = side.getByRole('button', { name: /^a-long-notebook-name e2e-look\/2026/ });
    await expect(item).toHaveAttribute('title', /^e2e-look\/2026\/a-long-notebook-name\.pnb\nChanged /);
    await expect(item.locator('.name')).toHaveText('a-long-notebook-name');
    await expect(item.locator('.folder')).toHaveText('e2e-look/2026');
    await expect(item.locator('.age')).toHaveText('now');
    // saving is automatic: Save shows only for Untitled, as Save as…
    await expect(page.getByRole('button', { name: 'Save as…' })).toBeVisible();
    await expect(page.getByRole('button', { name: 'Save', exact: true })).toHaveCount(0);

    const first = cell(page, 0);
    await runIn(
      first,
      'CREATE SCHEMA IF NOT EXISTS side_staging; CREATE OR REPLACE TABLE side_staging.side_raw (a INT); CREATE OR REPLACE TABLE side_cherry (a INT); CREATE OR REPLACE TABLE "Side_Banana" (a INT); CREATE OR REPLACE TABLE side_apple (a INT)',
    );
    await page.getByLabel('Find a table or column').fill('side_');
    const tree = page.getByRole('list', { name: 'Tables and columns' });
    // by name, case aside (by code point Side_Banana would come first); the other schema under a heading of its own
    await expect(tree.locator(':scope > li')).toHaveText([/^main$/, /side_apple/, /Side_Banana/, /side_cherry/, /^side_staging$/, /side_raw/]);

    // the tables are in a panel of their own, on the right; ✕ hides it, and it stays hidden after a reload
    await expect(side.getByLabel('Find a table or column')).toHaveCount(0);
    const panel = page.locator('aside.data');
    expect((await panel.boundingBox())!.x).toBeGreaterThan((await page.locator('main.cells').boundingBox())!.x);
    await panel.getByRole('button', { name: 'Hide the panel' }).click();
    await expect(tree).toHaveCount(0);
    const toggle = page.getByRole('button', { name: 'Show or hide the inputs and tables' });
    await expect(toggle).toHaveAttribute('aria-expanded', 'false');
    await page.reload();
    await expect(page.locator('section.cell').first()).toBeVisible();
    await expect(toggle).toHaveAttribute('aria-expanded', 'false');
    await toggle.click();
    await expect(page.getByRole('list', { name: 'Tables and columns' })).toBeVisible();
    await runIn(cell(page, 0), 'DROP SCHEMA side_staging CASCADE; DROP TABLE side_apple; DROP TABLE "Side_Banana"; DROP TABLE side_cherry');
  } finally {
    rmSync(`${process.env.NOTEBOOK_DIR}/e2e-look`, { recursive: true, force: true });
  }
});

test('Query runs its cell, the title renames, and a file changed on disk offers a copy', async ({ page }) => {
  await open(page);
  const side = page.locator('.side');
  await runIn(cell(page, 0), 'CREATE OR REPLACE TABLE beh_t AS SELECT range AS n FROM range(3)');
  await page.getByLabel('Find a table or column').fill('beh_t');
  await page.getByRole('button', { name: 'Add a cell that selects from beh_t' }).click();
  // Query adds the cell and runs it
  await expect(meta(cell(page, 1))).toContainText('3 rows');

  // a click on the title renames in place: the name is selected, Escape leaves it, Enter saves Untitled
  await page.getByRole('button', { name: 'Untitled', exact: true }).click();
  const title = page.getByRole('textbox', { name: 'Save the notebook as' });
  await expect(title).toHaveValue('untitled');
  expect(await title.evaluate((i: HTMLInputElement) => [i.selectionStart, i.selectionEnd])).toEqual([0, 'untitled'.length]);
  await page.keyboard.type('nope');
  await page.keyboard.press('Escape');
  await expect(page.locator('.title')).toHaveText('Untitled');
  await page.locator('.title').click();
  await page.keyboard.type('../out');
  await page.keyboard.press('Enter');
  await expect(page.getByRole('alert').filter({ hasText: 'inside the notebook folder' })).toBeVisible();
  await page.keyboard.press('ControlOrMeta+a');
  await page.keyboard.type('beh-one');
  await page.keyboard.press('Enter');
  await expect(page.locator('.title')).toHaveText('beh-one.pnb');
  await page.locator('.title').click();
  await page.keyboard.type('beh-two');
  await page.keyboard.press('Enter');
  await expect(page.locator('.title')).toHaveText('beh-two.pnb');
  await expect(side.getByRole('button', { name: /^beh-two\s/ })).toBeVisible();

  // the sidebar keeps no list of queries run
  await expect(side.getByRole('heading', { name: 'History' })).toHaveCount(0);
  await runIn(cell(page, 0), 'SELECT 1 AS mine');

  // the file changes on disk: the header's save state opens the choices, with what differs; the cells don't move
  await expect(page.locator('.save')).toHaveText('Saved');
  const file = `${process.env.NOTEBOOK_DIR}/beh-two.pnb`;
  const theirs = JSON.stringify({ format: 'pintaildb-notebook/1', cells: [{ id: 'z', kind: 'sql', source: 'SELECT 2 AS theirs' }] });
  writeFileSync(file, theirs);
  const top = (await cell(page, 0).boundingBox())!.y;
  await write(cell(page, 1), 'SELECT 3 AS mine');
  const choices = page.getByRole('group', { name: 'beh-two.pnb changed on disk' });
  await expect(choices).toBeVisible();
  await expect(choices).toContainText("2 cells here aren't in the file; the file has 1 that isn't here.");
  expect((await cell(page, 0).boundingBox())!.y).toBe(top);
  await choices.getByRole('button', { name: /^Save mine as…/ }).click();
  await expect(page.locator('#notebook-name')).toHaveValue('beh-two-copy');
  await page.locator('#notebook-name').press('Enter');
  await expect(page.locator('.title')).toHaveText('beh-two-copy.pnb');
  await expect(page.locator('.save')).toHaveText('Saved');
  const copy = readNotebook(`${process.env.NOTEBOOK_DIR}/beh-two-copy.pnb`);
  expect(copy.cells.map((c: { source: string }) => c.source)).toEqual(['SELECT 1 AS mine', 'SELECT 3 AS mine']);
  expect(readFileSync(file, 'utf8')).toBe(theirs);
  await runIn(cell(page, 0), 'DROP TABLE beh_t');
});

test('Untitled is kept by the server, for any port; what a browser kept moves there once', async ({ page, browser }) => {
  await open(page);
  await runIn(cell(page, 0), 'SELECT 41 AS not_kept');
  await write(cell(page, 0), 'SELECT 42 AS untitled_kept');
  const data = process.env.NOTEBOOK_DATA!;
  const kept = (file: string) => {
    try {
      return readFileSync(`${data}/${file}`, 'utf8');
    } catch {
      return '';
    }
  };
  await expect.poll(() => kept('untitled.json'), { timeout: 5000 }).toContain('untitled_kept');
  // queries run aren't kept
  expect(kept('history.json')).toBe('');

  // a browser that has nothing of its own (another origin: another port, or a free one) gets it from the server
  const other = await browser.newContext();
  const second = await other.newPage();
  await open(second, { fresh: false });
  await expect(cell(second, 0).locator('.cm-content')).toHaveText('SELECT 42 AS untitled_kept');
  await other.close();

  // a browser that kept Untitled itself, before the server did: it moves to the server; the History an older page kept
  // there is removed
  const older = await browser.newContext();
  await older.addInitScript(() => {
    if (sessionStorage.getItem('seeded')) return;
    sessionStorage.setItem('seeded', '1');
    localStorage.setItem('pintaildb-notebook-history', JSON.stringify([{ sql: 'SELECT 7 AS from_the_browser', at: Date.now() + 60_000, ok: true, ms: 1, notebook: null }]));
    localStorage.setItem('pintaildb-notebook-scratch', JSON.stringify({ cells: [{ id: 'b', kind: 'sql', source: 'SELECT 8 AS newer_here' }], at: Date.now() + 60_000 }));
  });
  const third = await older.newPage();
  await open(third, { fresh: false });
  await expect(cell(third, 0).locator('.cm-content')).toHaveText('SELECT 8 AS newer_here');
  expect(await third.evaluate(() => [localStorage.getItem('pintaildb-notebook-history'), localStorage.getItem('pintaildb-notebook-scratch')])).toEqual([null, null]);
  expect(readFileSync(`${data}/untitled.json`, 'utf8')).toContain('newer_here');
  expect(kept('history.json')).toBe('');
  await older.close();
});

test('in a narrow window the sidebar is a drawer', async ({ page }) => {
  await page.setViewportSize({ width: 420, height: 800 });
  await open(page);
  await expect(page.locator('.side')).toHaveCount(0);
  const toggle = page.getByRole('button', { name: 'Show or hide the sidebar' });
  await toggle.click();
  await expect(page.locator('.side')).toBeVisible();
  await page.keyboard.press('Escape');
  await expect(page.locator('.side')).toHaveCount(0);
  await toggle.click();
  await page.locator('.drawer-scrim').click({ position: { x: 400, y: 400 } });
  await expect(page.locator('.side')).toHaveCount(0);
  // the header stays one row
  const bar = await page.locator('header.bar').boundingBox();
  expect(bar!.height).toBeLessThanOrEqual(52);
});

test('a column of doubles shows its decimals once, grouped, and the full value on hover', async ({ page }) => {
  await open(page);
  const first = cell(page, 0);
  await runIn(first, 'SELECT * FROM (VALUES (3151307.8100000056::DOUBLE), (191.9::DOUBLE), (2.5::DOUBLE)) t(x)');
  const total = first.getByRole('cell', { name: '3,151,307.81', exact: true });
  await expect(total).toBeVisible();
  await expect(total).toHaveAttribute('title', '3151307.8100000056');
  await expect(first.getByRole('cell', { name: '191.90', exact: true })).toBeVisible();
  await expect(first.getByRole('cell', { name: '2.50', exact: true })).toBeVisible();
});

test('Shift+Enter below a tall result scrolls to the new cell, and no completions pop up after a run', async ({ page }) => {
  await open(page);
  const first = cell(page, 0);
  await write(first, 'SELECT range AS n FROM range(500)');
  await first.locator('.cm-content').press('Shift+Enter');
  const next = cell(page, 1);
  await expect(next.locator('.cm-content')).toBeFocused();
  await expect(next.locator('.cm-content')).toBeInViewport();

  await next.locator('.cm-content').pressSequentially('SELECT * FROM rang', { delay: 0 });
  await next.locator('.cm-content').press('Escape');
  await next.locator('.cm-content').press('ControlOrMeta+Enter');
  await expect(meta(next)).toContainText('Error');
  await page.waitForTimeout(500);
  await expect(page.locator('.cm-tooltip-autocomplete')).toHaveCount(0);
});

test('a stopped query is not an error, and a statement says what it did', async ({ page }) => {
  await open(page);
  const first = cell(page, 0);
  await write(first, 'SELECT count(*) FROM range(1000000000000)');
  await first.getByRole('button', { name: 'Run cell' }).click();
  await expect(meta(first)).toContainText('Running');
  await first.getByRole('button', { name: 'Stop the query' }).click();
  await expect(meta(first)).toContainText('Stopped after');
  await expect(first.locator('pre.err')).toHaveCount(0);

  await runIn(first, 'CREATE OR REPLACE TEMP TABLE h AS SELECT * FROM range(1234)');
  await expect(meta(first)).toContainText('1,234 rows changed');
});

test('the file keeps the tab open and the chart picked, and opens with them', async ({ page }) => {
  await open(page);
  await page.getByRole('button', { name: 'New', exact: true }).click();
  await page.locator('#notebook-name').fill('e2e-view');
  await page.locator('#notebook-name').press('Enter');
  await expect(page.locator('.title')).toHaveText('e2e-view.pnb');
  const first = cell(page, 0);
  await runIn(first, "SELECT * FROM (VALUES ('a', 1, 10), ('b', 2, 20), ('c', 3, 30)) t(k, n, m)");
  await first.getByRole('tab', { name: 'Chart' }).click();
  await first.getByRole('combobox', { name: 'Chart' }).selectOption('line');
  await first.getByRole('group', { name: 'Y columns' }).getByRole('button', { name: 'm', exact: true }).click();
  await expect(page.locator('.save')).toHaveText('Saved');
  const path = `${process.env.NOTEBOOK_DIR}/e2e-view.pnb`;
  await expect.poll(() => readNotebook(path).cells[0].view?.chart?.kind).toBe('line');
  const view = readNotebook(path).cells[0].view;
  expect(view.tab).toBe('chart');
  expect(view.chart.y).toEqual([1, 2]);

  // opened again and run: the Chart tab, a line of n and m
  await page.reload();
  await expect(page.locator('.title')).toHaveText('e2e-view.pnb');
  await page.getByRole('button', { name: 'Run all' }).click();
  await expect(first.getByRole('tab', { name: 'Chart' })).toHaveAttribute('aria-selected', 'true');
  await expect(first.getByRole('combobox', { name: 'Chart' })).toHaveValue('line');
  await expect(first.getByRole('group', { name: 'Y columns' }).getByRole('button', { name: 'm', exact: true })).toHaveAttribute('aria-pressed', 'true');
  // back to Table: the tab is no longer kept, the chart still is
  await first.getByRole('tab', { name: 'Table' }).click();
  await expect.poll(() => readNotebook(path).cells[0].view?.tab ?? 'table').toBe('table');
  expect(readNotebook(path).cells[0].view.chart.kind).toBe('line');
});

test('the filter box keeps the loaded rows that have the text, in any column or one', async ({ page }) => {
  await open(page);
  const first = cell(page, 0);
  await runIn(first, "SELECT range AS n, CASE WHEN range % 10 = 3 THEN 'three' ELSE 'other' END AS word FROM range(100)");
  const filter = first.getByRole('searchbox', { name: 'Filter the rows loaded' });
  await filter.fill('THREE');
  await expect(first.locator('.more[role=status]')).toContainText('10 of the 100 rows have “THREE”');
  await expect(first.locator('.row').first().locator('.num')).toHaveText('4');
  // in n only: 3, 13, 23, … 93, and 30 to 39
  await first.getByRole('combobox', { name: 'Filter in' }).selectOption({ label: 'in n' });
  await filter.fill('3');
  await expect(first.locator('.more[role=status]')).toContainText('19 of the 100 rows have “3” in n');
  // with a sort: the matches in its order
  await first.getByRole('button', { name: /^n BIGINT/ }).click();
  await first.getByRole('button', { name: /^n BIGINT/ }).click();
  await expect(first.locator('.row').first().locator('.num')).toHaveText('94');
  await filter.press('Escape');
  await expect(filter).toHaveValue('');
  await expect(first.locator('.more[role=status]').filter({ hasText: 'have' })).toHaveCount(0);
});

test('a data file dropped on the page goes into the notebook folder and a cell reads it', async ({ page }) => {
  await open(page);
  const csv = 'city,people\nPune,7\nLeeds,8\n';
  const drop = async (name: string, text: string) => {
    const transfer = await page.evaluateHandle(
      ([name, text]) => {
        const t = new DataTransfer();
        t.items.add(new File([text], name, { type: 'text/csv' }));
        return t;
      },
      [name, text],
    );
    await page.locator('main#cells').dispatchEvent('dragenter', { dataTransfer: transfer });
    await expect(page.locator('.dropping')).toBeVisible();
    await page.locator('main#cells').dispatchEvent('drop', { dataTransfer: transfer });
    await expect(page.locator('.dropping')).toHaveCount(0);
  };
  const cells = page.locator('section.cell');
  const before = await cells.count();
  await drop('e2e-cities.csv', csv);
  await expect(cells).toHaveCount(before + 1);
  const added = cells.filter({ hasText: "'e2e-cities.csv'" });
  await expect(meta(added)).toContainText('2 rows');
  await expect(added.locator('.cm-content')).toHaveText("SELECT * FROM 'e2e-cities.csv' LIMIT 100");
  expect(readFileSync(`${process.env.NOTEBOOK_DIR}/e2e-cities.csv`, 'utf8')).toBe(csv);
  // the same file again is read where it is; another of that name is kept beside it
  await drop('e2e-cities.csv', csv);
  await expect(cells).toHaveCount(before + 2);
  await expect(cells.filter({ hasText: "'e2e-cities.csv'" })).toHaveCount(2);
  await drop('e2e-cities.csv', 'city,people\nOslo,1\n');
  await expect(page.locator('.toast')).toContainText('Kept as e2e-cities-2.csv');
  await expect(meta(cells.filter({ hasText: "'e2e-cities-2.csv'" }))).toContainText('1 row');
  // not a data file: said, and no cell
  await drop('notes.txt', 'hello');
  await expect(page.locator('.toast')).toContainText('Drop a CSV, TSV, Parquet or JSON file');
  await expect(cells).toHaveCount(before + 3);
});

test('a named cell is read by its name in later cells, and the file keeps the name', async ({ page }) => {
  await open(page);
  await page.getByRole('button', { name: 'New', exact: true }).click();
  await page.locator('#notebook-name').fill('e2e-named');
  await page.locator('#notebook-name').press('Enter');
  await expect(page.locator('.title')).toHaveText('e2e-named.pnb');
  const first = cell(page, 0);
  await first.getByRole('button', { name: 'Name the result' }).click();
  const input = first.getByRole('textbox', { name: "Name of the cell's result" });
  // not a plain name: said, and kept for a fix
  await input.fill('2 bad');
  await input.press('Enter');
  await expect(first.getByRole('alert')).toContainText('not starting with a digit');
  await input.fill('fruit');
  await input.press('Enter');
  await expect(first.getByRole('button', { name: 'Rename fruit' })).toBeVisible();
  await runIn(first, "CREATE OR REPLACE TEMP TABLE basket AS SELECT * FROM (VALUES ('pear', 3), ('fig', 5)) t(name, n);\nSELECT name, n * 2 AS twice FROM basket");
  await page.getByRole('button', { name: '+ SQL' }).last().click();
  const second = cell(page, 1);
  await runIn(second, 'SELECT sum(twice) AS total FROM fruit');
  await expect(meta(second)).toContainText('1 row');
  await expect(second.locator('.row .td').first()).toHaveText('16');
  // the editor offers the name
  await write(second, 'SELECT * FROM fru');
  await expect(page.locator('.cm-tooltip-autocomplete')).toContainText('fruit');
  await page.keyboard.press('Escape');
  // another cell can't take a name in use
  await second.getByRole('button', { name: 'Name the result' }).click();
  await second.getByRole('textbox', { name: "Name of the cell's result" }).fill('FRUIT');
  await second.getByRole('textbox', { name: "Name of the cell's result" }).press('Enter');
  await expect(second.getByRole('alert')).toHaveText('Another cell has this name');
  await second.getByRole('textbox', { name: "Name of the cell's result" }).press('Escape');

  await expect(page.locator('.save')).toHaveText('Saved');
  const path = `${process.env.NOTEBOOK_DIR}/e2e-named.pnb`;
  await expect.poll(() => readNotebook(path).cells[0].name).toBe('fruit');
  expect(readNotebook(path).cells[1].name).toBeUndefined();

  // renamed and run again: the old name is gone
  await first.getByRole('button', { name: 'Rename fruit' }).click();
  await input.fill('fruits');
  await input.press('Enter');
  await first.getByRole('button', { name: 'Run cell' }).click();
  await expect(first.getByRole('button', { name: 'Stop the query' })).toHaveCount(0);
  await runIn(second, 'SELECT count(*) FROM fruit');
  await expect(second.locator('.err')).toContainText('fruit');
  await runIn(second, 'SELECT count(*) AS n FROM fruits');
  await expect(second.locator('.row .td').first()).toHaveText('2');
});

test('a column profile counts NULLs and values, and draws numbers as a histogram', async ({ page }) => {
  await open(page);
  const first = cell(page, 0);
  await runIn(first, "SELECT range AS n, CASE WHEN range % 4 = 0 THEN NULL WHEN range % 4 = 1 THEN 'one' ELSE 'two' END AS word FROM range(100)");
  await first.getByRole('button', { name: 'Profile of word' }).click();
  const word = first.getByRole('region', { name: 'Profile of word' });
  await expect(word).toContainText('of all 100 rows');
  await expect(word.locator('.stats')).toContainText('NULL25 (25.0%)');
  await expect(word.locator('.stats')).toContainText('Distinct2');
  await expect(word.getByRole('row').first()).toContainText('two50');
  // another column in its place; numbers with many values make a histogram
  await first.getByRole('button', { name: 'Profile of n' }).click();
  const n = first.getByRole('region', { name: 'Profile of n' });
  await expect(word).toHaveCount(0);
  await expect(n.locator('.stats')).toContainText('Mean49.5');
  await expect(n.getByRole('img', { name: /Histogram of n, 20 bars from 0 to 99/ })).toBeVisible();
  // of the rows a filter keeps
  await first.getByRole('searchbox', { name: 'Filter the rows loaded' }).fill('one');
  await expect(n).toContainText('of the 25 rows the filter keeps');
  await n.getByRole('button', { name: 'Close the profile' }).click();
  await expect(n).toHaveCount(0);
});

test('a range of cells copies as tab-separated text, the table as Markdown', async ({ page }) => {
  await page.context().grantPermissions(['clipboard-read', 'clipboard-write']);
  await open(page);
  const first = cell(page, 0);
  await runIn(first, "SELECT * FROM (VALUES (1, 'a|b', NULL), (2, 'tab\there', 'x'), (3, 'c', 'y')) t(id, txt, other)");
  const grid = first.getByRole('table');
  const at = (row: number, column: number) => grid.locator('.row').nth(row).locator('.td').nth(column);
  await at(0, 0).click();
  await at(1, 1).click({ modifiers: ['Shift'] });
  await expect(first.locator('.pick')).toContainText('2 rows × 2 columns');
  await expect(grid.locator('.inrange')).toHaveCount(4);
  await page.keyboard.press('ControlOrMeta+c');
  await expect.poll(() => page.evaluate(() => navigator.clipboard.readText())).toBe('1\ta|b\n2\t"tab\there"');
  // Shift+arrows grow it
  await page.keyboard.press('Shift+ArrowRight');
  await expect(first.locator('.pick')).toContainText('2 rows × 3 columns');
  await page.keyboard.press('Escape');
  await expect(grid.locator('.inrange')).toHaveCount(0);

  await first.locator('.copy:not(.columns) summary').click();
  await first.getByRole('button', { name: /^Markdown table/ }).click();
  await expect(first.locator('.copied')).toContainText('Copied 3 rows as a Markdown table');
  expect(await page.evaluate(() => navigator.clipboard.readText())).toBe(
    '| id | txt | other |\n| --- | --- | --- |\n| 1 | a\\|b | NULL |\n| 2 | tab\there | x |\n| 3 | c | y |',
  );
  await first.locator('.copy:not(.columns) summary').click();
  await first.getByRole('button', { name: /^Tab-separated text/ }).click();
  await expect.poll(() => page.evaluate(() => navigator.clipboard.readText())).toBe('id\ttxt\tother\n1\ta|b\t\n2\t"tab\there"\tx\n3\tc\ty');
});

test('the outline lists headings and named cells, and goes to one', async ({ page }) => {
  await open(page);
  // a Markdown cell with headings, before the SQL cell
  await page.getByRole('button', { name: '+ Markdown' }).first().click();
  const md = cell(page, 0);
  const first = cell(page, 1);
  await md.locator('.cm-content').pressSequentially('# Review\n\n```\n# not one\n```\n\n## Totals', { delay: 0 });
  await md.locator('.cm-content').press('Escape');
  await first.getByRole('button', { name: 'Name the result' }).click();
  await first.getByRole('textbox', { name: "Name of the cell's result" }).fill('numbers');
  await first.getByRole('textbox', { name: "Name of the cell's result" }).press('Enter');
  const outline = page.getByRole('navigation', { name: 'Outline' });
  await expect(outline.getByRole('button')).toHaveText(['Review', 'Totals', /as\s+numbers/]);
  await outline.getByRole('button', { name: /numbers/ }).click();
  await expect(first.locator('.cm-content')).toBeFocused();
  await expect(outline.getByRole('button', { name: /numbers/ })).toHaveAttribute('aria-current', 'location');
});

test('Find goes through the matches in every cell, and Replace changes them', async ({ page }) => {
  await open(page);
  await write(cell(page, 0), 'SELECT 1 AS apple');
  await page.getByRole('button', { name: '+ SQL' }).last().click();
  await write(cell(page, 1), "SELECT 'Apple pie', 'apple' AS apple");
  await page.keyboard.press('ControlOrMeta+Shift+f');
  const find = page.getByRole('searchbox', { name: 'Find in cells' });
  await expect(find).toBeFocused();
  await find.fill('apple');
  const count = page.getByRole('search', { name: 'Find in the notebook' }).getByRole('status');
  await expect(count).toHaveText('1 of 4 · 2 cells');
  await page.getByRole('button', { name: 'Match case' }).click();
  await expect(count).toHaveText('1 of 3 · 2 cells');
  await find.press('Enter');
  await find.press('Enter');
  await expect(count).toHaveText('2 of 3 · 2 cells');
  // replace this one, then the rest
  await page.getByRole('button', { name: 'Show Replace' }).click();
  await page.getByRole('textbox', { name: 'Replace with' }).fill('pear');
  await page.getByRole('button', { name: 'Replace', exact: true }).click();
  await expect(cell(page, 1).locator('.cm-content')).toHaveText("SELECT 'Apple pie', 'pear' AS apple");
  await expect(count).toHaveText(/of 2 · 2 cells/);
  await page.getByRole('button', { name: 'Replace all' }).click();
  await expect(cell(page, 0).locator('.cm-content')).toHaveText('SELECT 1 AS pear');
  await expect(cell(page, 1).locator('.cm-content')).toHaveText("SELECT 'Apple pie', 'pear' AS pear");
  await expect(count).toHaveText('No matches');
  await find.press('Escape');
  await expect(find).toHaveCount(0);
});

test('Format SQL lays a cell out, and Ctrl/⌘+Z takes it back', async ({ page }) => {
  await open(page);
  const first = cell(page, 0);
  await write(first, "select a, b from (select 1 a, 2 b) t where a = 1 and b = 2");
  await first.locator('.cm-content').press('Shift+Alt+KeyF');
  await expect(first.locator('.cm-line')).toHaveText(['SELECT a, b', 'FROM (', '  SELECT 1 a, 2 b', ') t', 'WHERE a = 1 AND b = 2']);
  await first.locator('.cm-content').press('ControlOrMeta+z');
  await expect(first.locator('.cm-content')).toHaveText('select a, b from (select 1 a, 2 b) t where a = 1 and b = 2');
  // from the cell's menu too
  await first.hover();
  await page.getByRole('button', { name: 'More for cell 1' }).click();
  await page.getByRole('menuitem', { name: /Format SQL/ }).click();
  await expect(first.locator('.cm-line').first()).toHaveText('SELECT a, b');
});

test('the cells that read a named cell run again from its header, and a reader of one not run says so', async ({ page }) => {
  await open(page);
  const first = cell(page, 0);
  await first.getByRole('button', { name: 'Name the result' }).click();
  await first.getByRole('textbox', { name: "Name of the cell's result" }).fill('src_rows');
  await first.getByRole('textbox', { name: "Name of the cell's result" }).press('Enter');
  await write(first, 'SELECT 1 AS n');
  // a reader before its source has run: the hint runs the source, then the reader
  await page.getByRole('button', { name: '+ SQL' }).last().click();
  const second = cell(page, 1);
  await second.getByRole('button', { name: 'Name the result' }).click();
  await second.getByRole('textbox', { name: "Name of the cell's result" }).fill('doubled');
  await second.getByRole('textbox', { name: "Name of the cell's result" }).press('Enter');
  await runIn(second, 'SELECT n * 2 AS m FROM src_rows');
  await expect(second.locator('.notrun')).toContainText('src_rows');
  await second.getByRole('button', { name: 'Run it, then this cell' }).click();
  await expect(second.locator('.row .td').first()).toHaveText('2');
  // a reader of the reader: run again with them
  await page.getByRole('button', { name: '+ SQL' }).last().click();
  const third = cell(page, 2);
  await runIn(third, 'SELECT m + 1 AS k FROM doubled');
  await expect(third.locator('.row .td').first()).toHaveText('3');
  await write(first, 'SELECT 10 AS n');
  await first.getByRole('button', { name: 'Run cell' }).click();
  await expect(first.locator('.row .td').first()).toHaveText('10');
  await first.getByRole('button', { name: 'Run the 2 cells that read it' }).click();
  await expect(second.locator('.row .td').first()).toHaveText('20');
  await expect(third.locator('.row .td').first()).toHaveText('21');
});

test('the eye beside a table shows its row count and first rows', async ({ page }) => {
  await open(page);
  const first = cell(page, 0);
  await runIn(first, "CREATE OR REPLACE TABLE peek_me AS SELECT range AS id, CASE WHEN range = 0 THEN NULL ELSE 'v' || range END AS label FROM range(25)");
  await page.getByLabel('Find a table or column').fill('peek_me');
  const tree = page.getByRole('list', { name: 'Tables and columns' });
  await tree.getByRole('button', { name: 'First rows of peek_me' }).click();
  const peek = page.getByRole('dialog', { name: 'First rows of peek_me' });
  await expect(peek).toContainText('25 rows');
  await expect(peek.locator('tbody tr')).toHaveCount(10);
  await expect(peek.locator('tbody tr').first()).toContainText('NULL');
  await page.keyboard.press('Escape');
  await expect(peek).toHaveCount(0);
  // Query adds a cell that selects from it
  await tree.getByRole('button', { name: 'First rows of peek_me' }).click();
  await peek.getByRole('button', { name: 'Query' }).click();
  await expect(cell(page, 1).locator('.cm-content')).toContainText('FROM peek_me');
});

test('Ctrl/⌘+K lists commands by name, and Enter runs the one picked', async ({ page }) => {
  await open(page);
  await write(cell(page, 0), 'select 1 as a');
  await page.keyboard.press('ControlOrMeta+k');
  const input = page.getByRole('combobox', { name: 'Command' });
  await expect(input).toBeFocused();
  await input.fill('format');
  await expect(page.getByRole('option').first()).toHaveText(/Format SQL of this cell/);
  await input.press('Enter');
  await expect(input).toHaveCount(0);
  await expect(cell(page, 0).locator('.cm-content')).toHaveText('SELECT 1 AS a');
  // arrows move; Escape closes and runs nothing
  await page.keyboard.press('ControlOrMeta+k');
  await input.fill('add cell');
  await expect(page.getByRole('option')).toHaveText([/Add a cell that runs another notebook/, /Add a SQL cell/, /Add an input cell/, /Add a Markdown cell/]);
  await input.press('ArrowDown');
  await input.press('ArrowDown');
  await expect(page.getByRole('option', { name: /input/ })).toHaveAttribute('aria-selected', 'true');
  await input.press('Escape');
  await expect(input).toHaveCount(0);
  await expect(page.locator('section.cell')).toHaveCount(1);
  // run all, by name
  await page.keyboard.press('ControlOrMeta+k');
  await input.fill('run all');
  await input.press('Enter');
  await expect(meta(cell(page, 0))).toContainText('1 row');
});

test('an input cell is read as $name, and changing it runs the cells that read it', async ({ page }) => {
  await open(page);
  await page.getByRole('button', { name: 'New', exact: true }).click();
  await page.locator('#notebook-name').fill('e2e-inputs');
  await page.locator('#notebook-name').press('Enter');
  await expect(page.locator('.title')).toHaveText('e2e-inputs.pnb');
  const first = cell(page, 0);
  await runIn(first, "CREATE OR REPLACE TABLE inp_sales AS SELECT ['north', 'south', 'east'][range % 3 + 1] AS region, range AS amount FROM range(30)");
  // a reader of `$low` before there is an input: the hint adds one, above the cell
  await page.getByRole('button', { name: '+ SQL' }).last().click();
  const reader = cell(page, 1);
  await reader.getByRole('button', { name: 'Name the result' }).click();
  await reader.getByRole('textbox', { name: "Name of the cell's result" }).fill('big');
  await reader.getByRole('textbox', { name: "Name of the cell's result" }).press('Enter');
  await runIn(reader, 'SELECT count(*) AS n FROM inp_sales WHERE amount >= $low');
  await expect(reader.locator('.notrun')).toContainText('No input is named $low');
  await reader.getByRole('button', { name: 'Add an input $low' }).click();
  // the hint opens the Inputs panel's form, the name filled in, to be a cell before the reader
  await page.getByRole('form', { name: 'New input' }).getByRole('button', { name: 'Create input' }).click();
  const low = cell(page, 1);
  await expect(low.getByRole('button', { name: 'Rename $low' })).toBeVisible();
  await low.getByRole('combobox', { name: 'Kind of $low' }).selectOption('number');
  // a cell that reads the reader's name runs again with it
  await page.getByRole('button', { name: '+ SQL' }).last().click();
  const after = cell(page, 3);
  await runIn(after, 'SELECT n * 10 AS tens FROM big');
  await expect(low.locator('.users')).toHaveText('Runs 2 cells when it changes');
  const value = low.getByRole('textbox', { name: 'Value of $low' });
  await value.fill('abc');
  await expect(low.getByRole('alert')).toHaveText('Digits, with a - or a . if any');
  await value.fill('25');
  await value.press('Enter');
  await expect(cell(page, 2).locator('.row .td').first()).toHaveText('5');
  await expect(after.locator('.row .td').first()).toHaveText('50');

  // a choice: the values of a query, of the kind of its column
  await page.getByRole('button', { name: '+ Input' }).last().click();
  const region = cell(page, 4);
  await region.getByRole('textbox', { name: 'Name of the input' }).fill('region');
  await region.getByRole('textbox', { name: 'Name of the input' }).press('Enter');
  await region.getByRole('combobox', { name: 'Kind of $region' }).selectOption('choice');
  await region.getByLabel('Values of').fill('SELECT DISTINCT region FROM inp_sales ORDER BY 1');
  await region.getByLabel('Values of').press('Enter');
  // a few values are pills
  const pick = region.getByRole('radiogroup', { name: 'Value of $region' });
  await expect(pick.getByRole('radio')).toHaveText(['east', 'north', 'south']);
  await page.getByRole('button', { name: '+ SQL' }).last().click();
  const total = cell(page, 5);
  await runIn(total, 'SELECT sum(amount) AS total FROM inp_sales WHERE region = $region');
  await expect(total.locator('.row .td').first()).toHaveText('NULL');
  await pick.getByRole('radio', { name: 'south' }).click();
  await expect(pick.getByRole('radio', { name: 'south' })).toHaveAttribute('aria-checked', 'true');
  await expect(total.locator('.row .td').first()).toHaveText('145');

  // the file keeps the inputs, their kind and their value
  await expect(page.locator('.save')).toHaveText('Saved');
  const path = `${process.env.NOTEBOOK_DIR}/e2e-inputs.pnb`;
  await expect
    .poll(() => readNotebook(path).cells.filter((c: { kind: string }) => c.kind === 'input'))
    .toEqual([
      expect.objectContaining({ kind: 'input', name: 'low', source: '25', input: { type: 'number' } }),
      expect.objectContaining({ kind: 'input', name: 'region', source: 'south', input: { type: 'choice', sql: 'SELECT DISTINCT region FROM inp_sales ORDER BY 1', of: 'text' } }),
    ]);
});

test('the notebook exports as an HTML report with its charts, or as Markdown', async ({ page }) => {
  await open(page);
  await page.getByRole('button', { name: '+ Markdown' }).first().click();
  await cell(page, 0).locator('.cm-content').pressSequentially('# Shop review\n\nSold **per shop**.', { delay: 0 });
  await cell(page, 0).locator('.cm-content').press('Escape');
  const sql = cell(page, 1);
  await runIn(sql, "SELECT * FROM (VALUES ('a', 10, '<b>x</b>'), ('b', 20, NULL), ('c', 5, 'z')) t(shop, sold, note)");
  await sql.getByRole('tab', { name: 'Chart' }).click();
  await expect(sql.locator('svg').first()).toBeVisible();
  // a cell not run
  await page.getByRole('button', { name: '+ SQL' }).last().click();
  await write(cell(page, 2), 'SELECT 42 AS answer');

  await page.getByRole('button', { name: 'Notebook menu' }).click();
  await page.getByRole('menuitem', { name: 'Export as a report…' }).click();
  const dialog = page.getByRole('dialog', { name: 'Export as a report' });
  await dialog.getByLabel('Rows of each result, at most').selectOption('10');
  let downloading = page.waitForEvent('download');
  await dialog.getByRole('button', { name: 'Export' }).click();
  let download = await downloading;
  expect(download.suggestedFilename()).toBe('Untitled.html');
  const html = readFileSync(await download.path(), 'utf8');
  expect(html).toContain('<h1>Shop review</h1>');
  expect(html).toContain('<strong>per shop</strong>');
  expect(html).toContain('<pre class="sql"><code>SELECT * FROM (VALUES');
  expect(html).toContain('<td>&lt;b&gt;x&lt;/b&gt;</td>');
  expect(html).toContain('<td class="null">NULL</td>');
  expect(html).toContain('3 rows');
  expect(html).toMatch(/<figure class="chart"><svg[^>]*>/);
  expect(html).toContain('<p class="note">Not run.</p>');
  expect(html).toContain("default-src 'none'");
  expect(html).not.toContain('<script');
  await expect(dialog).toHaveCount(0);

  // Markdown, without the SQL, after running every cell
  await page.keyboard.press('ControlOrMeta+k');
  await page.getByRole('combobox', { name: 'Command' }).fill('export report');
  await page.getByRole('combobox', { name: 'Command' }).press('Enter');
  await dialog.getByLabel(/Markdown/).check();
  await dialog.getByLabel('The SQL of each cell').uncheck();
  await dialog.getByLabel('Run all cells first').check();
  downloading = page.waitForEvent('download');
  await dialog.getByRole('button', { name: 'Export' }).click();
  download = await downloading;
  expect(download.suggestedFilename()).toBe('Untitled.md');
  const md = readFileSync(await download.path(), 'utf8');
  expect(md).toContain('# Untitled\n\n# Shop review\n\nSold **per shop**.');
  expect(md).toContain('| shop | sold | note |\n| --- | --- | --- |\n| a | 10 | &lt;b&gt;x&lt;/b&gt; |\n| b | 20 | NULL |');
  expect(md).toContain('*1 row*\n\n| answer |');
  expect(md).not.toContain('SELECT');
});

test('the editor completes $ with the inputs and shows a value on hover; Save as gives a copy other values', async ({ page }) => {
  for (const name of ['e2e-north', 'e2e-south']) rmSync(`${process.env.NOTEBOOK_DIR}/${name}.pnb`, { force: true });
  await open(page);
  await page.getByRole('button', { name: 'New', exact: true }).click();
  await page.locator('#notebook-name').fill('e2e-north');
  await page.locator('#notebook-name').press('Enter');
  await expect(page.locator('.title')).toHaveText('e2e-north.pnb');
  await page.getByRole('button', { name: '+ Input' }).first().click();
  const input = cell(page, 0);
  await input.getByRole('textbox', { name: 'Name of the input' }).fill('area');
  await input.getByRole('textbox', { name: 'Name of the input' }).press('Enter');
  await input.getByRole('textbox', { name: 'Value of $area' }).fill('north');
  await input.getByRole('textbox', { name: 'Value of $area' }).press('Enter');
  const sql = cell(page, 1);
  await write(sql, 'SELECT $ar');
  await expect(page.locator('.cm-tooltip-autocomplete')).toContainText("$areatext = 'north'");
  // the list is asked for again when the catalog is read (after the notebook opened): it takes keys once that settles
  await page.waitForTimeout(1500);
  await page.keyboard.press('Enter');
  await expect(sql.locator('.cm-content')).toHaveText('SELECT $area');
  await sql.locator('.cm-content').press('ControlOrMeta+Enter');
  await expect(sql.locator('.row .td').first()).toHaveText('north');
  // over the end of the line, where `$area` is
  const line = sql.locator('.cm-line').first();
  const at = await line.evaluate((el) => {
    const walker = document.createTreeWalker(el, NodeFilter.SHOW_TEXT);
    for (let node = walker.nextNode(); node; node = walker.nextNode()) {
      const i = node.textContent!.indexOf('area');
      if (i < 0) continue;
      const range = document.createRange();
      range.setStart(node, i);
      range.setEnd(node, i + 4);
      const r = range.getBoundingClientRect();
      return { x: r.x + r.width / 2, y: r.y + r.height / 2 };
    }
    return null;
  });
  await page.mouse.move(at!.x, at!.y);
  await expect(page.locator('.cm-input-hover')).toHaveText("$area · text = 'north'");

  // a copy with another value: it runs with it, and the file has it
  await expect(page.locator('.save')).toHaveText('Saved');
  await page.getByRole('button', { name: 'Notebook menu' }).click();
  await page.getByRole('menuitem', { name: 'Save as…' }).click();
  await page.locator('#notebook-name').fill('e2e-south');
  const value = page.getByRole('group', { name: 'Inputs in the copy' }).getByRole('textbox');
  await expect(value).toHaveValue('north');
  await value.fill('south');
  await page.getByRole('button', { name: 'Save', exact: true }).click();
  await expect(page.locator('.title')).toHaveText('e2e-south.pnb');
  await expect(cell(page, 1).locator('.row .td').first()).toHaveText('south');
  const file = (name: string) => readNotebook(`${process.env.NOTEBOOK_DIR}/${name}.pnb`).cells[0].source;
  expect(file('e2e-south')).toBe('south');
  expect(file('e2e-north')).toBe('north');
});

test('an input changed during Run all runs its cells after it, and choices leave an open result open', async ({ page }) => {
  await open(page);
  const first = cell(page, 0);
  await runIn(first, 'CREATE OR REPLACE TABLE q_kinds AS SELECT * FROM (VALUES (1), (2), (3)) t(k)');
  await page.getByRole('button', { name: '+ Input' }).last().click();
  const k = cell(page, 1);
  await k.getByRole('textbox', { name: 'Name of the input' }).fill('k');
  await k.getByRole('textbox', { name: 'Name of the input' }).press('Enter');
  await k.getByRole('combobox', { name: 'Kind of $k' }).selectOption('choice');
  await page.getByRole('button', { name: '+ SQL' }).last().click();
  const slow = cell(page, 2);
  await write(slow, 'SELECT count(*) AS n FROM range(300000000)');
  await page.getByRole('button', { name: '+ SQL' }).last().click();
  const reader = cell(page, 3);
  await runIn(reader, 'SELECT $k * 100 AS hundred');
  await expect(reader.locator('.row .td').first()).toHaveText('NULL');
  // a result left open in a cell: reading the choices doesn't close it
  await page.getByRole('button', { name: '+ SQL' }).last().click();
  const big = cell(page, 4);
  await runIn(big, 'SELECT range AS r FROM range(1000000)');
  await expect(meta(big)).toContainText('rows so far');
  await k.getByLabel('Values of').fill('SELECT k FROM q_kinds ORDER BY k');
  await k.getByLabel('Values of').press('Enter');
  const pick = k.getByRole('radiogroup', { name: 'Value of $k' });
  await expect(pick.getByRole('radio')).toHaveText(['1', '2', '3']);
  await big.getByRole('table').evaluate((grid) => (grid.scrollTop = grid.scrollHeight));
  await expect(meta(big)).not.toContainText('5,000 rows so far');
  await expect(big.locator('.err')).toHaveCount(0);

  // during Run all, a new value waits its turn, then its cells run with it
  await page.getByRole('button', { name: 'Run all' }).click();
  await expect(slow.getByRole('button', { name: 'Stop the query' })).toBeVisible();
  await pick.getByRole('radio', { name: '2' }).click();
  await expect(reader.locator('.row .td').first()).toHaveText('200', { timeout: 30_000 });
});

test('Run this and below runs from a cell on; hidden columns stay hidden and out of copies and reports', async ({ page }) => {
  await page.context().grantPermissions(['clipboard-read', 'clipboard-write']);
  await open(page);
  const first = cell(page, 0);
  await write(first, 'SELECT 1 AS one');
  await page.getByRole('button', { name: '+ SQL' }).last().click();
  const second = cell(page, 1);
  await write(second, "SELECT 2 AS a, 'secret' AS b, 3 AS c");
  await second.hover();
  await page.getByRole('button', { name: 'More for cell 2' }).click();
  await page.getByRole('menuitem', { name: 'Run this and below' }).click();
  await expect(second.locator('.row .td')).toHaveText(['2', 'secret', '3']);
  await expect(meta(first)).toHaveCount(0);

  await second.locator('.columns summary').click();
  await second.getByRole('group', { name: 'Columns shown' }).getByLabel('b').uncheck();
  await expect(second.locator('.columns summary')).toHaveAttribute('aria-label', 'Columns, 1 hidden');
  await expect(second.locator('.columns summary .hid')).toHaveText('1 hidden');
  await expect(second.locator('.row .td')).toHaveText(['2', '3']);
  await page.keyboard.press('Escape');
  await second.locator('.copy:not(.columns) summary').click();
  await second.getByRole('button', { name: /^Tab-separated text/ }).click();
  await expect.poll(() => page.evaluate(() => navigator.clipboard.readText())).toBe('a\tc\n2\t3');
  // kept over a run again, and in the report
  await second.getByRole('button', { name: 'Run cell' }).click();
  await expect(second.locator('.row .td')).toHaveText(['2', '3']);
  await page.getByRole('button', { name: 'Notebook menu' }).click();
  await page.getByRole('menuitem', { name: 'Export as a report…' }).click();
  const downloading = page.waitForEvent('download');
  await page.getByRole('dialog', { name: 'Export as a report' }).getByRole('button', { name: 'Export' }).click();
  const html = readFileSync(await (await downloading).path(), 'utf8');
  expect(html).not.toContain('<td>secret</td>');
  expect(html).not.toContain('<th>b<span>');
  expect(html).toContain('<td class="num">3</td>');
});

test('the tables panel shows keys, NOT NULL, defaults, comments and row counts, and profiles a column', async ({ page }) => {
  await open(page);
  await runIn(
    cell(page, 0),
    "CREATE OR REPLACE TABLE dp_people (id INTEGER PRIMARY KEY, email VARCHAR UNIQUE, name VARCHAR NOT NULL, tier VARCHAR DEFAULT 'free'); " +
      "COMMENT ON TABLE dp_people IS 'who signed up'; COMMENT ON COLUMN dp_people.tier IS 'billing plan'; " +
      "INSERT INTO dp_people SELECT range, 'u' || range, 'n' || range, CASE WHEN range % 4 = 0 THEN NULL WHEN range % 2 = 0 THEN 'pro' ELSE 'free' END FROM range(1200)",
  );
  const panel = page.locator('aside.data');
  await panel.getByLabel('Find a table or column').fill('dp_people');
  const row = panel.locator('.row', { hasText: 'dp_people' });
  await expect(row.locator('.rows')).toHaveText('1.2K rows');
  await panel.getByRole('button', { name: 'Columns of dp_people' }).click();
  const columns = panel.getByRole('list', { name: 'Columns of dp_people' });
  await expect(panel.locator('.comment')).toHaveText('who signed up');
  await expect(columns.locator('li', { hasText: /^id/ }).locator('.key')).toHaveText('PK');
  await expect(columns.locator('li', { hasText: /^email/ }).locator('.key')).toHaveText('UQ');
  await expect(columns.locator('li', { hasText: /^name/ }).locator('.about')).toHaveText('not null');
  await expect(columns.locator('li', { hasText: /^tier/ }).locator('.about')).toHaveText("default 'free' · billing plan");

  // a column's profile, under it: of all the table's rows, read without closing a cell's result
  await panel.getByRole('button', { name: 'Profile of tier' }).click();
  const profile = panel.getByRole('region', { name: 'Profile of tier' });
  await expect(profile).toContainText('of all 1,200 rows');
  await expect(profile).toContainText('300 (25.0%)');
  await expect(profile.locator('.top th')).toHaveText(['free', 'pro']);
  await panel.getByRole('button', { name: 'Profile of id' }).click();
  await expect(panel.getByRole('region', { name: 'Profile of id' }).getByRole('img', { name: /^Histogram of id/ })).toBeVisible();
  await expect(profile).toHaveCount(0);

  // a click on a column name still goes into the cell being edited
  await write(cell(page, 0), 'SELECT ');
  await columns.getByRole('button', { name: /^email/ }).click();
  await expect(cell(page, 0).locator('.cm-content')).toHaveText('SELECT email');

  // in a narrower window the panel is a drawer from the right, which Escape closes
  await page.setViewportSize({ width: 900, height: 800 });
  await expect(panel).toHaveCount(0);
  await page.getByRole('button', { name: 'Show or hide the inputs and tables' }).click();
  await expect(panel).toBeVisible();
  expect((await panel.boundingBox())!.x + (await panel.boundingBox())!.width).toBeCloseTo(900, 0);
  await page.keyboard.press('Escape');
  await expect(panel).toHaveCount(0);
  await runIn(cell(page, 0), 'DROP TABLE dp_people');
});

test('the tabs, the filter, Columns, Copy and Export share one bar over the table', async ({ page }) => {
  await open(page);
  const first = cell(page, 0);
  await runIn(first, 'SELECT range AS a, range * 2 AS b, range * 3 AS c, range * 4 AS d, range * 5 AS e, range * 6 AS f FROM range(20)');
  const bar = first.locator('.bar');
  const tops = async () =>
    Promise.all(
      [bar.getByRole('tab', { name: 'Table' }), bar.getByRole('searchbox', { name: 'Filter the rows loaded' }), bar.locator('.columns summary'), bar.locator('summary', { hasText: 'Copy' }), bar.locator('summary', { hasText: 'Export' })].map(
        async (l) => Math.round((await l.boundingBox())!.y + (await l.boundingBox())!.height / 2),
      ),
    );
  // in a wide cell, all in one row
  await page.getByRole('button', { name: 'Show or hide the sidebar' }).click();
  await page.getByRole('button', { name: 'Show or hide the inputs and tables' }).click();
  await expect(page.locator('.side')).toHaveCount(0);
  await expect(page.locator('aside.data')).toHaveCount(0);
  await expect(first.getByRole('tab', { name: 'Table' })).toBeInViewport();
  const centers = await tops();
  expect(Math.max(...centers) - Math.min(...centers)).toBeLessThanOrEqual(2);
  await expect(first.locator('.tabs')).toHaveCount(0);

  // with many columns, Columns finds one by name; hidden ones are counted
  await bar.locator('.columns summary').click();
  const menu = first.getByRole('group', { name: 'Columns shown' });
  await menu.getByRole('searchbox', { name: 'Find a column' }).fill('e');
  await expect(menu.locator('.col')).toHaveText([/^\s*e/]);
  await menu.getByLabel('e').uncheck();
  await expect(menu.locator('.foot')).toContainText('1 of 6 hidden');
  await menu.getByRole('button', { name: 'Show all' }).click();
  await expect(menu.locator('.foot')).toContainText('6 columns');

  // on the Chart and Plan tabs, the tabs and Export keep a row of their own
  await bar.getByRole('tab', { name: 'Plan' }).click();
  await expect(first.locator('.tabs').getByRole('tab', { name: 'Plan' })).toHaveAttribute('aria-selected', 'true');
  await expect(first.locator('.tabs summary', { hasText: 'Export' })).toBeVisible();
});

test('a run cell runs another notebook here: its inputs given, its views read after, its failure placed', async ({ page }) => {
  const dir = process.env.NOTEBOOK_DIR;
  const prep = `${dir}/e2e-prep.pnb`;
  writeFileSync(
    prep,
    JSON.stringify({
      format: 'pintaildb-notebook/1',
      cells: [
        { id: 'i', kind: 'input', name: 'region', source: 'north', input: { type: 'text' } },
        { id: 't', kind: 'sql', source: "CREATE OR REPLACE TABLE e2e_runs AS SELECT * FROM (VALUES ('north', 1), ('south', 2), ('south', 3)) v(r, n)" },
        { id: 's', kind: 'sql', name: 'e2e_sales', source: 'SELECT * FROM e2e_runs WHERE r = $region' },
      ],
    }),
  );
  try {
    await open(page);
    await page.getByRole('button', { name: 'New', exact: true }).click();
    await page.locator('#notebook-name').fill('e2e-runner');
    await page.locator('#notebook-name').press('Enter');
    await expect(page.locator('.title')).toHaveText('e2e-runner.pnb');
    await page.getByRole('button', { name: '+ Run notebook' }).last().click();
    const runner = cell(page, 1);
    const pick = runner.getByRole('combobox', { name: 'Notebook to run' });
    // the notebook itself is not offered
    await expect(pick.locator('option', { hasText: 'e2e-runner.pnb' })).toHaveCount(0);
    await pick.selectOption('e2e-prep.pnb');
    const region = runner.getByRole('textbox', { name: 'Value for $region' });
    await expect(region).toHaveAttribute('placeholder', 'north');
    await region.fill('south');
    await region.press('Tab');
    await runner.getByRole('button', { name: 'Run the notebook' }).click();
    await expect(runner.getByRole('status')).toContainText('Ran 2 cells of e2e-prep.pnb');
    await expect(runner.getByRole('status')).toContainText('the cells below can read e2e_sales.');

    await page.getByRole('button', { name: '+ SQL' }).last().click();
    const reader = cell(page, 2);
    await runIn(reader, 'SELECT sum(n) AS total FROM e2e_sales');
    await expect(reader.locator('.row .td').first()).toHaveText('5');
    // laid out as an SQL cell: the run buttons are in one line down the page
    const left = async (button: Locator) => (await button.boundingBox())!.x;
    expect(await left(runner.getByRole('button', { name: 'Run the notebook' }))).toBe(await left(reader.getByRole('button', { name: 'Run cell' })));

    // kept in the file: the path is the source, the values its args
    await expect
      .poll(() => readNotebook(`${dir}/e2e-runner.pnb`).cells[1])
      .toMatchObject({ kind: 'run', source: 'e2e-prep.pnb', args: { region: 'south' } });

    // a failing cell stops the run and says which, and Run all stops there too
    const bad = readNotebook(prep);
    bad.cells[2].source = 'SELECT nope FROM e2e_runs';
    writeFileSync(prep, JSON.stringify(bad));
    await page.getByRole('button', { name: 'Run all' }).click();
    await expect(runner.getByRole('status')).toContainText('Failed at cell 3 of e2e-prep.pnb, line 1, column 8');
    await expect(runner.getByRole('button', { name: 'Open e2e-prep.pnb' })).toBeVisible();
    await expect(page.locator('.toast')).toContainText('Run all stopped at cell 2 (cell 3 of e2e-prep.pnb)');

    // Stop stops the cell of the notebook that is running, and says so
    bad.cells[2].source = 'SELECT count(*) FROM range(20000000000)';
    writeFileSync(prep, JSON.stringify(bad));
    await runner.getByRole('button', { name: 'Run the notebook' }).click();
    await runner.getByRole('button', { name: 'Stop the notebook' }).click();
    await expect(runner.getByRole('status')).toContainText(/Stopped at cell \d of e2e-prep.pnb: Interrupted!/);
  } finally {
    rmSync(prep, { force: true });
    rmSync(`${dir}/e2e-runner.pnb`, { force: true });
  }
});

test('a result older than what it reads says it is out of date, and runs again from there', async ({ page }) => {
  await open(page);
  const src = cell(page, 0);
  await src.getByRole('button', { name: 'Name the result' }).click();
  await src.getByRole('textbox', { name: "Name of the cell's result" }).fill('stale_src');
  await src.getByRole('textbox', { name: "Name of the cell's result" }).press('Enter');
  await runIn(src, 'SELECT 1 AS n');
  await page.getByRole('button', { name: '+ SQL' }).last().click();
  const reader = cell(page, 1);
  await runIn(reader, 'SELECT n * 2 AS m FROM stale_src');
  await expect(reader.locator('.row .td').first()).toHaveText('2');
  await expect(page.locator('.outdated')).toHaveCount(0);
  // the SQL edited: that cell is out of date, its readers not yet (the view is as it was)
  await write(src, 'SELECT 5 AS n');
  await expect(src.locator('.outdated')).toHaveText('Out of date: edited since it ran');
  await expect(reader.locator('.outdated')).toHaveCount(0);
  // run, the view changes: now the reader is
  await src.getByRole('button', { name: 'Run cell' }).click();
  await expect(src.locator('.row .td').first()).toHaveText('5');
  await expect(src.locator('.outdated')).toHaveCount(0);
  await expect(reader.locator('.outdated')).toHaveText('Out of date: stale_src changed since it ran');
  await expect(reader.locator('.result')).toHaveClass(/dated/);
  await reader.getByRole('button', { name: 'Run again' }).click();
  await expect(reader.locator('.row .td').first()).toHaveText('10');
  await expect(reader.locator('.outdated')).toHaveCount(0);
  // the same SQL run again changes no view: the reader stays as it is
  await src.getByRole('button', { name: 'Run cell' }).click();
  await expect(src.locator('.count')).toBeVisible();
  await expect(reader.locator('.outdated')).toHaveCount(0);

  // an input changed: its cells run again; one that fails stops the rest, which say why
  await page.getByRole('button', { name: '+ SQL' }).last().click();
  const cast = cell(page, 2);
  await runIn(cast, 'SELECT CAST($stale_k AS INTEGER) AS v');
  await cast.getByRole('button', { name: 'Add an input $stale_k' }).click();
  await page.getByRole('form', { name: 'New input' }).getByRole('button', { name: 'Create input' }).click();
  const k = cell(page, 2);
  const value = k.getByRole('textbox', { name: 'Value of $stale_k' });
  await value.fill('7');
  await value.press('Enter');
  await expect(cell(page, 3).locator('.row .td').first()).toHaveText('7');
  await page.getByRole('button', { name: '+ SQL' }).last().click();
  const echo = cell(page, 4);
  await runIn(echo, "SELECT $stale_k || '!' AS s");
  await expect(echo.locator('.row .td').first()).toHaveText('7!');
  await value.fill('x');
  await value.press('Enter');
  await expect(cell(page, 3).locator('.meta')).toContainText('Error');
  await expect(echo.locator('.outdated')).toHaveText('Out of date: $stale_k changed since it ran');
  // the command palette runs every cell out of date
  await page.keyboard.press('ControlOrMeta+k');
  const command = page.getByRole('combobox', { name: 'Command' });
  await command.fill('out of date');
  await expect(page.getByRole('option').first()).toHaveText(/Run the cell that is out of date/);
  await command.press('Enter');
  await expect(echo.locator('.row .td').first()).toHaveText('x!');
  await expect(page.locator('.outdated')).toHaveCount(0);
});

test('a result the page has not all of filters and sorts on the server, all its rows', async ({ page }) => {
  await open(page);
  const first = cell(page, 0);
  await runIn(first, 'SELECT range AS i FROM range(1000000)');
  await expect(meta(first)).toContainText('rows so far');
  const status = first.locator('.more[role=status]');
  // the query runs again, filtered: every row of the result with the text, not only those loaded
  await first.getByRole('searchbox', { name: 'Filter the rows loaded' }).fill('99999');
  await expect(status).toContainText('19 rows of the result have “99999”: the query ran again, filtered and sorted.');
  await expect(first.locator('.row .td').first()).toHaveText('99999');
  // and sorted, down
  await first.locator('.sortby').first().click();
  await first.locator('.sortby').first().click();
  await expect(status).toContainText('sorted by i ↓');
  await expect(first.locator('.row .td').first()).toHaveText('999999');
  // the filter cleared: all the rows, still sorted on the server
  await status.getByRole('button', { name: 'Clear filter' }).click();
  await expect(status).toContainText('All the rows of the result, sorted by i ↓');
  await expect(first.locator('.row .td').first()).toHaveText('999999');
  // the sort cleared too: the result as it ran
  await status.getByRole('button', { name: 'Clear sort' }).click();
  await expect(first.locator('.row .td').first()).toHaveText('0');
  await expect(status).toHaveCount(0);
  // a result read to its end filters in the page, as before
  await runIn(first, 'SELECT range AS i FROM range(50)');
  await first.getByRole('searchbox', { name: 'Filter the rows loaded' }).fill('4');
  await expect(first.locator('.more[role=status]')).toContainText('of the 50 rows have “4”');
});

test('a notebook that saves its results opens with them shown, until a cell runs again', async ({ page }) => {
  await open(page);
  await page.getByRole('button', { name: 'New', exact: true }).click();
  await page.locator('#notebook-name').fill('e2e-kept');
  await page.locator('#notebook-name').press('Enter');
  await expect(page.locator('.title')).toHaveText('e2e-kept.pnb');
  await runIn(cell(page, 0), "SELECT range AS n, 'v' || range AS s FROM range(1500)");
  await expect(meta(cell(page, 0))).toContainText('1,500 rows');
  await page.getByRole('button', { name: '+ SQL' }).last().click();
  await runIn(cell(page, 1), 'SELECT nope');
  await expect(meta(cell(page, 1))).toContainText('Error');
  await page.getByRole('button', { name: 'Notebook menu' }).click();
  await page.getByRole('menuitemcheckbox', { name: 'Save results in the file' }).click();
  await expect(page.locator('.save')).toHaveText('Saved');
  const path = `${process.env.NOTEBOOK_DIR}/e2e-kept.pnb`;
  const file = readNotebook(path);
  expect(file.results).toBe(true);
  expect(file.cells[0].output.rows).toBe(1500);
  expect(file.cells[0].output.done).toBe(true);
  expect(typeof file.cells[0].output.arrow).toBe('string');
  expect(file.cells[1].output.error.message).toContain('nope');

  // opened again: the rows kept (the first 1,000), and the error, without running anything
  await page.reload();
  await expect(page.locator('.title')).toHaveText('e2e-kept.pnb');
  await expect(meta(cell(page, 0))).toContainText('saved');
  await expect(meta(cell(page, 0))).toContainText('the first 1,000 of 1,500 rows');
  await expect(cell(page, 0).locator('.row .td').first()).toHaveText('0');
  await expect(meta(cell(page, 1))).toContainText('saved');
  // run: the rows now, no longer the kept ones
  await cell(page, 0).getByRole('button', { name: 'Run cell' }).click();
  await expect(meta(cell(page, 0))).not.toContainText('saved');
  await expect(meta(cell(page, 0))).toContainText('1,500 rows');

  // turned off: the file keeps none
  await page.getByRole('button', { name: 'Notebook menu' }).click();
  await page.getByRole('menuitemcheckbox', { name: 'Save results in the file' }).click();
  await expect(page.locator('.save')).toHaveText('Saved');
  const plain = readNotebook(path);
  expect(plain.results).toBeUndefined();
  expect(plain.cells[0].output).toBeUndefined();
});

test('text picked with Shift and an arrow shows, and the cursor line has no band over it', async ({ page }) => {
  await open(page);
  const editor = cell(page, 0).locator('.cm-content');
  await editor.click();
  await page.keyboard.press('ControlOrMeta+a');
  await page.keyboard.type('SELECT 42 AS answer');
  await page.keyboard.press('Home');
  await page.keyboard.press('Shift+ArrowRight');
  await page.keyboard.press('Shift+ArrowRight');
  await page.keyboard.press('Shift+ArrowRight');
  const picked = cell(page, 0).locator('.cm-selectionBackground').first();
  await expect(picked).toBeVisible();
  await expect(picked).not.toHaveCSS('background-color', 'rgba(0, 0, 0, 0)');
  await expect(cell(page, 0).locator('.cm-activeLine')).toHaveCSS('background-color', 'rgba(0, 0, 0, 0)');
});

test('a cell has no box, before and after it runs, light and dark', async ({ page }) => {
  for (const scheme of ['light', 'dark'] as const) {
    await page.emulateMedia({ colorScheme: scheme });
    await open(page);
    await page.locator('.add.end').getByRole('button', { name: '+ SQL' }).click();
    const first = page.locator('section.cell').first();
    await expect(first).not.toHaveClass(/(^| )on( |$)/);
    await runIn(cell(page, 0), 'SELECT 42 AS answer');
    await expect(meta(cell(page, 0))).toContainText('1 row');
    await page.locator('section.cell').last().locator('.cm-content').click();
    await expect(first).toHaveCSS('border-top-width', '0px');
    await expect(first).toHaveCSS('background-color', 'rgba(0, 0, 0, 0)');
  }
});

test('a named cell runs with the cells that read it, each after the cells it reads', async ({ page }) => {
  await open(page);
  const add = page.locator('.add.end').getByRole('button', { name: '+ SQL' });
  const named = async (target: Locator, name: string, sql: string) => {
    await write(target, sql);
    await target.getByRole('button', { name: 'Name the result' }).click();
    await target.getByRole('textbox', { name: "Name of the cell's result" }).fill(name);
    await target.getByRole('textbox', { name: "Name of the cell's result" }).press('Enter');
  };
  // A, then D above the B and C it joins: the page's order would run D too soon
  await named(cell(page, 0), 't1_dep', "SELECT 1 AS id, 'a' AS v");
  await add.click();
  await write(cell(page, 1), 'SELECT t2_dep.v AS b, t3_dep.v AS c FROM t2_dep JOIN t3_dep USING (id)');
  await add.click();
  await named(cell(page, 2), 't2_dep', "SELECT id, v || 'b' AS v FROM t1_dep");
  await add.click();
  await named(cell(page, 3), 't3_dep', "SELECT id, v || 'c' AS v FROM t1_dep");

  await cell(page, 0).getByRole('button', { name: 'More for cell 1' }).click();
  await page.getByRole('menuitem', { name: 'Run this and the cells that read t1_dep' }).click();
  for (const i of [0, 2, 3, 1]) await expect(meta(cell(page, i))).toContainText('1 row');
  await expect(cell(page, 1).locator('.row .td')).toHaveText(['ab', 'ac']);
  await expect(page.locator('.toast')).toHaveCount(0);
  // once A has run, its header runs the others alone
  await expect(cell(page, 0).getByRole('button', { name: 'Run the 3 cells that read it' })).toBeVisible();
});

test('a table drops from the tables panel once asked again, and a failed drop says why', async ({ page }) => {
  await open(page);
  await runIn(cell(page, 0), 'CREATE OR REPLACE TABLE drop_me AS SELECT * FROM range(3) r(i); CREATE TABLE drop_kept (k INTEGER PRIMARY KEY); CREATE TABLE drop_child (k INTEGER REFERENCES drop_kept (k)); CREATE OR REPLACE VIEW drop_view AS SELECT 1 AS v');
  const tree = page.getByRole('list', { name: 'Tables and columns' });
  await expect(tree.getByRole('button', { name: 'Drop drop_me' })).toHaveCount(1);
  // Cancel and Escape keep it
  await tree.getByRole('button', { name: 'Drop drop_me' }).click();
  const ask = page.getByRole('alertdialog', { name: 'Drop drop_me?' });
  await expect(ask).toContainText("Drop the table");
  await expect(ask.getByRole('button', { name: 'Cancel' })).toBeFocused();
  await ask.getByRole('button', { name: 'Cancel' }).click();
  await expect(ask).toHaveCount(0);
  await expect(tree.getByRole('button', { name: 'Drop drop_me' })).toBeFocused();
  await tree.getByRole('button', { name: 'Drop drop_me' }).click();
  await page.keyboard.press('Escape');
  await expect(ask).toHaveCount(0);
  // Drop drops it
  await tree.getByRole('button', { name: 'Drop drop_me' }).click();
  await ask.getByRole('button', { name: 'Drop', exact: true }).click();
  await expect(tree.getByRole('button', { name: 'Drop drop_me' })).toHaveCount(0);
  await runIn(cell(page, 0), "SELECT count(*) AS n FROM information_schema.tables WHERE table_name = 'drop_me'");
  await expect(cell(page, 0).locator('.row .td').first()).toHaveText('0');
  // a table another's foreign key points at: the engine refuses, and the panel says why and keeps it
  await tree.getByRole('button', { name: 'Drop drop_kept' }).click();
  const kept = page.getByRole('alertdialog', { name: 'Drop drop_kept?' });
  await kept.getByRole('button', { name: 'Drop', exact: true }).click();
  await expect(kept.getByRole('alert')).not.toBeEmpty();
  await expect(tree.getByRole('button', { name: 'Drop drop_kept' })).toHaveCount(1);
  // a view drops as a view
  await tree.getByRole('button', { name: 'Drop drop_view' }).click();
  await page.getByRole('alertdialog', { name: 'Drop drop_view?' }).getByRole('button', { name: 'Drop', exact: true }).click();
  await expect(tree.getByRole('button', { name: 'Drop drop_view' })).toHaveCount(0);
  await runIn(cell(page, 0), 'DROP TABLE drop_child; DROP TABLE drop_kept');
});

test('a schedule is set from the menu and kept in the file through saves', async ({ page }) => {
  await open(page);
  await page.getByRole('button', { name: 'New', exact: true }).click();
  await page.locator('#notebook-name').fill('e2e-scheduled');
  await page.locator('#notebook-name').press('Enter');
  await expect(page.locator('.title')).toHaveText('e2e-scheduled.pnb');
  const path = `${process.env.NOTEBOOK_DIR}/e2e-scheduled.pnb`;

  await page.getByRole('button', { name: 'Notebook menu' }).click();
  await page.getByRole('menuitem', { name: 'Schedule…' }).click();
  // a line cron can't read says why, and nothing is saved
  await page.locator('#schedule-line').fill('0 25 * * *');
  await page.getByRole('button', { name: 'Schedule', exact: true }).click();
  await expect(page.locator('.dialog .formerr')).toHaveText('hour: 25 is not from 0 to 23.');
  await page.locator('#schedule-line').fill('30 6 * * mon-fri');
  await page.locator('#schedule-line').press('Enter');
  await expect(page.locator('.dialog')).toHaveCount(0);
  await expect(page.locator('.save')).toHaveText('Saved');
  expect(readNotebook(path).schedule).toBe('30 6 * * mon-fri');

  // an edit saves the notebook again with its schedule
  await runIn(cell(page, 0), 'SELECT 7 AS n');
  await expect(page.locator('.save')).toHaveText('Saved');
  await expect.poll(() => readNotebook(path).cells[0].source).toBe('SELECT 7 AS n');
  expect(readNotebook(path).schedule).toBe('30 6 * * mon-fri');

  // opened again, the menu shows it
  await page.reload();
  await expect(page.locator('.title')).toHaveText('e2e-scheduled.pnb');
  await page.getByRole('button', { name: 'Notebook menu' }).click();
  await expect(page.getByRole('menuitem', { name: /Schedule…/ })).toContainText('30 6 * * mon-fri');

  // removed
  await page.getByRole('menuitem', { name: /Schedule…/ }).click();
  await page.getByRole('button', { name: 'Remove the schedule' }).click();
  await expect(page.locator('.save')).toHaveText('Saved');
  await expect.poll(() => readNotebook(path).schedule).toBeUndefined();
});

test('a cell expects something of its result: it fails when that does not hold, and Run all stops there', async ({ page }) => {
  await open(page);
  await page.getByRole('button', { name: 'New', exact: true }).click();
  await page.locator('#notebook-name').fill('e2e-expect');
  await page.locator('#notebook-name').press('Enter');
  await expect(page.locator('.title')).toHaveText('e2e-expect.pnb');
  const first = cell(page, 0);
  await write(first, 'SELECT * FROM range(3)');
  await page.getByRole('button', { name: '+ SQL' }).last().click();
  await write(cell(page, 1), "SELECT 'after' AS s");

  // rows = 0, set from the chip
  await first.getByRole('button', { name: 'Expect something of the result' }).click();
  await first.getByLabel('Expected').fill('x');
  await first.getByLabel('Expected').press('Enter');
  await expect(first.locator('.expecting .problem')).toHaveText('Rows are compared with a whole number.');
  await first.getByLabel('Expected').fill('0');
  await first.getByRole('button', { name: 'Set', exact: true }).click();
  await expect(first.getByRole('button', { name: 'Expect rows = 0; change' })).toBeVisible();
  await expect(page.locator('.save')).toHaveText('Saved');
  await expect.poll(() => readNotebook(`${process.env.NOTEBOOK_DIR}/e2e-expect.pnb`).cells[0].expect).toEqual({ of: 'rows', op: '=', value: '0' });

  // run: three rows, not none
  await first.getByRole('button', { name: 'Run cell' }).click();
  await expect(first.locator('.checked')).toHaveText('✗ Expected rows = 0, but there are 3 rows.');
  await expect(first.locator('.checked')).toHaveClass(/fail/);

  // Run all stops at it: the cell after doesn't run
  await page.getByRole('button', { name: 'Run all' }).click();
  await expect(page.getByRole('status').filter({ hasText: 'Run all stopped' })).toContainText('Run all stopped at cell 1 (not as expected)');
  await expect(meta(cell(page, 1))).toHaveCount(0);

  // the first value instead: the count, at least 3
  await first.getByRole('button', { name: 'Expect rows = 0; change' }).click();
  await first.getByLabel('What to check').selectOption('value');
  await first.getByLabel('How it compares').selectOption('>=');
  await first.getByLabel('Expected').fill('0');
  await first.getByLabel('Expected').press('Enter');
  // changed: the outcome shown was of the old expectation
  await expect(first.locator('.checked')).toHaveCount(0);
  await first.getByRole('button', { name: 'Run cell' }).click();
  await expect(first.locator('.checked')).toHaveText('✓ Expected the first value ≥ 0: it is 0.');

  // removed
  await first.getByRole('button', { name: /^Expect the first value/ }).click();
  await first.getByRole('button', { name: 'Remove', exact: true }).click();
  await expect(first.getByRole('button', { name: 'Expect something of the result' })).toBeVisible();
  await expect.poll(() => readNotebook(`${process.env.NOTEBOOK_DIR}/e2e-expect.pnb`).cells[0].expect).toBeUndefined();
});

test('a connection is set up from the sidebar, its secret kept out of the notebook file', async ({ page }) => {
  await open(page);
  await page.getByRole('button', { name: 'New', exact: true }).click();
  await page.locator('#notebook-name').fill('e2e-connections');
  await page.locator('#notebook-name').press('Enter');
  await expect(page.locator('.title')).toHaveText('e2e-connections.pnb');

  await page.getByRole('button', { name: 'Add a connection' }).click();
  const form = page.getByRole('dialog', { name: 'Add a connection' });
  await expect(form).toBeVisible();
  await form.getByLabel('Name').fill('api');
  await form.getByLabel('Kind').selectOption('http');
  await form.getByLabel('Bearer token').fill('very-secret-token');
  await form.getByLabel('For the URLs starting with (optional)').fill('https://api.example.com/');
  await expect(form.getByLabel('This notebook uses it')).toBeChecked();
  await form.getByRole('button', { name: 'Save' }).click();
  await expect(form).toBeHidden();

  const side = page.locator('#side-connections');
  await expect(side.getByText('api', { exact: true })).toBeVisible();
  await expect(side.getByText('HTTP(S)')).toBeVisible();
  await expect(side.getByLabel('This notebook uses api')).toBeChecked();
  await expect(page.locator('.save')).toHaveText('Saved');
  // the file names it, and holds no secret
  const file = `${process.env.NOTEBOOK_DIR}/e2e-connections.pnb`;
  await expect.poll(() => readNotebook(file).connections).toEqual(['api']);
  expect(readFileSync(file, 'utf8')).not.toContain('very-secret-token');

  // the check says which connection a URL uses
  await page.getByRole('button', { name: 'Add a connection' }).click();
  await form.getByLabel('Kind').selectOption('http');
  await form.getByLabel(/^Check a URL/).fill('https://api.example.com/v1/x.csv');
  await form.getByRole('button', { name: 'Check' }).click();
  await expect(form.getByRole('status')).toHaveText('Uses api.');
  await form.getByRole('button', { name: 'Cancel' }).click();

  // not used: out of the file
  await side.getByLabel('This notebook uses api').uncheck();
  await expect.poll(() => readNotebook(file).connections).toBeUndefined();

  // removed, after a confirmation
  await side.getByText('api', { exact: true }).hover();
  await side.getByRole('button', { name: 'Remove api' }).click();
  await side.getByRole('group', { name: 'Remove api?' }).getByRole('button', { name: 'Remove' }).click();
  await expect(side.getByText('api', { exact: true })).toHaveCount(0);
});

test('the Inputs panel makes an input, sets it within its range, and moves it between the panel and the cells', async ({ page }) => {
  await open(page);
  const first = cell(page, 0);
  await runIn(first, 'SELECT 100 * (1 - $disc) AS net');
  await expect(first.locator('.notrun')).toContainText('No input is named $disc');
  // the hint opens the form in the Inputs panel: the name filled in, the kind guessed from the SQL
  await first.getByRole('button', { name: 'Add an input $disc' }).click();
  const panel = page.locator('aside.data');
  await expect(panel.getByRole('tab', { name: /Inputs/ })).toHaveAttribute('aria-selected', 'true');
  const form = panel.getByRole('form', { name: 'New input' });
  await expect(form.getByLabel('Name, as SQL reads it')).toHaveValue('disc');
  await expect(form.getByRole('button', { name: 'Number' })).toHaveAttribute('aria-pressed', 'true');
  await form.getByLabel('Label').fill('Discount rate');
  await form.getByLabel('Value', { exact: true }).fill('0.1');
  await form.getByRole('textbox', { name: 'Smallest value' }).fill('0');
  await form.getByRole('textbox', { name: 'Largest value' }).fill('1');
  await form.getByLabel('Help').fill('Share of the price taken off.');
  await form.getByRole('checkbox', { name: /Also show it as a cell/ }).uncheck();
  await form.getByRole('button', { name: 'Create input' }).click();

  // in the panel alone: no cell for it among the others
  await expect(form).toHaveCount(0);
  await expect(page.locator('section.cell')).toHaveCount(1);
  await expect(first).toHaveAttribute('aria-label', 'Cell 1');
  const card = panel.getByRole('listitem').filter({ hasText: '$disc' });
  await expect(card).toContainText('Discount rate');
  await expect(card).toContainText('Share of the price taken off.');
  await expect(card).toContainText('Runs 1 cell when it changes');

  // a value outside its range isn't kept; one inside runs the cell that reads it
  const value = card.getByRole('textbox', { name: 'Value of Discount rate' });
  await value.fill('2');
  await value.press('Enter');
  await expect(card.getByRole('alert')).toHaveText('Between 0 and 1');
  await value.fill('0.25');
  await value.press('Enter');
  await expect(first.locator('.row .td').first()).toContainText('75');

  // the card under the pointer marks the cells that read it
  await card.hover();
  await expect(first).toHaveClass(/reads-hovered/);

  // ⋯ shows it as a cell, and the cell's ⋯ puts it back in the panel alone
  await card.getByRole('button', { name: 'More for $disc' }).click();
  await page.getByRole('menuitem', { name: 'Show as a cell in the notebook' }).click();
  await expect(page.locator('section.cell')).toHaveCount(2);
  const asCell = cell(page, 0);
  await expect(asCell.getByRole('button', { name: 'Rename $disc' })).toBeVisible();
  await expect(asCell.getByRole('textbox', { name: 'Value of $disc' })).toHaveValue('0.25');
  await asCell.getByRole('button', { name: 'More for cell 1' }).click();
  await page.getByRole('menuitem', { name: 'Show in the Inputs panel only' }).click();
  await expect(page.locator('section.cell')).toHaveCount(1);

  // opened again, a notebook with inputs in the panel alone opens on them
  await panel.getByRole('tab', { name: 'Tables' }).click();
  await page.reload();
  await expect(page.locator('section.cell').first()).toBeVisible();
  await expect(page.locator('aside.data').getByRole('tab', { name: /Inputs/ })).toHaveAttribute('aria-selected', 'true');
  const kept = page.locator('aside.data').getByRole('listitem').filter({ hasText: '$disc' });
  await expect(kept.getByRole('textbox', { name: 'Value of Discount rate' })).toHaveValue('0.25');

  // changed: a new label; then deleted
  await kept.getByRole('button', { name: 'More for $disc' }).click();
  await page.getByRole('menuitem', { name: 'Change…' }).click();
  const change = page.getByRole('form', { name: 'Change $disc' });
  await change.getByLabel('Label').fill('Discount');
  await change.getByRole('button', { name: 'Save' }).click();
  await expect(kept.getByRole('textbox', { name: 'Value of Discount' })).toHaveValue('0.25');
  await kept.getByRole('button', { name: 'More for $disc' }).click();
  await page.getByRole('menuitem', { name: 'Delete input' }).click();
  await expect(page.locator('aside.data')).toContainText('No inputs yet');
  await runIn(cell(page, 0), 'SELECT 1');
});

// at an address other than this computer's own, over HTTP, a browser has no navigator.clipboard (--listen)
test('cells and tables copy where the browser offers no clipboard', async ({ page }) => {
  await page.addInitScript(() => Object.defineProperty(Navigator.prototype, 'clipboard', { get: () => undefined }));
  await open(page);
  const first = cell(page, 0);
  await runIn(first, "SELECT 'one' AS a, 'two' AS b");
  expect(await page.evaluate(() => navigator.clipboard === undefined)).toBe(true);
  await first.getByRole('table').locator('.row').first().locator('.td').nth(1).click();
  await page.keyboard.press('ControlOrMeta+c');
  const editor = first.locator('.cm-content');
  await expect(page.locator('textarea[aria-hidden]')).toHaveCount(0);
  await editor.click();
  await editor.press('ControlOrMeta+a');
  await editor.press('ControlOrMeta+v');
  await expect(editor).toHaveText('two');
});

test('the status bar shows the page’s own version', async ({ page }) => {
  await open(page);
  const { version } = JSON.parse(readFileSync('package.json', 'utf8'));
  await expect(page.locator('footer')).toContainText(`Notebook ${version}`);
});

test('the data moves into the sidebar and back, and the choice stays', async ({ page }) => {
  await open(page);
  const panel = page.locator('aside.data');
  await dataInSidebar(page);
  await expect(page.locator('.left aside.data')).toBeVisible();
  await expect(panel).toHaveCount(1);
  await expect(page.getByRole('button', { name: 'Show or hide the inputs and tables' })).toHaveCount(0);
  await page.reload();
  await expect(page.locator('.left aside.data')).toBeVisible();
  await page.getByRole('button', { name: 'Notebook menu' }).click();
  await page.getByRole('menuitemradio', { name: 'Layout: Data on the right' }).click();
  await expect(page.locator('.switch')).toHaveCount(0);
  await expect(panel).toBeVisible();
  expect((await panel.boundingBox())!.x).toBeGreaterThan((await page.locator('main.cells').boundingBox())!.x);
});
