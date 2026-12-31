import { cpSync, mkdirSync, readFileSync, renameSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import type { AddressInfo } from 'node:net';
import { join } from 'node:path';

import { expect, type Page } from '@playwright/test';

import { colors, drawn, hover, open, test, viewer } from './fixtures';

const demo = join(import.meta.dirname, '../demo');

test('the server takes browsers to its own library', async ({ page }) => {
  await page.goto('/');
  await expect(page).toHaveURL(/\/explorer\//);
  await drawn(page);
  await expect(page.getByText('Gulfo demo')).toBeVisible();
  expect(await colors(page)).toBeGreaterThan(20);
  // the server's own library needn't be in the address
  expect(new URL(page.url()).hash).not.toContain('url=');
});

for (const [name, note] of [
  ['cover', /Row \d+, column \d+/], ['water', /-?\d.*m\s*\w+ (Marsh|Bank|Channel|Flat|Point)/], ['temperature', /°C/], ['ice', /%/], ['land-loss', /No change|Lost/],
] as const) {
  test(`shows ${name}`, async ({ page }) => {
    await open(page, `dataset=${name}`);
    expect(await colors(page)).toBeGreaterThan(2);
    await hover(page, 40, 60);
    await expect(page.getByTestId('note-0')).toContainText(note);
  });
}

test('selectors follow the library, and the address follows them', async ({ page }) => {
  await open(page);
  await page.getByRole('button', { name: 'Previous Year' }).click();
  await drawn(page);
  await expect(page).toHaveURL(/dim\.year=2045/);
  await page.getByRole('button', { name: /^Variable: / }).click();
  await page.getByRole('option', { name: 'Water level' }).click();
  await drawn(page);
  await expect(page).toHaveURL(/dataset=water/);
  await page.getByLabel('Day', { exact: true }).first().fill('2024-03-05');
  await drawn(page);
  await expect(page).toHaveURL(/dim\.day=2024-03-05/);
  // the same address shows the same
  const url = page.url();
  await page.goto('about:blank');
  await page.goto(url);
  await drawn(page);
  await expect(page.getByLabel('Day', { exact: true }).first()).toHaveValue('2024-03-05');
  expect(page.url()).toBe(url);
});

test('selectors have what goes with the choices before them', async ({ page }) => {
  await open(page, 'dataset=elevation');
  const variable = page.getByRole('button', { name: /^Variable: / });
  await variable.click();
  await expect(page.getByRole('option')).toHaveText(['Land surface', 'Land cover', 'Land loss', 'Water level']);
  await page.keyboard.press('Escape');
  await page.getByRole('button', { name: /^Area: / }).click();
  await page.getByRole('option', { name: 'World' }).click();
  await drawn(page);
  // one thing isn't a choice
  await expect(variable).toHaveText('Air temperature');
  await expect(variable).toBeDisabled();
});

test('a click tells the values at a place', async ({ page }) => {
  await open(page);
  await hover(page);
  await page.mouse.down();
  await page.mouse.up();
  const chart = page.getByLabel(/^Chart along/);
  await expect(chart).toBeVisible();
  await page.getByRole('button', { name: /table/i }).click();
  await expect(page.getByRole('table')).toContainText('2025');
  await expect(page.getByRole('row')).toHaveCount(7);
});

/** Click the first map, off its middle by so much. */
async function click(page: Page, dx: number, dy: number) {
  const b = (await page.locator('[data-pane]').first().boundingBox())!;
  await page.locator('[data-pane]').first().click({ position: { x: b.width / 2 + dx, y: b.height / 2 + dy } });
}

const PLACES = { name: 'Places' };
const pins = (page: Page) => new URLSearchParams(new URL(page.url()).hash.slice(1)).getAll('place');

test('compares several places', async ({ page }) => {
  await open(page, 'dataset=temperature');
  const rows = page.getByRole('list', PLACES).getByRole('listitem');
  await click(page, 0, 0);
  await expect(rows).toHaveCount(1);
  await expect.poll(() => pins(page).length).toBe(1);
  // clicks add, and take away what was clicked before
  await click(page, 40, 0);
  await expect(rows).toHaveCount(2);
  await click(page, -80, -40);
  await expect(rows).toHaveCount(3);
  await click(page, -80, -40);
  await expect(rows).toHaveCount(2);
  await click(page, -60, 60);
  await expect(rows).toHaveCount(3);
  await expect(page.getByLabel(/^Chart along/)).toBeVisible();
  await expect.poll(() => pins(page).length).toBe(3);
  await page.getByRole('button', { name: 'Remove place 1' }).click();
  await expect(rows).toHaveCount(2);
  // the others keep their numbers
  await expect(page.getByTestId('place-2')).toBeVisible();
  await expect(page.getByTestId('place-3')).toBeVisible();
  await page.getByRole('button', { name: 'Show a table' }).click();
  await expect(page.getByRole('columnheader')).toHaveCount(3);
  // the address has them
  await expect.poll(() => pins(page).length).toBe(2);
  const before = pins(page);
  await page.goto('about:blank');
  await page.goBack();
  await drawn(page);
  await expect(rows).toHaveCount(2);
  expect(pins(page)).toEqual(before);
  await page.getByRole('button', { name: 'Clear all 2' }).click();
  await expect(rows).toHaveCount(0);
  await expect.poll(() => pins(page)).toEqual([]);
});

test('places stay when another grid or CRS is shown', async ({ page }) => {
  await open(page, 'dataset=elevation');
  await click(page, 0, 0);
  await expect(page.getByTestId('exact-0')).toContainText('m');
  await expect.poll(() => pins(page).length).toBe(1);
  const before = pins(page);
  // the same place on a grid of cells, and then in Web Mercator
  await page.getByRole('button', { name: /^Variable: / }).click();
  await page.getByRole('option', { name: 'Water level' }).click();
  await drawn(page);
  await expect(page.getByTestId('exact-0')).toContainText(/\d\sm.*(Marsh|Bank|Channel|Flat|Point)/);
  const cell = await page.getByTestId('exact-0').textContent();
  await page.goto(`${page.url()}&crs=web`);
  await page.reload();
  await drawn(page);
  await expect(page.getByTestId('exact-0')).toHaveText(cell!);
  expect(pins(page)).toEqual(before);
});

test('a place that other data do not cover waits', async ({ page }) => {
  await open(page, 'dataset=temperature&place=8.12,54.31&place=-100,40');
  await expect(page.getByTestId('place-2').getByTestId('exact-0')).toContainText('°C');
  await page.getByRole('button', { name: /^Area: / }).click();
  await page.getByRole('option', { name: 'Estuary' }).click();
  await drawn(page);
  await expect(page.getByTestId('place-2')).toContainText('Outside the data');
  expect(pins(page)).toEqual(['8.12,54.31', '-100,40']);
});

test('files on a plain web host have one place at a time, unless the settings allow more', async ({ page }) => {
  const files = 'url=/&direct=1&dataset=temperature';
  await open(page, `${files}&place=0,10&place=20,20`);
  const rows = page.getByRole('list', PLACES).getByRole('listitem');
  await expect(rows).toHaveCount(1);
  await click(page, 60, 0);
  await expect.poll(() => pins(page)).not.toEqual(['0,10']);
  await expect(rows).toHaveCount(1);
  await click(page, 60, 0);
  await expect(rows).toHaveCount(0);
  await viewer(page, { source: '../', maxPlaces: 3 });
  await page.goto('about:blank');
  await open(page, `${files}&place=0,10&place=20,20&place=40,0&place=50,0`);
  await expect(rows).toHaveCount(3);
  await expect(page.getByText('3 places at most')).toBeVisible();
  await click(page, 0, 0);
  await page.waitForTimeout(500);
  await expect(rows).toHaveCount(3);
});

test('the legend tells the class under the pointer', async ({ page }) => {
  await open(page, 'dataset=cover');
  const now = page.locator('aside li[aria-current=true]');
  await expect(now).toHaveCount(0);
  await hover(page, 40, 60);
  await expect(now).toHaveCount(1);
  await expect(page.getByTestId('note-0')).toContainText((await now.textContent())!);
  await page.mouse.move(5, 5);
  await expect(now).toHaveCount(0);
});

test('compares two maps', async ({ page }) => {
  await open(page);
  await page.getByRole('button', { name: 'Compare' }).click();
  await page.getByRole('menuitemradio', { name: 'Side by side' }).click();
  await expect(page.locator('[data-pane]')).toHaveCount(2);
  await page.getByRole('button', { name: 'Previous Year' }).click();
  await drawn(page);
  await expect(page).toHaveURL(/dim\.year=2050.*b\.dim\.year=2045.*compare=side/);
  await page.getByRole('button', { name: 'Compare' }).click();
  await page.getByRole('menuitemradio', { name: 'Swipe' }).click();
  await drawn(page);
  await expect(page).toHaveURL(/compare=swipe/);
});

test('uses a tool in place of a value', async ({ page }) => {
  await open(page);
  await page.getByRole('button', { name: 'Value' }).last().click();
  await page.getByRole('menuitemradio', { name: /Difference/ }).click();
  await drawn(page);
  await expect(page).toHaveURL(/tool=difference&tool\.dimension=year/);
  await hover(page);
  await expect(page.getByTestId('note-0')).toContainText(/-\d+/);
});

test('plays through time', async ({ page }) => {
  await open(page, 'dim.year=2025');
  await page.getByRole('button', { name: 'Play Year' }).click();
  await expect(page.getByRole('button', { name: 'Year: 2035' })).toBeVisible({ timeout: 10_000 });
  await page.getByRole('button', { name: 'Pause' }).click();
  await expect(page).toHaveURL(/dim\.year=20[34]/);
});

test('credits the data, with links', async ({ page }) => {
  const corner = page.locator('.ol-attribution');
  await open(page, 'dataset=elevation');
  const link = corner.getByRole('link', { name: 'Example Survey' });
  await expect(link).toHaveAttribute('href', 'https://example.org/survey');
  await expect(corner).toContainText('A test map');
  await page.getByRole('button', { name: 'Details' }).click();
  await expect(page.getByRole('complementary', { name: 'Details' }).getByRole('link', { name: 'Example Survey' })).toBeVisible();
});

test('credits the data behind a tool', async ({ page }) => {
  const corner = page.locator('.ol-attribution');
  // what is computed from the data credits it too
  await open(page, 'dataset=elevation&tool=difference&tool.dimension=year');
  await expect(corner.getByRole('link', { name: 'Example Survey' })).toBeVisible();
});

test('credits both maps of a swipe', async ({ page }) => {
  const corner = page.locator('.ol-attribution');
  // text isn't HTML; the corner of a swipe is that of both maps
  await open(page, 'dataset=temperature&compare=swipe&b.dataset=elevation');
  for (const k of [0, 1]) await expect(corner.nth(k)).toContainText(/Example <Weather> Office.*Example Survey/);
});

for (const slow of ['temperature', 'elevation']) {
  test(`starts where the first map is, even if ${slow} comes last`, async ({ page }) => {
    await page.route(new RegExp(`/api/v1/dataset\\?id=${slow}`), async (r) => {
      await new Promise((f) => setTimeout(f, 1500));
      await r.continue();
    });
    await open(page, 'dataset=temperature&compare=side&b.dataset=elevation');
    // all of the world, rather than an estuary
    await expect(page).toHaveURL(/at=/);
    const metres = Number(new URL(page.url()).hash.match(/at=[^&]*,([^,&]+)/)![1]);
    expect(metres).toBeGreaterThan(5000);
  });
}

test('changes colors, projection and basemap', async ({ page }) => {
  await open(page);
  await page.getByRole('button', { name: 'Colors and opacity' }).click();
  await page.getByRole('radio', { name: 'Magma' }).click();
  await expect(page).toHaveURL(/ramp=magma/);
  await page.keyboard.press('Escape');
  const layers = page.getByRole('button', { name: 'Basemap and projection' });
  await layers.click();
  await page.getByRole('menuitemradio', { name: 'Web Mercator' }).click();
  await drawn(page);
  await expect(page).toHaveURL(/crs=web/);
  await layers.click();
  await page.getByRole('menuitemradio', { name: 'None' }).click();
  await expect(page).toHaveURL(/basemap=none/);
  expect(await colors(page)).toBeGreaterThan(20);
});

test('shows a basemap for the theme', async ({ page }) => {
  await page.emulateMedia({ colorScheme: 'light' });
  const back = page.locator('.gulfo-basemap').first();
  await open(page);
  await expect(back).toHaveCSS('background-color', 'rgb(240, 240, 232)');
  await expect(page.locator('.ol-attribution').first()).toContainText('A test map');
  await page.emulateMedia({ colorScheme: 'dark' });
  await expect(back).toHaveCSS('background-color', 'rgb(16, 24, 32)');
  await page.getByRole('button', { name: 'Basemap and projection' }).click();
  await page.getByRole('menuitemradio', { name: 'Streets' }).click();
  await expect(page).toHaveURL(/basemap=streets/);
  await expect(back).toHaveCSS('background-color', 'rgb(248, 244, 240)');
});

test('settles when the data are out of view, or far away', async ({ page }) => {
  await open(page, 'at=10,40,40');
  // an array may have fewer overviews than its grid
  await open(page, 'at=8.2,54.1,3000');
  await page.reload();
  await drawn(page);
});

test('settles when the second map has another CRS, far from there', async ({ page }) => {
  // the world on the left; on the right a grid whose CRS can't place most of what is in view
  for (const at of ['0,0,90000', '-90,0,500']) {
    await page.goto('about:blank');
    await open(page, `dataset=temperature&compare=side&b.dataset=elevation&at=${at}`);
    await expect(page.locator('[data-pane][data-drawn]')).toHaveCount(2);
  }
});

test('tells about the data and how to use them', async ({ page }) => {
  await open(page, 'dataset=water');
  await page.getByRole('button', { name: 'Details' }).click();
  for (const [tab, text] of [['Structure', 'scenario'], ['Grid', 'EPSG:25832'], ['Storage', 'Chunks'], ['JSON', 'gulfo'], ['Requests', 'v1/']]) {
    await page.getByRole('tab', { name: tab }).click();
    await expect(page.getByRole('tabpanel', { name: tab })).toContainText(new RegExp(text!, 'i'));
  }
  await page.getByRole('button', { name: 'Use this data' }).click();
  await expect(page.getByRole('dialog')).toContainText('library.dataset("water")');
  await page.getByRole('tab', { name: 'Download' }).click();
  const csv = page.getByRole('link', { name: /CSV/ });
  const r = await page.request.get((await csv.getAttribute('href'))!);
  expect(r.ok()).toBe(true);
  expect((await r.text()).split('\n').length).toBeGreaterThan(600);
});

test('opens files from the disk', async ({ page }) => {
  await open(page);
  await page.getByRole('button', { name: 'Open' }).click();
  const [chooser] = await Promise.all([page.waitForEvent('filechooser'), page.getByRole('button', { name: /files/i }).first().click()]);
  await chooser.setFiles([join(demo, 'ice.gulfo')]);
  await expect(page.getByText('Ice concentration').first()).toBeVisible({ timeout: 15_000 });
  await drawn(page);
  await expect(page.getByText('Gulfo demo')).toHaveCount(0);
});

test('opens the folder of a library, and asks for it', async ({ page }, info) => {
  // files in folders such as `variable=ice`, as partitioned libraries have them
  const dir = info.outputPath('library');
  cpSync(demo, dir, { recursive: true });
  mkdirSync(join(dir, 'variable=ice/unit=percent'), { recursive: true });
  renameSync(join(dir, 'ice.gulfo'), join(dir, 'variable=ice/unit=percent/ice.gulfo'));
  const file = join(dir, 'gulfo-library.json');
  writeFileSync(
    file,
    JSON.stringify({ gulfo_library: 1, title: 'In folders', datasets: [{ href: 'variable=ice/unit=percent/ice.gulfo', id: 'ice', kind: 'file', title: 'Sea ice' }] }),
  );
  await open(page);
  const choose = async (button: string, path: string) => {
    await page.getByRole('button', { name: 'Open other data' }).click();
    const [chooser] = await Promise.all([page.waitForEvent('filechooser'), page.getByRole('button', { name: button, exact: true }).click()]);
    await chooser.setFiles(path);
  };
  await choose('Files', file);
  await expect(page.getByText(/open the folder that holds all of them/)).toBeVisible();
  await choose('Folder', dir);
  await expect(page.getByText('Ice concentration').first()).toBeVisible();
  await expect(page.getByText(/open the folder that holds/)).toHaveCount(0);
  await drawn(page);
  await expect(page.getByText('In folders').first()).toBeVisible();
});

test('a place without data says so', async ({ page }) => {
  // a corner of the picture, outside the study area
  await open(page, 'dataset=elevation&at=7.9329,54.2307,0.00003');
  await page.locator('[data-pane]').first().click();
  await expect(page.getByTestId('exact-0')).toContainText('No data');
  await expect(page.getByText(/There is no data here along year/)).toBeVisible();
  await expect(page.getByRole('button', { name: 'Compare' })).toBeVisible();
});

test('a table of many days has the rows in sight', async ({ page }) => {
  await open(page, 'dataset=water');
  await page.locator('[data-pane]').first().click();
  await expect(page.getByLabel(/^Chart along Day/)).toBeVisible();
  await page.getByRole('button', { name: 'Show a table' }).click();
  const table = page.getByRole('table');
  await expect(table).toHaveAttribute('aria-rowcount', '366');
  await expect(table).toContainText('2024-01-01');
  expect(await page.getByRole('row').count()).toBeLessThan(40);
  await page.getByLabel('Table along Day').evaluate((e) => (e.scrollTop = e.scrollHeight));
  await expect(page.locator('tr[aria-rowindex="366"]')).toBeInViewport();
  await expect(table).toContainText('2024-12-30');
});

test('offers the examples of a list elsewhere, and opens nothing else', async ({ page, baseURL }) => {
  const root = new URL('/', baseURL).href;
  await viewer(page, { features: { open: false }, examples: 'https://samples.example/list.json' });
  await page.route('https://samples.example/list.json', (r) =>
    r.fulfill({ json: [{ title: 'Marshes', url: root, description: 'A sample' }], headers: { 'Access-Control-Allow-Origin': '*' } }),
  );
  await page.goto('./');
  await page.getByRole('button', { name: 'Marshes' }).click();
  await drawn(page);
  await expect(page).toHaveURL(/#url=/);
  // one example is what is open: there is nothing to choose
  await expect(page.getByRole('button', { name: 'Open other data' })).toHaveCount(0);
  await page.reload();
  await drawn(page);
  await page.goto('about:blank');
  await page.goto('./#url=/another/');
  await expect(page.getByRole('button', { name: 'Marshes' })).toBeVisible();
  await expect(page.locator('[data-pane]')).toHaveCount(0);
});

test('another example can be opened from the first', async ({ page, baseURL }) => {
  const root = new URL('/', baseURL).href;
  const examples = [{ title: 'Everything', url: root }, { title: 'Marsh surface', url: `${root}elevation.gulfo` }];
  await viewer(page, { examples });
  await page.goto('./');
  await page.getByRole('button', { name: 'Everything' }).click();
  await drawn(page);
  await page.getByRole('button', { name: 'Open other data' }).click();
  await expect(page.getByLabel('Address', { exact: true })).toBeVisible();
  await expect(page.getByRole('button', { name: 'Everything' })).toContainText('Open now');
  await page.getByRole('button', { name: 'Marsh surface' }).click();
  await expect(page.getByRole('dialog')).toHaveCount(0);
  await expect(page).toHaveURL(/url=.*elevation\.gulfo/);
  await drawn(page);
});

test('offers the public samples beside the library', async ({ page }) => {
  await open(page);
  await page.getByRole('button', { name: 'Open other data' }).click();
  await expect(page.getByRole('dialog').getByRole('button', { name: 'A public sample' })).toBeVisible();
});

test('says when the list of examples is missing', async ({ page }) => {
  await viewer(page, { examples: 'https://samples.example/list.json' });
  await page.route('https://samples.example/list.json', (r) => r.fulfill({ json: {}, headers: { 'Access-Control-Allow-Origin': '*' } }));
  await page.goto('./');
  await expect(page.getByText("The list of examples didn't load")).toBeVisible();
  await expect(page.getByLabel('Address', { exact: true })).toBeVisible();
});

test('says which options are wrong, and uses the others', async ({ page }) => {
  await viewer(page, { source: '../', title: 'Marsh atlas', colours: {}, features: { chart: false } });
  await open(page);
  await expect(page.getByRole('alert')).toContainText('colours is not an option');
  await expect(page).toHaveTitle(/Marsh atlas/);
});

test('a page puts components of its own in place of others, and beside them', async ({ page, problems }) => {
  await viewer(
    page,
    `
    import { createElement as h, createExplorer, DefaultHoverContent, React, useExplorer, usePane, usePlaceSeries, usePlaceValues } from './gulfo-explorer.js';
    const Bars = () => h('ol', { 'data-testid': 'bars' }, usePlaceValues().map((v) => h('li', { key: v.place }, v.place + ': ' + v.text)));
    const Count = () => { const { lines, dim } = usePlaceSeries('year'); return h('p', { 'data-testid': 'count' }, lines.length + ' along ' + dim?.title); };
    const Notes = () => { const { state } = usePane(); const e = useExplorer(); return h('button', { onClick: () => e.select({ dataset: 'cover', dims: { year: 2030 } }) }, 'Go from ' + state.name); };
    const Broken = () => { throw new Error('oh no'); };
    window.explorer = createExplorer('#root', {
      source: '../',
      components: { HoverContent: (p) => h(React.Fragment, null, h(DefaultHoverContent, p), h('b', null, 'A note of ours')), StatusBar: null },
      panels: [
        { id: 'bars', title: 'Bars', component: Bars },
        { id: 'count', title: 'Count', component: Count },
        { id: 'notes', title: 'Notes', component: Notes, position: 'sidebar' },
        { id: 'broken', title: 'Broken', component: Broken, position: 'sidebar' },
      ],
      headerItems: [{ id: 'cite', component: () => h('button', null, 'Cite') }],
      onReady: (e) => { window.ready = e.view.get().opened.title; },
    });`,
  );
  await open(page, 'dataset=water');
  expect(await page.evaluate('window.ready')).toBe('Gulfo demo');
  await expect(page.getByRole('button', { name: 'Cite' })).toBeVisible();
  await expect(page.getByRole('contentinfo')).toHaveCount(0);
  // what fails says so in its own place
  await expect(page.getByRole('complementary').getByRole('alert')).toContainText("Broken can't be shown");
  expect(problems.splice(0)).toHaveLength(1);
  await page.getByRole('button', { name: /^Go from/ }).click();
  await drawn(page);
  await expect(page).toHaveURL(/dataset=cover.*dim\.year=2030/);

  await hover(page, 10, 10);
  await expect(page.getByTestId('note-0')).toContainText('A note of ours');
  await page.mouse.down();
  await page.mouse.up();
  await expect(page.getByRole('tab', { name: 'Chart' })).toHaveAttribute('aria-selected', 'true');
  await page.getByRole('tab', { name: 'Bars' }).click();
  await expect(page.getByTestId('bars')).toContainText(/1: \w/);
  await expect(page).toHaveURL(/panel=bars/);
  await page.reload();
  await expect(page.getByTestId('bars')).toContainText(/1: \w/);
  await page.getByRole('tab', { name: 'Count' }).click();
  await expect(page.getByTestId('count')).toHaveText('1 along Year');

  expect(problems.splice(0)).toHaveLength(1);
  await page.evaluate('window.explorer.destroy()');
  await expect(page.locator('#root')).toBeEmpty();
});

test('the note at the pointer tells of cells and shapes', async ({ page }) => {
  const area = { type: 'Feature', properties: { name: 'North arm', county: 'Kent', secret: 'x' }, geometry: { type: 'Polygon', coordinates: [[[0, 40], [20, 40], [20, 60], [0, 60], [0, 40]]] } };
  await page.route('**/area.geojson', (r) => r.fulfill({ json: area }));
  await viewer(
    page,
    `
    import { createElement as h, createExplorer, DefaultHoverContent, React, useHover } from './gulfo-explorer.js';
    const Rested = () => { const at = useHover(300); return h('i', { 'data-testid': 'rested' }, at ? 'rested' : 'moving'); };
    createExplorer('#root', {
      source: '../',
      hover: { cell: ['shore', 'id', 'nothing'] },
      components: { HoverContent: (p) => h(React.Fragment, null, h(DefaultHoverContent, p), h(Rested)) },
      overlays: [{ id: 'area', title: 'Study area', url: './area.geojson', visible: true, hover: ['county'] }],
    });`,
  );
  await open(page, 'dataset=water');
  await hover(page, 10, 10);
  const note = page.getByTestId('note-0');
  await expect(note).toContainText(/(Marsh|Bank|Channel|Flat|Point)( \d)?Cell 1\d{3}Shore: (West|Middle|East)/);
  await expect(note).toContainText('County: Kent');
  await expect(note).not.toContainText(/secret|nothing/i);
  await expect(page.getByTestId('rested')).toHaveText('rested');
  await page.getByRole('button', { name: 'Basemap, overlays and projection' }).click();
  await page.getByRole('menuitemcheckbox', { name: 'Study area' }).click();
  await page.keyboard.press('Escape');
  await hover(page, 20, 10);
  await expect(note).toContainText('Shore: ');
  await expect(note).not.toContainText('Kent');
});

test('features that are off have no controls', async ({ page }) => {
  await viewer(page, { source: '../', features: { legend: false, basemaps: false, zoom: false, scaleBar: false, statusBar: false, table: false } });
  await open(page, 'dataset=elevation');
  await click(page, 0, 0);
  await expect(page.getByRole('img', { name: /chart/i }).or(page.locator('section svg')).first()).toBeVisible();
  await expect(page.getByRole('button', { name: 'Show a table' })).toHaveCount(0);
  await expect(page.getByRole('button', { name: 'Zoom in' })).toHaveCount(0);
  await expect(page.locator('.ol-scale-line')).toHaveCount(0);
  await expect(page.getByRole('contentinfo')).toHaveCount(0);
  await expect(page.getByLabel('Legend')).toHaveCount(0);
  await page.getByRole('button', { name: 'Projection', exact: true }).click();
  await expect(page.getByRole('menuitemradio')).toHaveCount(2);
  await viewer(page, { source: '../', features: { basemaps: false, projection: false, inspect: false } });
  await page.reload();
  await drawn(page);
  await expect(page.getByRole('button', { name: 'Zoom in' })).toBeVisible();
  await expect(page.getByRole('button', { name: /projection|show the grid/i })).toHaveCount(0);
});

test('an overlay that fails to draw goes, and the map goes on', async ({ page }) => {
  const warnings: string[] = [];
  page.on('console', (m) => m.type() === 'warning' && warnings.push(m.text()));
  await viewer(
    page,
    `import { createExplorer, VectorLayer, VectorSource } from './gulfo-explorer.js';
    createExplorer('#root', {
      source: '../',
      overlays: [{ id: 'bad', title: 'Bad', visible: true, createLayer: () => new VectorLayer({ source: new VectorSource({ loader() { throw new Error('no shapes'); } }) }) }],
    });`,
  );
  await open(page);
  await expect.poll(() => warnings.filter((w) => w.includes("overlay can't be shown")).length).toBe(1);
  await page.getByRole('button', { name: 'Previous Year' }).click();
  await drawn(page);
  expect(await colors(page)).toBeGreaterThan(20);
});

test('shows overlays over the data, in any CRS', async ({ page }) => {
  const asked: string[] = [];
  page.on('request', (r) => r.url().includes('maps.example') && asked.push(r.url()));
  await page.route('**/area.geojson', (r) => r.fulfill({ json: { type: 'FeatureCollection', features: [] } }));
  await viewer(
    page,
    `
    import { createExplorer, VectorLayer, VectorSource } from './gulfo-explorer.js';
    window.made = [];
    createExplorer('#root', {
      source: '../',
      overlays: [
        { id: 'area', title: 'Study area', url: './area.geojson', visible: true },
        { id: 'roads', title: 'Roads', wms: { url: 'https://maps.example/wms', layers: 'roads', time: '2020' } },
        { id: 'own', title: 'Ours', createLayer: ({ projection }) => { window.made.push(projection.getCode()); return new VectorLayer({ source: new VectorSource() }); } },
      ],
    });`,
  );
  const area = page.waitForRequest('**/area.geojson');
  await open(page);
  await area;
  const menu = page.getByRole('button', { name: 'Basemap, overlays and projection' });
  await menu.click();
  await expect(page.getByRole('menuitemcheckbox', { name: 'Study area' })).toBeChecked();
  await page.getByRole('menuitemcheckbox', { name: 'Roads' }).click();
  await page.getByRole('menuitemcheckbox', { name: 'Ours' }).click();
  await page.getByRole('menuitemcheckbox', { name: 'Study area' }).click();
  await expect(page).toHaveURL(/overlay=roads&overlay=own/);
  await expect.poll(() => asked[0]).toMatch(/LAYERS=roads.*TIME=2020/);
  await page.getByRole('menuitemradio', { name: 'Web Mercator' }).click();
  await drawn(page);
  await expect.poll(() => page.evaluate('window.made.length')).toBe(2);
  expect(await page.evaluate('window.made[1]')).toBe('EPSG:3857');
  await page.reload();
  await drawn(page);
  await expect(page).toHaveURL(/overlay=roads&overlay=own/);
});

test('says what went wrong', async ({ page, problems }) => {
  await page.goto('./#url=/nothing/here.gulfo');
  await expect(page.getByRole('alert')).toContainText(/404|not found/i);
  problems.length = 0; // the browser logs the 404 itself
});

test('says when a browser has no WebGL', async ({ page }) => {
  await page.addInitScript(() => {
    HTMLCanvasElement.prototype.getContext = () => null;
  });
  await page.goto('./');
  await expect(page.getByRole('alert')).toContainText('WebGL 2');
});

test('works on a phone', async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 800 });
  await open(page);
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(390);
  await page.getByRole('button', { name: 'Previous Year' }).click();
  await drawn(page);
  await expect(page).toHaveURL(/dim\.year=2045/);
});

