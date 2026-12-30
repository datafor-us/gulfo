import type { State, Style } from '@gulfo/client';
import { describe, expect, test, vi } from 'vitest';

import { defaultColorRamps, loadExamples, settle } from '../src/lib/options';
import { decode, encode, read, write, type Shared } from '../src/lib/hash';
import { brief, bytes, facts, placeText, readable, same, titled, titleText, unitText } from '../src/lib/labels';
import { apply, hex } from '../src/lib/look';
import { Kept } from '../src/lib/kept';
import { path, places, sameData, ticks } from '../src/lib/plot';
import { downloads, javascript, python } from '../src/lib/snippets';

const shared = (o: Partial<Shared> = {}): Shared => ({
  url: 'https://example.org/data/', grids: [], direct: false, panes: [{ want: {}, look: {} }], compare: 'off', pins: [], mercator: false, opacity: 1, inspect: false, ...o,
});
/** Without the keys that are undefined. */
const plain = (x: unknown) => JSON.parse(JSON.stringify(x));

describe('the address', () => {
  test('holds everything', () => {
    const s = shared({
      grids: ['https://example.org/a&b.gulfo'],
      direct: true,
      panes: [
        { want: { facets: { area: 'north & south' }, dataset: 'a#b', array: 'z', dims: { year: 2050, day: '2024-01-01', run: '7', on: true } }, look: { style: 'Depth', range: [-1.5, 3] } },
        { want: { dataset: 'x', dims: { year: 2050 }, tool: { id: 'difference', dimension: 'year', params: { a: 2050, b: [1, 2] }, output: 'd' } }, look: { ramp: 'magma', reverse: true, hold: [0, 1e-7] } },
      ],
      compare: 'swipe', mercator: true, basemap: null, overlays: ['area', 'roads'], panel: 'bars', opacity: 0.5, inspect: true, place: { center: [8.25, -54.125], resolution: 30.5 },
      pins: [[8.1234567, -54.5], [-179.25, 0]],
    });
    expect(plain(decode(`#${encode(s)}`))).toEqual(plain(s));
  });

  test('is easy to read and to write', () => {
    expect(encode(shared({ panes: [{ want: { dataset: 'water', dims: { day: '2024-01-01' } }, look: {} }] }))).toBe('url=https://example.org/data/&dataset=water&dim.day=2024-01-01');
    const s = decode('#url=http://localhost:8080/&dim.year=2050');
    expect(s.panes[0]!.want.dims).toEqual({ year: 2050 });
    expect(s).toMatchObject({ compare: 'off', opacity: 1, basemap: undefined, overlays: undefined });
    expect(decode(encode(shared({ overlays: [] }))).overlays).toEqual([]);
  });

  test('that makes no sense does no harm', () => {
    expect(decode('#at=1,2&opacity=7&compare=what&range=a,b&tool=t&place=1&place=x,2')).toMatchObject({ place: undefined, pins: [], opacity: 1, compare: 'off' });
    expect(decode('#range=a,b').panes[0]!.look.range).toBeUndefined();
  });

  test.each(['1', 'true', 'null', '"', '[', '-', '2024-01-01', '01', '', 'a b', '{"a":1}'])('the text %j stays text', (t) => {
    expect(read(write(t))).toBe(t);
  });
});

describe('colors', () => {
  const own: Style = { kind: 'ramp', stops: [[0, hex('#000')], [5, hex('#f00')], [10, hex('#fff')]], opacity: 1 } as Style;
  test('a range moves the stops', () => {
    expect((apply(own, { range: [10, 30] }, [], []) as any).stops.map((s: any) => s[0])).toEqual([10, 20, 30]);
  });
  test('reversing keeps the places of the stops', () => {
    const s = apply(own, { reverse: true }, [], []) as any;
    expect(s.stops.map((x: any) => x[0])).toEqual([0, 5, 10]);
    expect(s.stops[0][1]).toEqual([255, 255, 255, 255]);
  });
  test("a ramp of the page's keeps the range of the data's style", () => {
    expect(apply(own, { ramp: 'magma' }, [], defaultColorRamps)).toMatchObject({ kind: 'stretch', min: 0, max: 10 });
  });
  test('categories stay as they are', () => {
    const cats = { kind: 'categories', entries: [], opacity: 1 } as unknown as Style;
    expect(apply(cats, { ramp: 'magma', range: [0, 1] }, [], defaultColorRamps)).toBe(cats);
  });
  test('hex', () => {
    expect(hex('#fff')).toEqual([255, 255, 255, 255]);
    expect(hex('#01020380')).toEqual([1, 2, 3, 128]);
  });
});

