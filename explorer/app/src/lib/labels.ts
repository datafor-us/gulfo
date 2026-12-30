// Labels of choices, as people read them.

import { format, type Choice, type Option, type Scalar, type State } from '@gulfo/client';
import type { Hit } from '@gulfo/map';

const MIDNIGHT = /^(\d{4}-\d\d-\d\d)T00:00:00(\.0+)?(Z|\+00:00)?$/;
const MONTH = /^\d{4}-\d\d-01$/;

const plain = (x: unknown) => typeof x === 'string' || typeof x === 'boolean' || (typeof x === 'number' && x === x);

// most are compared with thousands of others, such as days
export const same = (a: unknown, b: unknown) => a === b || (!(plain(a) && plain(b)) && JSON.stringify(a) === JSON.stringify(b));

/** Labels without the time of day where it says nothing, or the day where that is always the first. */
export function readable(labels: string[]): string[] {
  if (!labels.length || !labels.every((l) => MIDNIGHT.test(l))) return labels;
  const days = labels.map((l) => MIDNIGHT.exec(l)![1]!);
  return days.length > 1 && days.every((d) => MONTH.test(d)) && !days.every((d) => d.endsWith('-01-01')) ? days.map((d) => d.slice(0, 7)) : days;
}

const done = new WeakMap<object, Option[]>();

export function options(c: Choice): Option[] {
  const all = c.options ?? [];
  let out = done.get(all);
  if (!out) {
    const l = readable(all.map((o) => o.label));
    out = all.map((o, i) => (l[i] === o.label ? o : { ...o, label: l[i]! }));
    done.set(all, out);
  }
  return out;
}

/** The options that go with the choices before, and the one chosen. */
export function offered(c: Choice): Option[] {
  const all = options(c);
  const ok = (o: Option) => o.available || (Array.isArray(c.value) ? c.value.some((v) => same(v, o.value)) : same(c.value, o.value));
  return all.every(ok) ? all : all.filter(ok);
}

export function labelOf(c: Choice, v: Scalar | Scalar[] = c.value): string {
  if (Array.isArray(v)) return v.length === c.options?.length ? 'All' : v.map((x) => labelOf(c, x)).join(', ');
  return options(c).find((o) => same(o.value, v))?.label ?? String(v ?? '–');
}

/** `calendar_year` is easier to read as "Calendar year". */
export function titled(name: string): string {
  if (!/^[a-z][a-z\d]*(_[a-z\d]+)*$/.test(name)) return name;
  const t = name.replaceAll('_', ' ');
  return t[0]!.toUpperCase() + t.slice(1);
}

/** Temperatures and angles as they're written, for the names files use (`degC`, `degrees_east`). */
const SIGNS: [RegExp, string][] = [
  [/^(deg(rees?)?_?C(elsius)?|celsius)$/i, '°C'],
  [/^(deg(rees?)?_?F(ahrenheit)?|fahrenheit)$/i, '°F'],
  [/^(degrees?|deg)(_(north|east|N|E))?$/, '°'],
  [/^percent$/i, '%'],
];

export function unitText(units: string): string {
  return SIGNS.find(([r]) => r.test(units))?.[1] ?? units;
}

/** A title that may end with its units in brackets. */
export function titleText(title: string): string {
  return title.replace(/\(([^()]+)\)$/, (_, u: string) => `(${unitText(u)})`);
}

export function bytes(n: number): string {
  if (n < 1000) return `${n} B`;
  const u = ['kB', 'MB', 'GB', 'TB'];
  let i = -1;
  do n /= 1000;
  while (++i < u.length - 1 && n >= 999.5);
  return `${n < 10 ? n.toFixed(1) : Math.round(n)} ${u[i]}`;
}

export const count = (n: number) => n.toLocaleString('en-US');

/** A number of a few digits, for ends of ranges and ticks. */
export function brief(x: number): string {
  if (!Number.isFinite(x)) return '–';
  if (x !== 0 && (Math.abs(x) >= 1e7 || Math.abs(x) < 1e-4)) return x.toExponential(2).replace(/\.?0+e/, 'e').replace('e+', 'e');
  return String(Number(x.toPrecision(5)));
}

/** The letters of maps that are compared. */
export const LETTERS = ['A', 'B'];

/** A value as people read it, with its label or units. */
export function valueText(state: State, hit: Hit | undefined): string {
  if (!hit) return 'Outside the data';
  if (hit.value === undefined) return '…';
  if (hit.value === null) return 'No data';
  const { style, display = { scale: 1 }, array } = state;
  if (style?.kind === 'categories') {
    const c = style.classes.find((k) => Number(k.value) === Number(hit.value));
    if (c) return c.label;
  }
  const units = unitText(display.units ?? '');
  return format(display, hit.value, array?.dtype) + (!units || /^[%°]/.test(units) ? units : ` ${units}`);
}

/** The cell's name, or else the pixel or cell by the names that files and downloads use. */
export function placeText(state: State, hit: Hit | undefined): string | undefined {
  const name = Object.entries(hit?.attributes ?? {}).find(([k, v]) => k.toLowerCase() === 'name' && v !== null && v !== '');
  return name ? String(name[1]) : idText(state, hit);
}

/** The pixel or cell, though it has a name. */
export function idText(state: State, hit: Hit | undefined): string | undefined {
  if (!hit) return undefined;
  if (hit.at.length === 2) return `Row ${count(hit.at[0]!)}, column ${count(hit.at[1]!)}`;
  if (hit.level > 0 || hit.id === undefined) return 'Several cells: zoom in to tell them apart';
  return `${titled(String((state.array?.attrs.cell_name as string | undefined) ?? 'cell'))} ${hit.id}`;
}

/** The lines `County: Kent` for those of `names` that there is something to say of. */
export function facts(names: readonly string[], of: Record<string, unknown> = {}): string[] {
  return names.flatMap((n) => {
    const v = of[n];
    if (v === undefined || v === null || v === '') return [];
    return `${titled(n)}: ${typeof v === 'number' && !Number.isInteger(v) ? brief(v) : Array.isArray(v) ? v.join(', ') : typeof v === 'object' ? JSON.stringify(v) : v}`;
  });
}

/** Longitude and latitude as people read them. */
export function degrees([lon, lat]: [number, number]): string {
  const l = ((((lon + 180) % 360) + 360) % 360) - 180;
  return `${Math.abs(lat).toFixed(5)}° ${lat < 0 ? 'S' : 'N'}, ${Math.abs(l).toFixed(5)}° ${l < 0 ? 'W' : 'E'}`;
}
