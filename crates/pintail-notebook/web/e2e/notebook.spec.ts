// The notebook from the browser: run, scroll, stop, save, explore, chart, export.
import { expect, test } from '@playwright/test';
import { readFileSync } from 'node:fs';
import { cell, meta, open, runIn, write } from './helpers';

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
  const file = JSON.parse(readFileSync(`${process.env.NOTEBOOK_DIR}/e2e-saved.pnb`, 'utf8'));
  expect(file.cells[0].source).toBe('SELECT 7 AS seven');

  await page.reload();
  await expect(page.locator('.title')).toHaveText('e2e-saved.pnb');
  await expect(cell(page, 0).locator('.cm-content')).toHaveText('SELECT 7 AS seven');
  await page.getByRole('button', { name: 'Run all' }).click();
  await expect(cell(page, 0).getByRole('cell', { name: '7', exact: true })).toBeVisible();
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
  await expect(tree.getByRole('button', { name: /amount/ })).toBeVisible();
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
  await first.locator('.cm-content').press('Escape');
  await write(first, 'SELECT * FROM lin');
  await first.locator('.cm-content').press('e');
  await expect(page.locator('.cm-tooltip-autocomplete')).toContainText('lineitem_e2e');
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
  await page.getByRole('button', { name: /^Theme: system/ }).click();
  await expect(html).toHaveCSS('color-scheme', 'light');
  await page.getByRole('button', { name: /^Theme: light/ }).click();
  await expect(html).toHaveCSS('color-scheme', 'dark');
  await expect(page.locator('body')).toHaveCSS('background-color', 'rgb(11, 12, 12)');
  // the choice stays over a reload
  await page.reload();
  await expect(page.getByRole('button', { name: /^Theme: dark/ })).toBeVisible();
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
  await shown.press('Enter');
  await expect(md.locator('.cm-content')).toBeFocused();
});
