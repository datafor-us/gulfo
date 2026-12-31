import { readFileSync } from 'node:fs';
import { join } from 'node:path';

import { afterAll, beforeAll, describe, expect, test } from 'vitest';

import { localSource } from '../src/local.js';
import { Replay, type HostResponse } from '../src/replay.js';
import type { About, Chunk, GridDetail, LogEntry, Mesh, Series, State, Values } from '../src/types.js';
import { client, demo, files, host, ranged, served } from './util.js';

let web: Awaited<ReturnType<typeof host>>;
let server: Awaited<ReturnType<typeof served>>;
beforeAll(async () => {
  [web, server] = await Promise.all([host(), served()]);
});
afterAll(() => {
  web.close();
  server.close();
});

const water = { dataset: 'water', array: 'level' };

test('reads running together ask a server for each tile once', async () => {
  const c = client();
  await c.open(server.url);
  for (const year of [2045, 2050]) {
    const { read }: State = await c.call('state', { request: { dataset: 'elevation', dims: { year } } });
    const before = c.log.length;
    const tiles = [0, 256, 512].flatMap((r) => [0, 256, 512, 768].map((k) => [r, r + 256, k, k + 256]));
    await Promise.all(tiles.map((ranges) => c.call('read', { read, level: 0, ranges, exact: false })));
    const sent = c.log.slice(before).map((e) => new URL(e.url).searchParams).filter((q) => q.has('idx'));
    expect(sent.map((q) => q.get('idx')).sort()).toEqual([...new Set(sent.map((q) => q.get('idx')))].sort());
    expect(sent).toHaveLength(tiles.length);
    // of the same place in another year, if of anything
    const place = (idx: string) => idx.split(';').slice(-2).join();
    for (const q of sent) if (q.has('base')) expect(place(q.get('base')!)).toBe(place(q.get('idx')!));
    expect(sent.filter((q) => q.has('base'))).toHaveLength(year === 2045 ? 0 : tiles.length);
  }
});