describe('labels', () => {
  test('dates', () => {
    expect(readable(['2024-01-01T00:00:00', '2024-01-02T00:00:00'])).toEqual(['2024-01-01', '2024-01-02']);
    expect(readable(['2024-01-01T00:00:00Z', '2024-02-01T00:00:00Z'])).toEqual(['2024-01', '2024-02']);
    expect(readable(['2024-01-01T06:00:00'])).toEqual(['2024-01-01T06:00:00']);
  });
  test('names and numbers', () => {
    expect(titled('calendar_year')).toBe('Calendar year');
    expect(titled('NDVI')).toBe('NDVI');
    expect(['degC', 'degrees_F', 'percent', 'degrees_east', 'm', 'decimeter'].map(unitText)).toEqual(['°C', '°F', '%', '°', 'm', 'decimeter']);
    expect(titleText('Sea temperature (degC)')).toBe('Sea temperature (°C)');
    expect([bytes(999), bytes(1000), bytes(999_600), bytes(12_345_678)]).toEqual(['999 B', '1.0 kB', '1.0 MB', '12 MB']);
    expect([brief(0.1 + 0.2), brief(1e8), brief(NaN)]).toEqual(['0.3', '1e8', '–']);
  });
});

describe('snippets', () => {
  const state = (o: object = {}, grid: object = { type: 'regular', shapes: [[900, 1300]] }) =>
    ({ selection: { dataset: 'elevation', array: 'elevation', dims: { scenario: 'high', year: 2050 } }, array: { grid }, read: { dataset: 'elevation', array: 'elevation' }, ...o }) as unknown as State;
  const library = { kind: 'library' } as any;
  test('Python', () => {
    const t = python(library, 'https://example.org/', state(), []);
    expect(t).toContain('data = library.dataset("elevation")');
    expect(t).toContain('data["elevation"].read(scenario="high", year=2050)');
    expect(t).not.toContain('window');
    expect(python({ kind: 'file' } as any, 'a.gulfo', state(), ['g.gulfo'])).toContain('gulfo.open("a.gulfo", grids="g.gulfo")');
  });
  test('Python with a tool, a large raster, and names that are no keywords', () => {
    const t = python(library, 'u', state({ selection: { dims: { 'a b': true }, tool: { id: 'difference' } }, read: { dataset: 'difference?{"a":2050,"on":true}', array: 'd' } }, { type: 'regular', shapes: [[90000, 90000]] }), []);
    expect(t).toContain('library.open_analysis("difference", params={"a": 2050, "on": True})');
    expect(t).toContain('data["d"].read(**{"a b": True}, window=(0, 1024, 0, 1024))');
  });
  test('JavaScript', () => {
    expect(javascript('u', state(), [])).toContain('ranges: [0, 900, 0, 1024]');
  });
  test('downloads', () => {
    const maps = { image: 'https://example.org/ows/x/z/map.png?year=2050' };
    expect(downloads(state())).toEqual([]);
    expect(downloads(state({ maps })).map((d) => d.url)[0]).toBe('https://example.org/ows/x/z/data.tif?year=2050');
    expect(downloads(state({ maps }, { type: 'irregular', shapes: [[5]] })).map((d) => d.title)).toEqual(['CSV', 'Gulfo']);
  });
});

