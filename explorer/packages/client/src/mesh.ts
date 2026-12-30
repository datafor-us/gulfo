// Polygons as triangles, and the cell at a place.

import earcut from 'earcut';

import type { Box, Mesh } from './types.js';

/** A grid level's polygons (`session::Mesh` in crates/gulfo-wasm). */
export interface Rings {
  xy: Float32Array<ArrayBuffer>;
  ends: Uint32Array;
  cell: Uint32Array;
  hole: Uint8Array;
  origin: Float64Array;
  bounds: Float64Array | null;
  cells: number;
}

export function triangulate(r: Rings): Mesh {
  const vertices = r.xy.length / 2;
  const cell = new Uint32Array(vertices);
  // a polygon of n points and h holes has n + 2h - 2 triangles; rings repeat their first point
  let triangles = new Uint32Array(Math.max(3, (vertices + r.ends.length) * 3));
  let n = 0;
  for (let i = 0, start = 0; i < r.ends.length; ) {
    const first = start;
    const holes: number[] = [];
    const c = r.cell[i]!;
    start = r.ends[i++]!;
    while (i < r.ends.length && r.hole[i]) {
      holes.push(start - first);
      start = r.ends[i++]!;
    }
    cell.fill(c, first, start);
    const t = earcut(r.xy.subarray(first * 2, start * 2), holes);
    if (n + t.length > triangles.length) {
      const more = new Uint32Array((n + t.length) * 2);
      more.set(triangles);
      triangles = more;
    }
    for (const k of t) triangles[n++] = k + first;
  }
  return {
    xy: r.xy,
    cell,
    triangles: triangles.slice(0, n),
    origin: [r.origin[0]!, r.origin[1]!],
    bounds: r.bounds && (Array.from(r.bounds) as Box),
    cells: r.cells,
  };
}

/** The edges of all rings, as pairs of vertices of the mesh. */
export function edges(r: Rings): Uint32Array {
  const out = new Uint32Array(Math.max(0, (r.xy.length / 2 - r.ends.length) * 2));
  let n = 0;
  let start = 0;
  for (const end of r.ends) {
    for (let i = start; i + 1 < end; i++) {
      out[n++] = i;
      out[n++] = i + 1;
    }
    start = end;
  }
  return out.slice(0, n);
}

/** Finds cells by place. */
export class Shapes {
  /** The first ring of each cell, and one past the last cell's. Rings are in cell order. */
  private first: Uint32Array;
  private boxes: Float32Array;

  constructor(private r: Rings) {
    this.first = new Uint32Array(r.cells + 1).fill(r.ends.length);
    this.boxes = new Float32Array(r.cells * 4);
    for (let i = 0; i < this.boxes.length; i += 4) this.boxes.set([Infinity, Infinity, -Infinity, -Infinity], i);
    for (let i = r.ends.length - 1; i >= 0; i--) {
      const c = r.cell[i]!;
      this.first[c] = i;
      const b = c * 4;
      for (let k = i ? r.ends[i - 1]! : 0; k < r.ends[i]!; k++) {
        const x = r.xy[2 * k]!;
        const y = r.xy[2 * k + 1]!;
        if (x < this.boxes[b]!) this.boxes[b] = x;
        if (y < this.boxes[b + 1]!) this.boxes[b + 1] = y;
        if (x > this.boxes[b + 2]!) this.boxes[b + 2] = x;
        if (y > this.boxes[b + 3]!) this.boxes[b + 3] = y;
      }
    }
    // cells without shapes start where the next one does
    for (let c = r.cells - 1; c >= 0; c--) if (this.first[c] === r.ends.length) this.first[c] = this.first[c + 1]!;
  }

  /** The cell at a place in the mesh's CRS, or -1. */
  at(px: number, py: number): number {
    const x = px - this.r.origin[0]!;
    const y = py - this.r.origin[1]!;
    const b = this.boxes;
    for (let c = 0; c < this.r.cells; c++) {
      const i = c * 4;
      if (x >= b[i]! && y >= b[i + 1]! && x <= b[i + 2]! && y <= b[i + 3]! && this.inside(c, x, y)) return c;
    }
    return -1;
  }