describe.each(['static host', 'server', 'server, files only', 'local files'])('%s', (where) => {
  const c = client();
  beforeAll(async () => {
    if (where === 'local files') {
      const s = localSource(files())!;
      await c.open(s.url, s.options);
    } else {
      const info = await c.open(where === 'static host' ? web.url : server.url, { direct: where === 'server, files only' });
      expect(info).toMatchObject({ kind: 'library', title: 'Gulfo demo', served: where === 'server' });
    }
  });

  test('datasets and choices', async () => {
    expect((await c.call('datasets')).map((d: { id: string }) => d.id).sort()).toEqual([
      'cover', 'elevation', 'ice', 'land-loss', 'temperature', 'water',
    ]);
    const s: State = await c.call('state', { request: { dataset: 'elevation' } });
    expect(s.choices.map((x) => x.key)).toEqual(expect.arrayContaining(['area', 'variable', 'scenario', 'year']));
    expect(s.style!.kind).toBe('ramp');
    expect(s.array!.grid).toMatchObject({ type: 'regular', crs: 'EPSG:25832' });
    expect(Boolean(s.maps)).toBe(where.startsWith('server'));
  });

  test('pixels', async () => {
    const s: State = await c.call('state', { request: { dataset: 'elevation' } });
    const v: Values = await c.call('read', { read: s.read, level: 0, ranges: [400, 410, 600, 620], exact: false });
    expect(v).toBeInstanceOf(Int16Array);
    expect(v.length).toBe(200);
    const g: GridDetail = await c.call('grid', { dataset: 'elevation', array: 'elevation' });
    expect(g.extent).toEqual([430000, 5983000, 469000, 6010000]);
    expect(g.sizes[0]).toBe(30);
    expect(g.crs.proj4).toContain('+zone=32');
  });

  test('polygons', async () => {
    const m: Mesh = await c.call('mesh', { ...water, level: 0, key: 'a' });
    expect(m.triangles.length % 3).toBe(0);
    expect(m.cell.length).toBe(m.xy.length / 2);
    const s: State = await c.call('state', { request: { dataset: 'water' } });
    const v: Values = await c.call('read', { read: s.read, level: 0, ranges: [0, m.cells], exact: false });
    expect(v.length).toBe(m.cells);

    // the middle of a triangle is in the cell that its corners are of
    for (const t of [0, 300, m.triangles.length / 3 - 1]) {
      const [a, b, d] = [0, 1, 2].map((k) => m.triangles[3 * t + k]!) as [number, number, number];
      const mid = (k: number) => (m.xy[2 * a + k]! + m.xy[2 * b + k]! + m.xy[2 * d + k]!) / 3 + m.origin[k]!;
      expect(await c.call('cellAt', { key: 'a', x: mid(0), y: mid(1) })).toBe(m.cell[a]);
    }
    expect(await c.call('cellAt', { key: 'a', x: 0, y: 0 })).toBe(-1);

    // the triangles cover what the rings enclose, holes left out
    let area = 0;
    for (let i = 0; i < m.triangles.length; i += 3) {
      const [ax, ay, bx, by, cx, cy] = [0, 1, 2].flatMap((k) => [m.xy[2 * m.triangles[i + k]!]!, m.xy[2 * m.triangles[i + k]! + 1]!]) as number[];
      area += Math.abs((bx! - ax!) * (cy! - ay!) - (cx! - ax!) * (by! - ay!)) / 2;
    }
    let rings = 0;
    let holes = 0;
    let without = 0;
    for (let cell = 0; cell < m.cells; cell++) {
      const r: { hole: boolean; points: [number, number][] }[] = await c.call('rings', { key: 'a', cell });
      if (!r.length) without++;
      for (const { hole, points } of r) {
        let s = 0;
        const [x0, y0] = points[0]!;
        for (let i = 1; i < points.length; i++) {
          const [x1, y1] = points[i - 1]!;
          const [x2, y2] = points[i]!;
          s += (x1 - x0) * (y2 - y0) - (x2 - x0) * (y1 - y0);
        }
        rings += (hole ? -1 : 1) * Math.abs(s / 2);
        if (hole) holes++;
      }
    }
    expect(holes).toBe(1);
    expect(without).toBe(1);
    expect(area / rings).toBeCloseTo(1, 4);

    const about = m.bounds!;
    const inside: { cell: number; at: [number, number] }[] = await c.call('within', { key: 'a', box: about, max: 1000 });
    expect(inside.length).toBe(m.cells - 1);
    for (const { cell, at } of inside) expect(await c.call('cellAt', { key: 'a', x: at[0], y: at[1] })).toBe(cell);
    expect(await c.call('within', { key: 'a', box: about, max: 100 })).toEqual([]);

    expect((await c.call('ids', { ...water, level: 0 }))[0]).toBe(1001n);
    expect(await c.call('attributes', { ...water, level: 0, cells: [1, 0], columns: ['name', 'none'] })).toEqual({ name: ['Reed Bank', 'Heron Marsh'] });
    const all: Record<string, unknown[]> = await c.call('attributes', { ...water, level: 0 });
    expect(Object.entries(all).map(([k, v]) => [k, v.length])).toEqual([['name', m.cells], ['shore', m.cells], ['elevation', m.cells]]);
    await c.call('release', { key: 'a' });
    await expect(c.call('edges', { key: 'a' })).rejects.toThrow('released');
  });

  test('in another CRS', async () => {
    const m: Mesh = await c.call('mesh', { ...water, level: 0, crs: 'EPSG:3857', key: 'b' });
    // near 8° east, 54° north
    expect(m.bounds![0]).toBeGreaterThan(8e5);
    expect(m.bounds![1]).toBeGreaterThan(7e6);
  });

  test('a grid of pixels has no attributes', async () => {
    expect(await c.call('attributes', { dataset: 'elevation', array: 'elevation', level: 0 })).toEqual({});
  });

  test('series, about, storage and chunks', async () => {
    const s: State = await c.call('state', { request: { dataset: 'water' } });
    const y: Series = await c.call('series', { read: s.read, dimension: 'day', at: [40] });
    expect(y.values.length).toBe(365);
    expect(y.data.length).toBe(365);
    const about: About = await c.call('about', water);
    expect(about.dims.map((d) => d.kind)).toEqual(expect.arrayContaining(['axis', 'spatial']));
    const chunks: Chunk[] = await c.call('chunks', { read: s.read, level: 0 });
    expect(chunks[0]!.from).toEqual([0]);
    expect((await c.call('storage', { read: s.read })).file.size).toBeGreaterThan(1000);
  });

  test('an analysis and a tool', async () => {
    const loss: State = await c.call('state', { request: { dataset: 'land-loss' } });
    expect(loss.style!.kind).toBe('categories');
    const v: Values = await c.call('read', { read: loss.read, level: 1, ranges: [0, 100, 0, 100], exact: false });
    expect(v.length).toBe(10_000);
    const s: State = await c.call('state', {
      request: { dataset: 'elevation', tool: { id: 'difference', dimension: 'year', params: { a: 2050, b: 2025 } } },
    });
    expect(s.error).toBeUndefined();
    const d: Values = await c.call('read', { read: s.read, level: 0, ranges: [450, 451, 0, 1300], exact: true });
    expect(d.some((x) => Number(x) < 0)).toBe(true);
  });
});

