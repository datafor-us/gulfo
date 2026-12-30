// Values to colors, as `gulfo_render::style::Painter` does it, so that a page and a server
// draw the same map.

import type { Color, Style, Values } from '@gulfo/client';

/** What a stretch without colors is drawn in. */
export const FALLBACK: Color[] = [
  [68, 1, 84, 255],
  [59, 82, 139, 255],
  [33, 145, 140, 255],
  [94, 201, 98, 255],
  [253, 231, 37, 255],
];
const CLEAR: Color = [0, 0, 0, 0];

export type Scale =
  | { kind: 'classes'; entries: { label: string; color: Color; value?: unknown; from?: number; to?: number }[] }
  | { kind: 'ramp'; stops: [number, Color][]; clip: boolean };

/** The percentiles that a style needs values at before it can color any. */
export function needs(style: Style): [number, number] | undefined {
  if (style.kind !== 'stretch' || (isNumber(style.min) && isNumber(style.max))) return undefined;
  return style.percentiles ?? [0, 100];
}

const isNumber = (v: unknown): v is number => typeof v === 'number' && Number.isFinite(v);
const numeric = (v: unknown) => (typeof v === 'number' || typeof v === 'boolean' ? Number(v) : NaN);

function fade(c: Color, opacity = 1): Color {
  return opacity === 1 ? c : [c[0], c[1], c[2], Math.round(c[3] * Math.min(1, Math.max(0, opacity)))];
}

/** The lowest and highest value that a stretch covers. */
export function limits(style: Extract<Style, { kind: 'stretch' }>, stats?: [number, number] | null): [number, number] {
  let lo = isNumber(style.min) ? style.min : (stats?.[0] ?? 0);
  let hi = isNumber(style.max) ? style.max : (stats?.[1] ?? 1);
  if (isNumber(style.center)) {
    const r = Math.max(Math.abs(lo - style.center), Math.abs(hi - style.center)) || 1;
    [lo, hi] = [style.center - r, style.center + r];
  }
  return [lo, hi > lo ? hi : lo + 1];
}

/** The place of a value's class among the entries of a legend, or -1. */
export function classOf(scale: Extract<Scale, { kind: 'classes' }>, v: number): number {
  const { entries } = scale;
  const i = entries.findIndex((e) => (e.from === undefined ? numeric(e.value) === v : v >= e.from && (e.to === undefined || v < e.to)));
  // the last class has its upper end
  return i < 0 && entries[entries.length - 1]?.to === v ? entries.length - 1 : i;
}

/** Colors values in a style. `stats` are the values at the percentiles it `needs`. */
export class Painter {
  readonly scale: Scale;
  private categories?: Map<number, number>;
  private breaks: number[] = [];

  constructor(
    readonly style: Style,
    stats?: [number, number] | null,
  ) {
    if (style.kind === 'categories') {
      this.categories = new Map();
      style.classes.forEach((c, i) => {
        const v = numeric(c.value);
        if (!this.categories!.has(v)) this.categories!.set(v, i);
      });
      this.scale = { kind: 'classes', entries: style.classes.map((c) => ({ ...c })) };
    } else if (style.kind === 'classes') {
      this.breaks = style.breaks;
      this.scale = {
        kind: 'classes',
        entries: style.colors.map((c, i) => ({
          label: style.labels[i] ?? '',
          color: fade(c, style.opacity),
          from: style.breaks[i],
          to: style.breaks[i + 1],
        })),
      };
    } else if (style.kind === 'ramp') {
      this.scale = { kind: 'ramp', stops: style.stops.map(([v, c]) => [v, fade(c, style.opacity)]), clip: style.clip ?? false };
    } else {
      const [lo, hi] = limits(style, stats);
      const colors = style.colors && style.colors.length >= 2 ? style.colors : FALLBACK;
      const at = (i: number) => lo + ((hi - lo) * i) / (colors.length - 1);
      this.scale = { kind: 'ramp', stops: colors.map((c, i) => [at(i), fade(c, style.opacity)]), clip: false };
    }
  }

  /** The class of a value, or -1. */
  classOf(v: number): number {
    if (this.scale.kind !== 'classes') return -1;
    if (this.categories) return this.categories.get(v) ?? -1;
    const n = this.scale.entries.length;
    const b = this.breaks;
    if (v === b[b.length - 1]) return n - 1;
    const i = upper(b.length, (k) => b[k]! <= v);
    return i > n ? -1 : i - 1;
  }

  /** The color of a value that isn't missing; clear outside the style. */
  color(v: number): Color {
    if (this.scale.kind === 'classes') return this.scale.entries[this.classOf(v)]?.color ?? CLEAR;
    const { stops, clip } = this.scale;
    const [first, last] = [stops[0], stops[stops.length - 1]];
    if (!first || !last || v !== v || (clip && (v < first[0] || v > last[0]))) return CLEAR;
    const i = upper(stops.length, (k) => stops[k]![0] <= v);
    if (i === 0) return first[1];
    if (i === stops.length) return last[1];
    const [v0, c0] = stops[i - 1]!;
    const [v1, c1] = stops[i]!;
    const t = (v - v0) / (v1 - v0);
    return c0.map((c, k) => Math.round(c + (c1[k]! - c) * t)) as Color;
  }

  /** The label of a value's class. */
  label(v: number): string | undefined {
    return this.scale.kind === 'classes' && this.categories ? this.scale.entries[this.classOf(v)]?.label : undefined;
  }

  private tables = new Map<string, Uint32Array>();

  /** The colors of `values`, missing ones (`fill` or NaN) clear. */
  paint(values: Values, fill: unknown): Uint8Array<ArrayBuffer> {
    const out = new Uint32Array(values.length);
    const none = typeof fill === 'boolean' ? Number(fill) : fill;
    const pack = (v: number) => {
      const c = this.color(v);
      return ((c[3] << 24) | (c[2] << 16) | (c[1] << 8) | c[0]) >>> 0;
    };
    if (values instanceof BigInt64Array || values instanceof BigUint64Array) {
      const f = none === null || none === undefined ? undefined : BigInt(none as number | string);
      for (let i = 0; i < values.length; i++) if (values[i] !== f) out[i] = pack(Number(values[i]));
    } else if (values.BYTES_PER_ELEMENT <= 2 && values.length > 4096) {
      // few different values: a table of all of their colors
      const key = `${values.constructor.name} ${String(none)}`;
      const signed = values instanceof Int8Array || values instanceof Int16Array;
      const n = 1 << (8 * values.BYTES_PER_ELEMENT);
      const first = signed ? -n / 2 : 0;
      let table = this.tables.get(key);
      if (!table) {
        table = Uint32Array.from({ length: n }, (_, i) => (i + first === none ? 0 : pack(i + first)));
        this.tables.set(key, table);
      }
      for (let i = 0; i < values.length; i++) out[i] = table[(values[i] as number) - first]!;
    } else {
      for (let i = 0; i < values.length; i++) {
        const v = values[i] as number;
        if (v === v && v !== none) out[i] = pack(v);
      }
    }
    return new Uint8Array(out.buffer);
  }
}

/** The number of leading places where `f` holds. */
function upper(n: number, f: (i: number) => boolean): number {
  let lo = 0;
  let hi = n;
  while (lo < hi) {
    const mid = (lo + hi) >> 1;
    if (f(mid)) lo = mid + 1;
    else hi = mid;
  }
  return lo;
}
