// The grid itself, over the data: cells' edges and ids, pixels' edges, and chunks.

import type { Box, Chunk, CrsInfo, GridInfo } from '@gulfo/client';
import Feature from 'ol/Feature.js';
import MultiLineString from 'ol/geom/MultiLineString.js';
import Point from 'ol/geom/Point.js';
import VectorLayer from 'ol/layer/Vector.js';
import VectorSource from 'ol/source/Vector.js';
import Fill from 'ol/style/Fill.js';
import Stroke from 'ol/style/Stroke.js';
import Style from 'ol/style/Style.js';
import Text from 'ol/style/Text.js';

import { projection, transform } from './projection.js';

const FONT = '11px ui-monospace, monospace';

export function inspectLayer(): VectorLayer {
  const label = new Text({ font: FONT, fill: new Fill({ color: '#111' }), stroke: new Stroke({ color: 'rgba(255,255,255,.85)', width: 3 }) });
  const styles = {
    pixels: new Style({ stroke: new Stroke({ color: 'rgba(20,20,20,.35)', width: 1 }) }),
    chunks: new Style({ stroke: new Stroke({ color: '#d6249f', width: 1.5 }) }),
    label: new Style({ text: label }),
  };
  return new VectorLayer({
    source: new VectorSource(),
    zIndex: 20,
    updateWhileInteracting: true,
    style: (f) => {
      const kind = f.get('kind') as keyof typeof styles;
      if (kind === 'label') label.setText(f.get('text'));
      return styles[kind];
    },
  });
}

export function labels(at: { at: [number, number]; text: string }[]): Feature[] {
  return at.map((l) => new Feature({ geometry: new Point(l.at), kind: 'label', text: l.text }));
}

/** Lines along a regular grid's pixels at `level` in `box` (in the grid's CRS), or none if there would be too many. */
export function pixelLines(grid: GridInfo, level: number, box: Box): number[][][] {
  const [r0, r1, c0, c1] = window(grid, level, box);
  if (r1 <= r0 || c1 <= c0 || r1 - r0 + c1 - c0 > 600) return [];
  const lines = [];
  for (let r = r0; r <= r1; r++) lines.push(line(grid, level, [r, c0], [r, c1]));
  for (let c = c0; c <= c1; c++) lines.push(line(grid, level, [r0, c], [r1, c]));
  return lines;
}

/** The edges of the chunks in view, and what each holds. */
export function chunkLines(grid: GridInfo, level: number, box: Box, chunks: Chunk[]): { lines: number[][][]; labels: { at: [number, number]; text: string }[] } {
  const [r0, r1, c0, c1] = window(grid, level, box);
  const seen = chunks.filter((k) => k.from.length === 2 && k.from[0]! < r1 && k.to[0]! > r0 && k.from[1]! < c1 && k.to[1]! > c0);
  if (seen.length > 2000) return { lines: [], labels: [] };
  const lines = seen.map(({ from: [a, b], to: [c, d] }) => [
    ...line(grid, level, [a!, b!], [a!, d!]),
    ...line(grid, level, [a!, d!], [c!, d!]),
    ...line(grid, level, [c!, d!], [c!, b!]),
    ...line(grid, level, [c!, b!], [a!, b!]),
  ]);
  const labels = seen.length > 150 ? [] : seen.map((k) => ({
    at: point(grid, level, (Math.max(k.from[0]!, r0) + Math.min(k.to[0]!, r1)) / 2, (Math.max(k.from[1]!, c0) + Math.min(k.to[1]!, c1)) / 2),
    text: k.bytes === null ? 'no data' : k.bytes < 1000 ? `${k.bytes} B` : `${(k.bytes / 1000).toFixed(1)} kB`,
  }));
  return { lines, labels };
}

function point(grid: GridInfo, level: number, r: number, c: number): [number, number] {
  const t = grid.transform!;
  const [h, w] = grid.shapes[0]!;
  // the last pixel of a level may reach past the grid
  const [row, col] = [Math.min(h!, r * 2 ** level), Math.min(w!, c * 2 ** level)];
  return [t[0] * col + t[1] * row + t[2], t[3] * col + t[4] * row + t[5]];
}

/** A straight line in the grid's CRS, with points between as it may be a curve in the view's. */
function line(grid: GridInfo, level: number, a: [number, number], b: [number, number]): number[][] {
  const n = 12;
  return Array.from({ length: n + 1 }, (_, i) => point(grid, level, a[0] + ((b[0] - a[0]) * i) / n, a[1] + ((b[1] - a[1]) * i) / n));
}

/** The rows and columns at `level` that `box` touches. */
function window(grid: GridInfo, level: number, box: Box): [number, number, number, number] {
  const t = grid.transform!;
  const s = 2 ** level;
  const [h, w] = grid.shapes[level]!;
  const range = (a: number, b: number, n: number): [number, number] => [
    Math.max(0, Math.floor(Math.min(a, b))),
    Math.min(n, Math.ceil(Math.max(a, b))),
  ];
  const [r0, r1] = range((box[1] - t[5]) / t[4] / s, (box[3] - t[5]) / t[4] / s, h!);
  const [c0, c1] = range((box[0] - t[2]) / t[0] / s, (box[2] - t[2]) / t[0] / s, w!);
  return [r0, r1, c0, c1];
}

export function lineFeature(kind: 'pixels' | 'chunks', lines: number[][][], from: CrsInfo, to: CrsInfo): Feature {
  const f = transform(projection(from), projection(to));
  const there = from.code === to.code ? lines : lines.map((l) => l.map((p) => f(p)).filter((p) => p.every(Number.isFinite)));
  return new Feature({ geometry: new MultiLineString(there.filter((l) => l.length > 1)), kind });
}
