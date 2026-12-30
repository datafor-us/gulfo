// The page's address holds all there is to see: `#url=…&dataset=…&dim.year=2050&at=…`.

import type { Scalar, Selection } from '@gulfo/client';
import type { Place } from '@gulfo/map';

import type { Look } from './look';

export type Compare = 'off' | 'side' | 'swipe';

export interface Shared {
  url?: string;
  grids: string[];
  /** Read files rather than ask the server that serves them. */
  direct: boolean;
  panes: { want: Selection; look: Look }[];
  compare: Compare;
  place?: Place;
  /** The places chosen: longitudes and latitudes, or `x` and `y` in a CRS that isn't known. */
  pins: [number, number][];
  /** Whether the map is in Web Mercator, rather than the data's CRS. */
  mercator: boolean;
  /** Undefined for the page's default, null for none. */
  basemap?: string | null;
  /** The overlays that show, or undefined for those that the page shows at first. */
  overlays?: string[];
  /** The panel below the map, or undefined for the first. */
  panel?: string;
  opacity: number;
  inspect: boolean;
}

/** Text for a value: as it is for strings, unless they look like something else. */
export function write(v: unknown): string {
  if (typeof v !== 'string') return JSON.stringify(v);
  return typeof read(v) === 'string' && !v.startsWith('"') ? v : JSON.stringify(v);
}

export function read(t: string): unknown {
  if (!/^(-?\d|"|\[|\{|true$|false$|null$)/.test(t)) return t;
  try {
    return JSON.parse(t);
  } catch {
    return t; // 2024-01-01
  }
}

const text = (x: number, digits: number) => String(Number(x.toPrecision(digits)));

export function encode(s: Shared): string {
  const out: [string, string][] = [];
  if (s.url) out.push(['url', s.url]);
  for (const g of s.grids) out.push(['grid', g]);
  if (s.direct) out.push(['direct', '1']);
  s.panes.forEach(({ want, look }, i) => {
    const p = i ? 'b.' : '';
    const put = (k: string, v: unknown) => v !== undefined && v !== null && out.push([p + k, write(v)]);
    for (const [k, v] of Object.entries(want.facets ?? {})) put(`facet.${k}`, v);
    put('dataset', want.dataset);
    put('array', want.array);
    for (const [k, v] of Object.entries(want.dims ?? {})) put(`dim.${k}`, v);
    if (want.tool) {
      put('tool', want.tool.id);
      put('tool.dimension', want.tool.dimension);
      put('tool.output', want.tool.output);
      for (const [k, v] of Object.entries(want.tool.params ?? {})) put(`param.${k}`, v);
    }
    put('style', look.style);
    put('ramp', look.ramp);
    if (look.reverse) put('reverse', 1);
    if (look.range) put('range', look.range.map((x) => text(x, 9)).join(','));
    else if (look.hold) put('hold', look.hold.map((x) => text(x, 9)).join(','));
  });
  if (s.compare !== 'off') out.push(['compare', s.compare]);
  if (s.mercator) out.push(['crs', 'web']);
  if (s.basemap !== undefined) out.push(['basemap', s.basemap ?? 'none']);
  if (s.overlays) for (const o of s.overlays.length ? s.overlays : ['none']) out.push(['overlay', o]);
  if (s.opacity !== 1) out.push(['opacity', text(s.opacity, 2)]);
  if (s.inspect) out.push(['inspect', '1']);
  if (s.place) out.push(['at', `${s.place.center.map((x) => text(x, 8)).join(',')},${text(s.place.resolution, 4)}`]);
  for (const p of s.pins) out.push(['place', p.join(',')]);
  if (s.panel) out.push(['panel', s.panel]);
  // easier to read than URLSearchParams, which escapes `/`, `:` and `,` too
  const esc = (t: string) => encodeURIComponent(t).replace(/%(2F|3A|2C|40|5B|5D|22|3F)/g, (c) => decodeURIComponent(c));
  return out.map(([k, v]) => `${esc(k)}=${esc(v)}`).join('&');
}

const numbers = (t: string | null, n: number): number[] | undefined => {
  const xs = t?.split(',').map(Number);
  return xs?.length === n && xs.every(Number.isFinite) ? xs : undefined;
};

export function decode(hash: string): Shared {
  const q = new URLSearchParams(hash.replace(/^#/, ''));
  const pane = (p: string) => {
    const want: Selection = {};
    const params: Record<string, unknown> = {};
    for (const [key, t] of q) {
      if (!key.startsWith(p)) continue;
      const k = key.slice(p.length);
      if (k.startsWith('facet.')) (want.facets ??= {})[k.slice(6)] = read(t) as Scalar;
      else if (k.startsWith('dim.')) (want.dims ??= {})[k.slice(4)] = read(t) as Scalar;
      else if (k.startsWith('param.')) params[k.slice(6)] = read(t);
    }
    const id = (k: string) => {
      const t = q.get(p + k);
      return t === null ? undefined : String(read(t));
    };
    want.dataset = id('dataset');
    want.array = id('array');
    const tool = id('tool');
    const dimension = id('tool.dimension');
    if (tool && dimension) want.tool = { id: tool, dimension, params, output: id('tool.output') };
    const look: Look = { style: id('style'), ramp: id('ramp') };
    if (q.get(`${p}reverse`)) look.reverse = true;
    look.range = numbers(q.get(`${p}range`), 2) as Look['range'];
    look.hold = numbers(q.get(`${p}hold`), 2) as Look['hold'];
    return { want, look };
  };
  const c = q.get('compare');
  const compare: Compare = c === 'side' || c === 'swipe' ? c : 'off';
  const at = numbers(q.get('at'), 3);
  const opacity = Number(q.get('opacity') ?? 1);
  const basemap = q.get('basemap');
  const overlays = q.getAll('overlay');
  return {
    url: q.get('url') ?? undefined,
    grids: q.getAll('grid'),
    direct: q.get('direct') === '1',
    panes: compare === 'off' ? [pane('')] : [pane(''), pane('b.')],
    compare,
    place: at && at[2]! > 0 ? { center: [at[0]!, at[1]!], resolution: at[2]! } : undefined,
    pins: q.getAll('place').map((t) => numbers(t, 2) as [number, number] | undefined).filter((p) => p !== undefined),
    mercator: q.get('crs') === 'web',
    basemap: basemap === null ? undefined : basemap === 'none' ? null : basemap,
    overlays: overlays.length ? overlays.filter((o) => o !== 'none') : undefined,
    panel: q.get('panel') ?? undefined,
    opacity: opacity >= 0 && opacity <= 1 ? opacity : 1,
    inspect: q.get('inspect') === '1',
  };
}