test('options', () => {
  expect(settle({ title: 'Mine', source: undefined })).toMatchObject({ settings: { title: 'Mine', defaultTheme: 'system' }, problems: [] });
  // what is wrong is left out, and the rest holds
  const wrong = settle({ title: 'Mine', titel: 'x', colorRamps: {}, features: { compair: false } } as any);
  expect(wrong.settings).toMatchObject({ title: 'Mine', colorRamps: defaultColorRamps, features: {} });
  expect(wrong.problems).toEqual([
    'titel is not an option (did you mean title?).', expect.stringContaining('colorRamps should be a list'), 'features has nothing named compair (did you mean compare?).',
  ]);
  expect(settle({ features: { gravity: false } } as any).problems[0]).toContain('nothing named gravity, only open');
  expect(settle({ whatever: 1 } as any).problems).toEqual(['whatever is not an option.']);
  expect(settle([] as any).problems).toHaveLength(1);
  expect(settle({ toString: 1 } as any).problems).toHaveLength(1);
  expect(settle({ examples: [{ title: 'No address' }] } as any).problems[0]).toContain('url');
  expect(settle({ features: { open: 'no' } } as any).problems).toEqual(['features: open should be true or false.']);
});

test('what a place is called', () => {
  const state = { array: { attrs: { cell_name: 'zone' } } } as any;
  const hit = { at: [5], level: 0, id: 1005n };
  expect(placeText(state, hit)).toBe('Zone 1005');
  expect(placeText(state, { ...hit, attributes: { NAME: 'Heron Marsh', county: 'Kent' } })).toBe('Heron Marsh');
  expect(placeText(state, { ...hit, attributes: { name: null } })).toBe('Zone 1005');
  expect(placeText(state, { at: [4, 1999], level: 0 })).toBe('Row 4, column 1,999');
  expect(facts(['county', 'mean_depth', 'code', 'none', 'gone'], { county: 'Kent', mean_depth: 1 / 3, code: 48201, none: null })).toEqual(['County: Kent', 'Mean depth: 0.33333', 'Code: 48201']);
});

test('options that add to the page', () => {
  const C = () => null;
  const problems = (o: object) => settle(o as any).problems;
  expect(problems({
    components: { Legend: C, StatusBar: null, Chart: { $$typeof: Symbol('react.memo') } },
    panels: [{ id: 'a', title: 'A', component: C }, { id: 'b', title: 'B', component: C, position: 'sidebar' }],
    headerItems: [{ id: 'c', component: C }],
    overlays: [{ id: 'o', title: 'O', url: 'o.geojson' }, { id: 'p', title: 'P', createLayer: C }],
    basemaps: [{ id: 'w', title: 'W', wms: { url: 'https://w.example', layers: 'a' } }],
    onReady: C,
  })).toEqual([]);
  expect(problems({ components: { legend: C } })).toEqual(['components has nothing named legend (did you mean Legend?).']);
  expect(problems({ components: { Legend: 'x' } })).toEqual(['components: Legend should be a component or null.']);
  expect(problems({ panels: [{ id: 'chart', title: 'A', component: C }] })[0]).toContain('an id other than chart');
  expect(problems({ overlays: [{ id: 'o', title: 'O' }] })[0]).toContain('one of url, wms');
  expect(problems({ hover: { cell: ['county'] }, overlays: [{ id: 'o', title: 'O', url: 'a', hover: ['name'] }] })).toEqual([]);
  expect(problems({ hover: { cell: 'county' } })).toEqual(['hover: cell should be a list of names.']);
  expect(problems({ overlays: [{ id: 'o', title: 'O', url: 'a', hover: 'name' }] })[0]).toContain('a list of names');
  expect(problems({ basemaps: [{ id: 'o', title: 'O', url: 'a', style: 'b' }] })[0]).toContain('one of style');
  expect(problems({ headerItems: [{ id: 'c', component: C }, { id: 'c', component: C }] })).toEqual(['headerItems has two items with the id c.']);
});

