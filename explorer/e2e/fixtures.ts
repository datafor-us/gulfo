// What the tests of the pages share.

import { test as base, expect, type Page } from '@playwright/test';

/** A basemap of one color, whose tiles are empty. */
const PLANET = { tilejson: '3.0.0', tiles: ['https://tiles.example/{z}/{x}/{y}.pbf'], minzoom: 0, maxzoom: 14, attribution: 'A test map' };
const style = (color: string) => ({
  version: 8,
  sources: { map: { type: 'vector', url: 'https://tiles.example/planet' } },
  layers: [
    { id: 'land', type: 'background', paint: { 'background-color': color } },
    { id: 'water', type: 'fill', source: 'map', 'source-layer': 'water', paint: { 'fill-color': '#88aacc' } },
  ],
});
const STYLES: Record<string, string> = { positron: '#f0f0e8', dark: '#101820', bright: '#f8f4f0' };

/** A page that asks no other host for anything, and that must not log errors. */
export const test = base.extend<{ problems: string[]; example: string }>({
  /** Where the example viewer is. */
  example: ['', { option: true }],
  problems: [
    async ({ page }, use) => {
      const problems: string[] = [];
      page.on('pageerror', (e) => problems.push(String(e)));
      page.on('console', (m) => m.type() === 'error' && problems.push(m.text()));
      await page.route(
        (u) => !['127.0.0.1', 'localhost'].includes(u.hostname),
        (r) => {
          const path = new URL(r.request().url()).pathname;
          const color = STYLES[path.split('/').pop()!];
          const headers = { 'Access-Control-Allow-Origin': '*' };
          if (path.endsWith('/samples.json')) return r.fulfill({ json: [{ title: 'A public sample', url: 'sample/gulfo-library.json' }], headers });
          if (path.endsWith('.pbf')) return r.fulfill({ contentType: 'application/x-protobuf', headers, body: '' });
          return r.fulfill({ json: color ? style(color) : PLANET, headers });
        },
      );
      await use(problems);
      expect(problems).toEqual([]);
    },
    { auto: true },
  ],
});

/** Until every map shows what was chosen. */
export async function drawn(page: Page) {
  await expect(page.locator('[data-pane][data-drawn]').first()).toBeVisible({ timeout: 15_000 });
  await expect(page.locator('[data-pane][data-busy]')).toHaveCount(0, { timeout: 15_000 });
}

/** Give the page a main.js of its own, as a deployment would: its options, or all of it. */
export async function viewer(page: Page, main: object | string) {
  const body = typeof main === 'string' ? main : `import { createExplorer } from './gulfo-explorer.js';\ncreateExplorer('#root', ${JSON.stringify(main)});`;
  await page.route('**/main.js', (r) => r.fulfill({ contentType: 'text/javascript', body }));
}

export async function open(page: Page, hash = '') {
  await page.goto(`./${hash && `#${hash}`}`);
  await drawn(page);
}

/** Move to the middle of the first map, and a bit, as a hand would. */
export async function hover(page: Page, dx = 0, dy = 0) {
  const b = (await page.locator('[data-pane]').first().boundingBox())!;
  await page.mouse.move(b.x + b.width / 2 + dx - 5, b.y + b.height / 2 + dy);
  await page.mouse.move(b.x + b.width / 2 + dx, b.y + b.height / 2 + dy);
}

/** How many colors there are in the map's picture: one when nothing is drawn. */
export async function colors(page: Page): Promise<number> {
  const png = await page.locator('[data-pane]').first().screenshot();
  return page.evaluate(async (b64) => {
    const bytes = Uint8Array.from(atob(b64), (c) => c.charCodeAt(0));
    const img = await createImageBitmap(new Blob([bytes], { type: 'image/png' }));
    const c = new OffscreenCanvas(img.width, img.height).getContext('2d')!;
    c.drawImage(img, 0, 0);
    const d = new Uint32Array(c.getImageData(0, 0, img.width, img.height).data.buffer);
    const n = new Map<number, number>();
    for (const x of d) n.set(x, (n.get(x) ?? 0) + 1);
    return [...n.values()].filter((k) => k > 200).length;
  }, png.toString('base64'));
}