test('several local files without a library', async () => {
  const all = files();
  const some = all.filter((f) => /water|zones|ice|\.yaml|elevation/.test(f.path));
  const s = localSource(some)!;
  expect(s.title).toBe('Local files');
  const c = client();
  expect((await c.open(s.url, s.options)).kind).toBe('library');
  const st: State = await c.call('state', { request: { dataset: 'water' } });
  expect(st.read).not.toBeNull();
  expect(c.log).toEqual([]);
  const one = localSource(all.filter((f) => f.path === 'ice.gulfo'))!;
  expect((await client().open(one.url, one.options)).kind).toBe('file');
  expect(localSource([{ path: 'a.txt', file: new Blob() }])).toBeUndefined();
});

test('a file whose grid is elsewhere', async () => {
  await expect(client().open(`${web.url}water.gulfo`)).rejects.toThrow(/no grid with fingerprint/);
  expect((await client().open(`${web.url}water.gulfo`, { grids: [`${web.url}grids/zones.gulfo`] })).kind).toBe('file');
});

describe('hosts that are at fault', () => {
  const problem = async (url: string, send?: typeof fetch) =>
    client(send).open(url).then(
      () => 'opened',
      (e) => e.problem,
    );

  test('unreachable', async () => {
    expect(await problem('http://127.0.0.1:9/gulfo-library.json')).toBe('unreachable');
  });
  test('missing', async () => {
    await expect(client().open(`${web.url}nothing.gulfo`)).rejects.toThrow(/404/);
  });
  test('without ranges', async () => {
    const h = await host((_, res, file) => void res.writeHead(200).end(file));
    expect(await problem(`${h.url}ice.gulfo`)).toBe('no-ranges');
    h.close();
    // small files may as well be read whole
    const small = await host((_, res, file) => void res.writeHead(200, { 'Content-Length': file!.length }).end(file));
    expect(await problem(`${small.url}ice.gulfo`)).toBe('opened');
    small.close();
  });
  const hide =
    (...names: string[]): typeof fetch =>
    async (...a) => {
      const r = await fetch(...a);
      const headers = new Headers(r.headers);
      for (const n of names) headers.delete(n);
      return new Response(r.body, { status: r.status, headers });
    };
  test('hiding how large files are', async () => {
    expect(await problem(`${web.url}ice.gulfo`, hide('Content-Range', 'Content-Length'))).toBe('hidden-range');
  });

  // what a browser makes of GitHub Pages
  const strict: typeof fetch = async (url, o) => {
    if (/bytes=-/.test(new Headers(o?.headers).get('Range') ?? '')) throw new TypeError('Failed to fetch');
    return hide('Content-Range')(url, o);
  };
  test.each([
    ['hiding Content-Range', hide('Content-Range')],
    ['refusing requests for the last bytes', strict],
  ])('%s', async (_, send) => {
    const read = async (send?: typeof fetch) => {
      const c = client(send);
      await c.open(`${web.url}elevation.gulfo`);
      const { read }: State = await c.call('state', { request: { dataset: 'elevation' } });
      const v: Values = await c.call('read', { read, level: 0, ranges: [400, 410, 600, 620], exact: false });
      return { ...c, values: v };
    };
    const [there, here] = await Promise.all([read(send), read()]);
    expect(there.values.length).toBeGreaterThan(0);
    expect(there.values).toEqual(here.values);
    // it asks for the last bytes only until it knows better
    const n = there.log.length;
    await there.open(`${web.url}ice.gulfo`);
    const later = there.log.slice(n);
    expect(later[0]!.method).toBe(send === strict ? 'HEAD' : 'GET');
    expect(later.filter((e) => e.error)).toEqual([]);
    await expect(there.open(`${web.url}nothing.gulfo`)).rejects.toThrow(/404/);
    // files of fewer bytes than are asked for
    expect((await there.open(`${web.url}grids/zones.gulfo`)).kind).toBe('file');
  });
});