  private inside(c: number, x: number, y: number): boolean {
    // over all rings, holes too: a place in one is crossed into and out of
    const { xy, ends } = this.r;
    let odd = false;
    for (let i = this.first[c]!; i < this.first[c + 1]!; i++) {
      const start = i ? ends[i - 1]! : 0;
      for (let k = start, j = ends[i]! - 1; k < ends[i]!; j = k++) {
        const yk = xy[2 * k + 1]!;
        const yj = xy[2 * j + 1]!;
        if (yk > y !== yj > y && x < ((xy[2 * j]! - xy[2 * k]!) * (y - yk)) / (yj - yk) + xy[2 * k]!) odd = !odd;
      }
    }
    return odd;
  }

  /**
   * Cells whose box meets `box`, each with a point inside it: at most `max` of them, or none
   * when there are more.
   */
  within(box: Box, max: number): { cell: number; at: [number, number] }[] {
    const [ox, oy] = [this.r.origin[0]!, this.r.origin[1]!];
    const [x0, y0, x1, y1] = [box[0] - ox, box[1] - oy, box[2] - ox, box[3] - oy];
    const b = this.boxes;
    const found: number[] = [];
    for (let c = 0; c < this.r.cells; c++) {
      const i = c * 4;
      if (b[i]! > x1 || b[i + 1]! > y1 || b[i + 2]! < x0 || b[i + 3]! < y0) continue;
      if (found.push(c) > max) return [];
    }
    return found.map((cell) => {
      const [x, y] = this.middle(cell);
      return { cell, at: [x + ox, y + oy] };
    });
  }

  /** The middle of the widest part of a cell, halfway up its largest polygon. */
  private middle(c: number): [number, number] {
    const { xy, ends, hole } = this.r;
    let [low, high, most] = [0, 0, -1];
    for (let i = this.first[c]!; i < this.first[c + 1]!; i++) {
      if (hole[i]) continue;
      let [x0, y0, x1, y1] = [Infinity, Infinity, -Infinity, -Infinity];
      for (let k = i ? ends[i - 1]! : 0; k < ends[i]!; k++) {
        const [x, y] = [xy[2 * k]!, xy[2 * k + 1]!];
        [x0, y0, x1, y1] = [Math.min(x0, x), Math.min(y0, y), Math.max(x1, x), Math.max(y1, y)];
      }
      const size = (x1 - x0) * (y1 - y0);
      if (size > most) [low, high, most] = [y0, y1, size];
    }
    // off any vertex by a hair, as those are often at the very middle
    const y = low + (high - low) * 0.50017;
    const cross: number[] = [];
    for (let i = this.first[c]!; i < this.first[c + 1]!; i++) {
      for (let k = i ? ends[i - 1]! : 0; k + 1 < ends[i]!; k++) {
        const [xa, ya, xb, yb] = [xy[2 * k]!, xy[2 * k + 1]!, xy[2 * k + 2]!, xy[2 * k + 3]!];
        if (ya > y !== yb > y) cross.push(xa + ((xb - xa) * (y - ya)) / (yb - ya));
      }
    }
    cross.sort((a, b) => a - b);
    let best: [number, number] = [0, 0];
    for (let i = 0; i + 1 < cross.length; i += 2) if (cross[i + 1]! - cross[i]! > best[1] - best[0]) best = [cross[i]!, cross[i + 1]!];
    return [(best[0] + best[1]) / 2, y];
  }

  /** The rings of a cell, in the mesh's CRS; each polygon's outside before its holes. */
  rings(c: number): { hole: boolean; points: [number, number][] }[] {
    const { xy, ends, hole, origin } = this.r;
    const out = [];
    for (let i = this.first[c] ?? 0; i < (this.first[c + 1] ?? 0); i++) {
      const points: [number, number][] = [];
      for (let k = i ? ends[i - 1]! : 0; k < ends[i]!; k++) points.push([xy[2 * k]! + origin[0]!, xy[2 * k + 1]! + origin[1]!]);
      out.push({ hole: hole[i] === 1, points });
    }
    return out;
  }
}
