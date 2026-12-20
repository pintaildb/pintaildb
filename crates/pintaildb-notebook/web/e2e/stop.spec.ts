// Stopping the server from the page: asked first, the open notebook saved, and not offered with --no-stop. And what the
// page does for one that stops when nobody uses it.
import { expect, test } from '@playwright/test';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { cell, write } from './helpers';
import { startServer } from './server';

test('the page stops the server after asking, with the latest edit saved', async ({ page }) => {
  const server = await startServer();
  try {
    await page.goto(server.url);
    await page.getByRole('button', { name: 'New', exact: true }).click();
    await page.locator('#notebook-name').fill('last-edit');
    await page.locator('#notebook-name').press('Enter');
    await expect(page.locator('.title')).toHaveText('last-edit.pnb');

    const ask = async () => {
      await page.getByRole('button', { name: 'Notebook menu' }).click();
      await page.getByRole('menuitem', { name: 'Stop the notebook server…' }).click();
    };
    // Cancel has the focus, so Enter by accident stops nothing
    await ask();
    const dialog = page.getByRole('dialog');
    await expect(dialog).toContainText('everyone using it');
    await expect(dialog).toContainText('in memory');
    await expect(dialog.getByRole('button', { name: 'Cancel' })).toBeFocused();
    await page.keyboard.press('Enter');
    await expect(dialog).toHaveCount(0);
    expect(server.process.exitCode).toBeNull();

    // a query runs, and an edit is not saved yet: the one ends, the other is saved
    await write(cell(page, 0), 'SELECT count(*) FROM range(100000000000) a, range(1000) b');
    await cell(page, 0).getByRole('button', { name: 'Run cell' }).click();
    await expect(cell(page, 0).getByRole('button', { name: 'Stop the query' })).toBeVisible();
    await ask();
    await expect(dialog).toContainText('the query running here ends');
    const ended = new Promise((done) => server.process.once('exit', done));
    await dialog.getByRole('button', { name: 'Stop the server' }).click();
    expect(await ended).toBe(0);
    await expect(page.getByText('The notebook server has stopped.')).toBeVisible();
    await expect(page.locator('.conn')).toHaveText('stopped');
    expect(readFileSync(join(server.folder, 'last-edit.pnb'), 'utf8')).toContain('range(100000000000)');
  } finally {
    server.end();
  }
});

test('a server started with --no-stop offers no stop', async ({ page }) => {
  const server = await startServer(['--no-stop']);
  try {
    await page.goto(server.url);
    await expect(cell(page, 0)).toBeVisible();
    await page.getByRole('button', { name: 'Notebook menu' }).click();
    await expect(page.getByRole('menuitem', { name: 'Save as…' })).toBeVisible();
    await expect(page.getByRole('menuitem', { name: 'Stop the notebook server…' })).toHaveCount(0);
  } finally {
    server.end();
  }
});

test('a page nobody touches says so, and tells why the server is gone', async ({ page }) => {
  const server = await startServer(['--stop-after', '2h']);
  try {
    await page.clock.install();
    await page.goto(server.url);
    await expect(cell(page, 0)).toBeVisible();
    const listing = async () => {
      const asked = page.waitForRequest((r) => r.url().endsWith('/api/notebooks'));
      await page.clock.fastForward(30_000);
      return (await asked).headers()['x-pintaildb-unattended'];
    };
    await listing();
    expect(await listing()).toBe('1');
    await page.mouse.move(200, 200);
    await page.mouse.move(220, 220);
    expect(await listing()).toBeUndefined();
    expect(await listing()).toBe('1');

    const ended = new Promise((done) => server.process.once('exit', done));
    server.process.kill();
    await ended;
    await page.clock.fastForward(30_000);
    await expect(page.getByRole('alert')).toContainText('stops by itself after 2 hours with nobody using it');
  } finally {
    server.end();
  }
});