test('calls share requests, and stop them when cancelled', async () => {
  let hold: (() => void)[] | undefined;
  let gone = 0;
  const h = await host((req, res, file) => {
    res.on('close', () => !res.writableEnded && gone++);
    if (hold) hold.push(() => ranged(req, res, file));
    else ranged(req, res, file);
  });
  const c = client();
  await c.open(h.url);
  const s: State = await c.call('state', { request: { dataset: 'elevation' } });
  hold = [];
  const [one, two] = [new AbortController(), new AbortController()];
  const args = { read: s.read, level: 0, ranges: [0, 256, 0, 256], exact: false };
  const a = c.call('read', args, one.signal);
  const b = c.call<Values>('read', args, two.signal);
  a.catch(() => {});
  while (!hold.length) await new Promise((r) => setTimeout(r, 5));
  await new Promise((r) => setTimeout(r, 50));
  const sent = hold.length;
  one.abort();
  await expect(a).rejects.toThrow(/abort/i);
  expect(gone).toBe(0);
  const answer = hold;
  hold = undefined;
  answer.forEach((f) => f());
  expect((await b).length).toBe(256 * 256);
  expect(c.log.filter((e) => e.range).length).toBeGreaterThanOrEqual(sent);

  const next: State = await c.call('state', { request: { dataset: 'elevation', dims: { scenario: 'low', year: 2025 } } });
  hold = [];
  const three = new AbortController();
  const d = c.call('read', { read: next.read, level: 0, ranges: [256, 512, 256, 512], exact: false }, three.signal);
  d.catch(() => {});
  while (!hold.length) await new Promise((r) => setTimeout(r, 5));
  three.abort();
  await expect(d).rejects.toThrow(/abort/i);
  while (!gone) await new Promise((r) => setTimeout(r, 5));
  h.close();
});

test('neighbouring ranges of a file are one request', async () => {
  const h = await host();
  const file = readFileSync(join(demo, 'elevation.gulfo'));
  const log: LogEntry[] = [];
  const replay = new Replay((e) => log.push(e));
  const url = `${h.url}elevation.gulfo`;
  const range = (from: number, n: number) => ({ url, range: `bytes=${from}-${from + n - 1}` });
  // out of order, overlapping, with a small gap and a large one, and to past the end
  const all = [range(5000, 1000), range(100, 200), range(250, 100), range(2_000_000, 50), range(file.length - 10, 40)];
  const got = await replay.run(() => {
    const out = replay.host(all);
    if (out.includes(null)) throw new Error('pending');
    return out as HostResponse[];
  });
  expect(log.map((e) => e.range).sort()).toEqual([`bytes=100-5999`, `bytes=2000000-2000049`, `bytes=${file.length - 10}-${file.length + 29}`].sort());
  all.forEach((r, i) => {
    const [from, to] = r.range.slice(6).split('-').map(Number) as [number, number];
    const end = Math.min(to + 1, file.length);
    expect(got[i]).toMatchObject({ status: 206, range: `bytes ${from}-${end - 1}/${file.length}` });
    expect(Buffer.compare(got[i]!.body, file.subarray(from, end))).toBe(0);
  });
  h.close();
});

