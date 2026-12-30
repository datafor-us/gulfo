// How a reader changed the colors, over the style that the data came with.

import type { Color, NamedStyle, Style } from '@gulfo/client';
import { FALLBACK, needs } from '@gulfo/map';

import type { ColorRamp } from './options';

export interface Look {
  /** The name of one of the array's `styles`. */
  style?: string;
  /** The id of a color ramp. */
  ramp?: string;
  reverse?: boolean;
  /** The values, as stored, that the ends of the ramp stand for. */
  range?: [number, number];
  /** The range of the first map drawn, kept so that the next ones compare. */
  hold?: [number, number];
}

export function hex(c: string): Color {
  const t = c.replace('#', '');
  const full = t.length <= 4 ? [...t].map((x) => x + x).join('') : t;
  const n = [0, 2, 4, 6].map((i) => parseInt(full.slice(i, i + 2) || 'ff', 16));
  return n.map((x) => (Number.isFinite(x) ? x : 0)) as Color;
}

export const css = (c: Color) => `rgb(${c[0]} ${c[1]} ${c[2]} / ${c[3] / 255})`;

export const continuous = (s: Style | undefined): s is Extract<Style, { kind: 'ramp' | 'stretch' }> => s?.kind === 'ramp' || s?.kind === 'stretch';

/** The style that `look` chooses, before its ramp and range. */
export function chosen(own: Style, look: Look, named: NamedStyle[]): Style {
  return (look.style && named.find((n) => n.name === look.style)?.style) || own;
}

export function apply(own: Style, look: Look, named: NamedStyle[], ramps: ColorRamp[]): Style {
  let s = chosen(own, look, named);
  if (!continuous(s)) return s;
  const ramp = ramps.find((r) => r.id === look.ramp)?.colors.map(hex);
  // a style whose ends are fixed has no use for a held range
  const range = look.range ?? (needs(s) ? look.hold : undefined);
  if (s.kind === 'ramp' && ramp && s.stops.length) {
    s = { kind: 'stretch', min: s.stops[0]![0], max: s.stops[s.stops.length - 1]![0], colors: ramp, opacity: s.opacity };
  }
  if (s.kind === 'ramp') {
    let { stops } = s;
    if (look.reverse) {
      const [lo, hi] = [stops[0]![0], stops[stops.length - 1]![0]];
      stops = stops.map(([v, c]) => [lo + hi - v, c] as [number, Color]).reverse();
    }
    if (range) {
      const [lo, hi] = [stops[0]![0], stops[stops.length - 1]![0]];
      const k = hi > lo ? (range[1] - range[0]) / (hi - lo) : 0;
      stops = stops.map(([v, c], i) => [i === stops.length - 1 ? range[1] : range[0] + (v - lo) * k, c]);
    }
    return { ...s, stops };
  }
  let colors = ramp ?? (s.colors && s.colors.length >= 2 ? s.colors : FALLBACK);
  if (look.reverse) colors = [...colors].reverse();
  const out: Style = { ...s, colors };
  return range ? { ...out, min: range[0], max: range[1], percentiles: null, center: null } : out;
}