test('opens files on a host such as GitHub Pages, which answers no preflights', async ({ page, problems }) => {
  const asked: string[] = [];
  const pages = createServer((req, res) => {
    asked.push(`${req.method} ${req.headers.range}`);
    // Playwright answers Chromium's preflights itself, and the request that needed one follows
    if (req.method === 'OPTIONS' || req.headers.range?.startsWith('bytes=-')) return void res.writeHead(405).end();
    res.setHeader('Access-Control-Allow-Origin', '*');
    const file = readFileSync(join(demo, new URL(req.url!, 'http://x').pathname));
    const [from, to] = (/^bytes=(\d+)-(\d*)$/.exec(req.headers.range ?? '')?.slice(1) ?? ['0', '']).map((n) => (n ? Number(n) : file.length - 1)) as [number, number];
    const part = file.subarray(from, to + 1);
    res.writeHead(req.headers.range ? 206 : 200, { 'Content-Length': part.length, ...(req.headers.range && { 'Content-Range': `bytes ${from}-${from + part.length - 1}/${file.length}` }) });
    res.end(req.method === 'HEAD' ? undefined : part);
  });
  await new Promise<void>((y) => pages.listen(0, '127.0.0.1', y));
  try {
    const { port } = pages.address() as AddressInfo;
    await open(page, `url=http://127.0.0.1:${port}/elevation.gulfo`);
    expect(await colors(page)).toBeGreaterThan(20);
    expect(asked).toContain('HEAD bytes=0-');
    // the browser tells of the one request that was refused, and there are no others
    expect(asked.filter((a) => /OPTIONS|bytes=-/.test(a))).toHaveLength(1);
    expect(problems.splice(0).filter((p) => !/CORS|Cross-Origin|Failed to load resource/.test(p))).toEqual([]);
  } finally {
    pages.closeAllConnections();
    pages.close();
  }
});