test('examples', async () => {
  const list = [{ title: 'A', url: 'a/gulfo-library.json' }, { title: 'B', url: 'https://b.example/x.gulfo', description: 'b' }];
  const urls = async (from: typeof list | string) => (await loadExamples(from, 'https://page.example/explorer/')).map((e) => e.url);
  expect(await urls(list)).toEqual(['https://page.example/explorer/a/gulfo-library.json', 'https://b.example/x.gulfo']);
  const asked = vi.spyOn(globalThis, 'fetch').mockImplementation(async () => Response.json(list));
  expect(await urls('https://data.example/samples/list.json')).toEqual(['https://data.example/samples/a/gulfo-library.json', 'https://b.example/x.gulfo']);
  asked.mockImplementation(async () => Response.json({ title: 'not a list' }));
  await expect(urls('list.json')).rejects.toThrow('list');
  asked.mockImplementation(async () => new Response('', { status: 404 }));
  await expect(urls('list.json')).rejects.toThrow('404');
  asked.mockRestore();
});

describe('charts', () => {
  test('ticks end, however close the values are', () => {
    expect(ticks(0, 10, 5)).toEqual([0, 2, 4, 6, 8, 10]);
    expect(ticks(-1, 1, 4)).toEqual([-1, -0.5, 0, 0.5, 1]);
    expect(ticks(1e16, 1e16 + 2, 4).length).toBeLessThan(10);
    expect(ticks(1, 1 + Number.EPSILON, 4).length).toBeLessThan(10);
    expect(ticks(0, Infinity, 4)).toEqual([]);
  });

  test('a long line has its extremes, and few points', () => {
    const n = 20_000;
    const y = Float64Array.from({ length: n }, (_, k) => (k === 7777 ? 100 : k === 12_345 ? -100 : Math.sin(k)));
    const X = Float64Array.from({ length: n }, (_, k) => (k / n) * 500);
    const d = path(y, X, (v) => v, true);
    expect(d).toContain(',100.0');
    expect(d).toContain(',-100.0');
    expect(d.match(/M/g)).toHaveLength(1);
    expect(d.match(/L/g)!.length).toBeLessThan(2000);
  });

  test('gaps break a line, and a value alone is a dot', () => {
    const X = Float64Array.from([0, 1, 2, 3, 4, 5]);
    expect(path(Float64Array.from([1, 2, NaN, 3, NaN, 4]), X, (v) => v, false)).toBe('M0.0,1.0L1.0,2.0M3.0,3.0M5.0,4.0');
    expect(path(Float64Array.from([1, 2, NaN, 3, NaN, 4]), X, (v) => v, true)).toBe('M0.0,1.0L1.0,2.0M3.0,3.0h0M5.0,4.0h0');
  });

  test('values compare by what they are', () => {
    expect(same('a', 'a')).toBe(true);
    expect(same(1, '1')).toBe(false);
    expect(same([1, 2], [1, 2])).toBe(true);
    expect(same(null, undefined)).toBe(false);
  });
});

test('lines of several places share an axis', () => {
  const series = (values: (string | number)[], data: number[]) => ({ dimension: 'year', values, labels: values.map(String), data: Float64Array.from(data) });
  expect([...places([2030, 2025, 2040], [2025, 2030, 2035])]).toEqual([1, 0, -1]);
  expect(sameData(series([1, 2], [5, NaN]), series([1, 2], [5, NaN]))).toBe(true);
  expect(sameData(series([1, 2], [5, NaN]), series([1, 2], [5, 6]))).toBe(false);
  expect(sameData(series([1, 2], [5, 6]), series([1, 3], [5, 6]))).toBe(false);
});

test('what is kept loads once, and stops when it is not wanted', async () => {
  const kept = new Kept<number>();
  const signals: AbortSignal[] = [];
  const load = vi.fn((s: AbortSignal) => (signals.push(s), Promise.resolve(signals.length)));
  expect(await kept.get('a', load)).toBe(1);
  expect(await kept.get('b', load)).toBe(2);
  kept.keep(['a']);
  expect(signals.map((s) => s.aborted)).toEqual([false, true]);
  expect(await kept.get('a', load)).toBe(1);
  expect(await kept.get('b', load)).toBe(3);
  await expect(kept.get('c', () => Promise.reject(new Error('no')))).rejects.toThrow('no');
  expect(await kept.get('c', () => Promise.resolve(9))).toBe(9);
});
