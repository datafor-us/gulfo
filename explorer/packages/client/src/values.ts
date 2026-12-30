// Values as people read them (crates/gulfo-browse/src/units.rs).

import type { Display, Values } from './types.js';

/** 1/scale where that's a whole number: dividing by it gives 1.234 for 1234, not 1.2340000000000002. */
function divisor(d: Display): number | undefined {
  const n = Math.round(1 / d.scale);
  return n > 1 && Math.abs(n * d.scale - 1) < 1e-14 ? n : undefined;
}

/** A stored value in the units shown. */
export function shown(d: Display, x: number): number {
  const n = divisor(d);
  return n === undefined ? x * d.scale : x / n;
}

/** What's stored for a value in the units shown. */
export function stored(d: Display, x: number): number {
  const n = divisor(d);
  return n === undefined ? x / d.scale : x * n;
}

/** The shortest text that a 32-bit float is read back from. */
function single(x: number): string {
  for (let p = 6; p < 9; p++) {
    const t = Number(x.toPrecision(p));
    if (Math.fround(t) === Math.fround(x)) return String(t);
  }
  return String(x);
}

/** The text of a stored value, without units. 32-bit floats (`float32`) have fewer digits. */
export function format(d: Display, x: number | bigint, dtype?: string): string {
  if (typeof x === 'bigint') {
    const n = Number(x);
    if (d.scale === 1 && !d.decimals && BigInt(n) !== x) return String(x);
    x = n;
  }
  const y = shown(d, x);
  if (d.decimals !== undefined && Number.isFinite(y)) {
    const t = y.toFixed(d.decimals);
    return /^-[0.]*$/.test(t) ? t.slice(1) : t;
  }
  return dtype === 'float32' ? single(y) : String(y === 0 ? 0 : y);
}

/** Whether a value of an array with `fill` is missing. */
export function isMissing(v: number | bigint, fill: unknown): boolean {
  if (typeof v === 'bigint') return fill !== null && fill !== undefined && String(v) === String(fill);
  return v !== v || (typeof fill === 'number' && v === fill) || (typeof fill === 'boolean' && v === Number(fill));
}

/** `values` as 32-bit floats for the GPU, with `missing` in place of missing ones. */
export function toFloat32(values: Values, fill: unknown, missing = NaN): Float32Array<ArrayBuffer> {
  const out = new Float32Array(values.length);
  for (let i = 0; i < values.length; i++) {
    const v = values[i]!;
    out[i] = isMissing(v, fill) ? missing : Number(v);
  }
  return out;
}
