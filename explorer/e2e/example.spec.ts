// The viewer in example/: what changes here break in viewers that others make.

import { expect } from '@playwright/test';

import { drawn, hover, test } from './fixtures';

test.use({ baseURL: async ({ example }, use) => use(example) });

test.beforeEach(async ({ page }) => {
  await page.goto('./#dataset=water');
  await drawn(page);
});

test('has the options and components that it names', async ({ page }) => {
  await expect(page).toHaveTitle('Gulfo demo – Estuary atlas');
  await expect(page.getByRole('button', { name: 'Open other data' })).toHaveCount(0);
  await expect(page.getByRole('button', { name: 'Cite' })).toBeVisible();
  await hover(page, -60, 0);
  const note = page.getByTestId('note-0');
  await expect(note).toContainText(/m\s*\w+ (Marsh|Bank|Channel|Flat|Point).*Shore: Middle/);
  await expect(note).toContainText('Manager: Coast trust');
  // what the viewer reads by itself, once the pointer rests
  await expect(note).toContainText(/Up to \d\.\d\d m in the year/);
});

test('its overlays can be turned on and off, in any CRS', async ({ page }) => {
  await page.getByRole('button', { name: 'Basemap, overlays and projection' }).click();
  await expect(page.getByRole('menuitemcheckbox', { name: 'Reserves' })).toBeChecked();
  await page.getByRole('menuitemcheckbox', { name: 'Longitude and latitude' }).click();
  await expect(page.locator('.lines')).toHaveCount(1);
  await expect(page).toHaveURL(/overlay=reserves&overlay=lines/);
  await page.getByRole('menuitemradio', { name: 'Web Mercator' }).click();
  await drawn(page);
  await expect(page.locator('.lines')).toHaveCount(1);
});

test('its panels show the places that were chosen', async ({ page }) => {
  const stations = page.getByRole('region', { name: 'Stations' });
  await stations.getByRole('button', { name: 'Mill bridge' }).click();
  await expect(stations.getByRole('listitem').filter({ hasText: 'Mill bridge' })).toContainText(/\d\.\d\d m/);
  await stations.getByRole('button', { name: 'Compare all' }).click();
  await page.getByRole('tab', { name: 'How often' }).click();
  const shares = page.getByRole('list', { name: 'Share of the days' });
  await expect(shares.getByRole('listitem')).toHaveCount(3);
  const share = async () => Number.parseInt((await shares.locator('b').first().textContent())!);
  const before = await share();
  expect(before).toBeGreaterThan(5);
  expect(before).toBeLessThan(95);
  await page.getByRole('slider', { name: 'At least' }).fill('-0.5');
  expect(await share()).toBeGreaterThan(before);
  // another dataset has too few values along a dimension for it
  await page.getByRole('button', { name: /^Variable: / }).click();
  await page.getByRole('option', { name: /elevation|surface/i }).click();
  await drawn(page);
  await expect(page.getByText('This needs data for each day')).toBeVisible();
});