test('cancelling a call keeps the parts of a request that another waits for', async () => {
  let hold: (() => void)[] | undefined = [];
  let gone = 0;
  const h = await host((req, res, file) => {
    res.on('close', () => !res.writableEnded && gone++);
    hold!.push(() => ranged(req, res, file));
  });
  const replay = new Replay();
  const url = `${h.url}elevation.gulfo`;
  const read = (signal: AbortSignal, ...ranges: string[]) =>
    replay.run(() => {
      const out = replay.host(ranges.map((range) => ({ url, range })));
      if (out.includes(null)) throw new Error('pending');
      return out as HostResponse[];
    }, signal);
  const [one, two] = [new AbortController(), new AbortController()];
  const a = read(one.signal, 'bytes=0-9', 'bytes=10-19');
  const b = read(two.signal, 'bytes=10-19');
  a.catch(() => {});
  while (!hold.length) await new Promise((r) => setTimeout(r, 5));
  one.abort();
  await expect(a).rejects.toThrow(/abort/i);
  await new Promise((r) => setTimeout(r, 50));
  expect([hold.length, gone]).toEqual([1, 0]);
  hold[0]!();
  expect((await b)[0]).toMatchObject({ range: expect.stringMatching(/^bytes 10-19\//) });

  hold = [];
  const three = new AbortController();
  const c = read(three.signal, 'bytes=20-29', 'bytes=30-39');
  c.catch(() => {});
  while (!hold.length) await new Promise((r) => setTimeout(r, 5));
  three.abort();
  await expect(c).rejects.toThrow(/abort/i);
  while (!gone) await new Promise((r) => setTimeout(r, 5));
  h.close();
});

test('an analysis over files asks for its chunks together', async () => {
  const c = client();
  await c.open(web.url);
  const s: State = await c.call('state', { request: { dataset: 'land-loss' } });
  const before = c.log.length;
  const n: Values = await c.call('read', { read: s.read, level: 0, ranges: [0, 512, 0, 512], exact: false });
  expect(n.length).toBe(512 * 512);
  // where the chunks are, and then those of both years
  const [, ...chunks] = c.log.slice(before).sort((a, b) => a.start - b.start);
  expect(chunks.length).toBeGreaterThan(1);
  expect(chunks.length).toBeLessThanOrEqual(5);
  const last = Math.max(...chunks.map((e) => e.start));
  expect(chunks.every((e) => e.start + e.ms >= last)).toBe(true);
});

describe('local files in a folder', () => {
  // as `variable=x/…` in a library's own hrefs, which Gulfo doesn't escape
  const inside = 'my data/100%/variable=water & ice/';
  const folder = () => {
    const out = files().map((f) => ({ ...f, path: `lib/${f.path}` }));
    const library = JSON.parse(readFileSync(join(demo, 'gulfo-library.json'), 'utf8'));
    const ice = library.datasets.find((d: { href: string }) => d.href === 'ice.gulfo');
    ice.href = `${inside}ice.gulfo`;
    out.find((f) => f.path === 'lib/ice.gulfo')!.path = `lib/${ice.href}`;
    out.find((f) => f.path === 'lib/gulfo-library.json')!.file = new Blob([JSON.stringify(library)]);
    return out;
  };

  test('whatever characters their names have', async () => {
    const c = client();
    const s = localSource(folder())!;
    expect(s.title).toBe('lib/gulfo-library.json');
    await c.open(s.url, s.options);
    const state: State = await c.call('state', { request: { dataset: 'ice' } });
    expect(state.read).toBeTruthy();
  });

  test('a library without its files says what is needed', async () => {
    const c = client();
    const s = localSource(folder().filter((f) => f.path.endsWith('gulfo-library.json')))!;
    await c.open(s.url, s.options);
    await expect(c.call('state', { request: { dataset: 'ice' } })).rejects.toThrow(`lib/${inside}ice.gulfo isn't among the files that were opened`);
  });
});
