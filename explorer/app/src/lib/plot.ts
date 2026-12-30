// Geometry of charts and scales.

import type { Scalar, Series } from '@gulfo/client';

import { same } from './labels';

/** For each of `values`, its place in `among`, or -1. */
export function places(values: Scalar[], among: Scalar[]): Int32Array {
  const key = (v: Scalar) => (typeof v === 'string' ? v : JSON.stringify(v));
  const where = new Map(among.map((v, k) => [key(v), k]));
  return Int32Array.from(values, (v) => where.get(key(v)) ?? -1);
}

export function sameData(a: Series, b: Series): boolean {
  const [x, y] = [a.data, b.data];
  if (x.length !== y.length || !a.values.every((v, k) => same(v, b.values[k]))) return false;
  for (let k = 0; k < x.length; k++) if (x[k] !== y[k] && !(x[k] !== x[k] && y[k] !== y[k])) return false;
  return true;
}

/** Round numbers between two values. */
export function ticks(lo: number, hi: number, about: number): number[] {
  const span = hi - lo;
  if (!(span > 0) || !Number.isFinite(span)) return [];
  const power = 10 ** Math.floor(Math.log10(span / about));
  const step = [1, 2, 5, 10].map((m) => m * power).find((s) => span / s <= about) ?? span;
  const [a, b] = [Math.ceil(lo / step - 1e-9), Math.floor(hi / step + 1e-9)];
  // values so close that numbers don't tell the ticks apart
  if (!Number.isSafeInteger(a) || !Number.isSafeInteger(b)) return [];
  const out = Array.from({ length: Math.max(0, b - a + 1) }, (_, i) => Number(((a + i) * step).toPrecision(12)));
  return out.filter((x, i) => x !== out[i - 1]);
}

/** Whether there is a value at `k`: not when it's missing, or beyond an end. */
export const has = (y: Float64Array, k: number) => !Number.isNaN(y[k] ?? NaN);

/** The path of a line: all its points, or the ends and extremes of each pixel when there are more of those. */
export function path(y: Float64Array, X: Float64Array, Y: (v: number) => number, dense: boolean): string {
  const parts: string[] = [];
  let pen = false;
  const put = (k: number) => {
    parts.push(`${pen ? 'L' : 'M'}${X[k]!.toFixed(1)},${Y(y[k]!).toFixed(1)}`);
    pen = true;
  };
  for (let k = 0; k < y.length; ) {
    if (!has(y, k)) {
      pen = false;
      k++;
      continue;
    }
    if (!dense) {
      put(k++);
      continue;
    }
    const start = k;
    const pixel = Math.floor(X[k]!);
    let [low, high] = [k, k];
    for (; k < y.length && has(y, k) && Math.floor(X[k]!) === pixel; k++) {
      if (y[k]! < y[low]!) low = k;
      if (y[k]! > y[high]!) high = k;
    }
    const alone = !pen && k === start + 1 && !has(y, k);
    for (const j of new Set([start, Math.min(low, high), Math.max(low, high), k - 1])) put(j);
    // a line of no length is a dot
    if (alone) parts.push('h0');
  }
  return parts.join('');
}
