import { inflateSync } from 'node:zlib';

import type { Read, State, Style, Values } from '@gulfo/client';
import { afterAll, beforeAll, describe, expect, test } from 'vitest';

import { client, served } from '../../client/test/util.js';
import { classOf, needs, Painter } from '../src/painter.js';

test('semantics', () => {
  const [red, green, blue] = [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]] as const;
  const classes = new Painter({ kind: 'classes', breaks: [0, 1, 2], colors: [[...red], [...blue]], labels: ['a', 'b'] });
  expect([-0.1, 0, 0.9, 1, 2, 2.1].map((v) => classes.classOf(v))).toEqual([-1, 0, 0, 1, 1, -1]);
  // a legend finds the same class
  for (const p of [classes, new Painter({ kind: 'categories', classes: [{ value: 7, label: 'x', color: [...red] }, { value: 3, label: 'y', color: [...blue] }] })]) {
    if (p.scale.kind !== 'classes') throw new Error(p.scale.kind);
    for (const v of [-0.1, 0, 0.9, 1, 2, 2.1, 3, 7, NaN]) expect(p.scale.entries[classOf(p.scale, v)]?.color ?? [0, 0, 0, 0]).toEqual(p.color(v));
  }
  const ramp: Style = { kind: 'ramp', stops: [[0, [...red]], [10, [...green]]] };
  expect(new Painter(ramp).color(5)).toEqual([128, 128, 0, 255]);
  expect(new Painter(ramp).color(-5)).toEqual([...red]);
  expect(new Painter({ ...ramp, clip: true }).color(-5)).toEqual([0, 0, 0, 0]);
  const stretch: Style = { kind: 'stretch', colors: [[...red], [...green], [...blue]], center: 0 };
  expect(needs(stretch)).toEqual([0, 100]);
  expect(needs({ ...stretch, min: 0, max: 1 })).toBeUndefined();
  expect(new Painter(stretch, [-2, 8]).color(-8)).toEqual([...red]);
  expect(new Painter(stretch, [-2, 8]).color(0)).toEqual([...green]);
  // the table for small integers gives what computing each value does
  const v = Int16Array.from({ length: 5000 }, (_, i) => i - 2500);
  const p = new Painter(ramp);
  expect(p.paint(v, 3)).toEqual(p.paint(Float64Array.from(v), 3));
  expect([...p.paint(BigInt64Array.of(5n, 3n), 3).slice(4)]).toEqual([0, 0, 0, 0]);
});

/** The pixels of an 8-bit RGBA or palette PNG. */
function png(b: Buffer): Uint8Array {
  const [w, h, type] = [b.readUInt32BE(16), b.readUInt32BE(20), b[25]!];
  const parts: Buffer[] = [];
  let palette: Uint8Array = Buffer.alloc(0);
  let alpha: Uint8Array = Buffer.alloc(0);
  for (let i = 8; i < b.length; i += 12 + b.readUInt32BE(i)) {
    const name = b.toString('latin1', i + 4, i + 8);
    const data = b.subarray(i + 8, i + 8 + b.readUInt32BE(i));
    if (name === 'IDAT') parts.push(data);
    if (name === 'PLTE') palette = data;
    if (name === 'tRNS') alpha = data;
  }
  expect(b[24]).toBe(8);
  const n = type === 6 ? 4 : 1;
  const raw = inflateSync(Buffer.concat(parts));
  const px = new Uint8Array(w * h * n);
  for (let r = 0; r < h; r++) {
    const filter = raw[r * (w * n + 1)]!;
    for (let i = 0; i < w * n; i++) {
      const at = r * w * n + i;
      const a = i >= n ? px[at - n]! : 0;
      const up = r ? px[at - w * n]! : 0;
      const c = i >= n && r ? px[at - w * n - n]! : 0;
      const [da, du, dc] = [Math.abs(up - c), Math.abs(a - c), Math.abs(a + up - 2 * c)];
      const paeth = da <= du && da <= dc ? a : du <= dc ? up : c;
      px[at] = raw[r * (w * n + 1) + 1 + i]! + [0, a, up, (a + up) >> 1, paeth][filter]!;
    }
  }
  if (n === 4) return px;
  const out = new Uint8Array(w * h * 4);
  px.forEach((k, i) => out.set([palette[k * 3]!, palette[k * 3 + 1]!, palette[k * 3 + 2]!, alpha[k] ?? 255], i * 4));
  return out;
}

describe('draws what gulfo-server does', () => {
  let server: Awaited<ReturnType<typeof served>>;
  beforeAll(async () => void (server = await served()));
  afterAll(() => server.close());

  test.each(['elevation', 'cover', 'land-loss', 'temperature', 'ice'])('%s', async (dataset) => {
    const c = client();
    await c.open(server.url);
    const s: State = await c.call('state', { request: { dataset } });
    const { transform: t, shapes, crs } = s.array!.grid;
    const [h, w] = shapes[0] as [number, number];
    const [r0, c0, n] = [Math.floor(h / 3), Math.floor(w / 3), Math.min(200, Math.floor(h / 2))];
    const values: Values = await c.call('read', { read: s.read, level: 0, ranges: [r0, r0 + n, c0, c0 + n], exact: true });
    const p = needs(s.style!);
    const stats = p && (await c.call<[number, number]>('percentiles', { read: s.read as Read, low: p[0], high: p[1] }));
    const mine = new Painter(s.style!, stats).paint(values, s.array!.fill_value);

    const url = new URL(s.maps!.wms!);
    const [x0, y1] = [t![2] + t![0] * c0, t![5] + t![4] * r0];
    const box = [x0, y1 + t![4] * n, x0 + t![0] * n, y1].join();
    // version 1.1.1 takes x before y in every CRS
    const more = { SERVICE: 'WMS', VERSION: '1.1.1', REQUEST: 'GetMap', LAYERS: '', STYLES: '', FORMAT: 'image/png', TRANSPARENT: 'true', SRS: crs, BBOX: box, WIDTH: n, HEIGHT: n };
    for (const [k, v] of Object.entries(more)) url.searchParams.set(k, String(v));
    const caps = await (await fetch(s.maps!.wms! + (s.maps!.wms!.includes('?') ? '&' : '?') + 'SERVICE=WMS&REQUEST=GetCapabilities')).text();
    url.searchParams.set('LAYERS', /<Layer queryable[^>]*>\s*<Name>([^<]*)/.exec(caps)?.[1] ?? /<Name>(?!WMS)([^<]*)/.exec(caps)![1]!);
    const a = await fetch(url);
    expect(a.headers.get('content-type'), a.ok ? '' : await a.clone().text()).toBe('image/png');
    const theirs = png(Buffer.from(await a.arrayBuffer()));
    let off = 0;
    for (let i = 0; i < theirs.length; i += 4) {
      const clear = theirs[i + 3] === 0 && mine[i + 3] === 0;
      if (!clear && [0, 1, 2, 3].some((k) => Math.abs(theirs[i + k]! - mine[i + k]!) > 0)) off++;
    }
    expect(off).toBe(0);
  });
});
