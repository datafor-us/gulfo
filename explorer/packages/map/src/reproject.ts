// The shapes of vector tiles, in the view's CRS once and for all. OpenLayers changes the coordinates
// of a tile that is in another CRS whenever it draws the tile at another zoom, which can take
// longer than all else that a map does.

import type { Extent } from 'ol/extent.js';
import type { TransformFunction } from 'ol/proj.js';
import { equivalent, getTransform } from 'ol/proj.js';
import type Projection from 'ol/proj/Projection.js';
import type RenderFeature from 'ol/render/Feature.js';
import type VectorTileSource from 'ol/source/VectorTile.js';
import type VectorTile from 'ol/VectorTile.js';

/** Cells across a tile, and how much of a cell's width (a tile is about 512 pixels) places in it may be off by. */
const CELLS = 16;
const OFF = 1 / 256;

/** Have the tiles of `source` be in `view` as soon as they've loaded. */
export function reproject(source: VectorTileSource, view: Projection) {
  const from = source.getProjection();
  if (!from || equivalent(from, view)) return;
  const f = getTransform(from, view);
  if (!f) return;
  const load = source.getTileLoadFunction();
  source.setTileLoadFunction((t, url) => {
    const tile = t as unknown as VectorTile<RenderFeature>;
    const set = tile.setFeatures.bind(tile);
    tile.setFeatures = (features) => {
      if (features.length) {
        const g = tile.extent ? interpolated(f, tile.extent) : f;
        for (const s of features) s.applyTransform(g);
      }
      tile.projection = view;
      set(features);
    };
    load(t, url);
  });
}

/**
 * `f`, for the many places of a tile: it is computed at the corners of cells, and between those where that
 * is good enough. Elsewhere, and outside the tile and the cells around it, places are computed one by one.
 */
export function interpolated(f: TransformFunction, [x0, y0, x1, y1]: Extent): TransformFunction {
  const across = CELLS + 2;
  const [w, h] = [(x1! - x0!) / CELLS, (y1! - y0!) / CELLS];
  const [left, bottom] = [x0! - w, y0! - h];
  // corners, and what's halfway between them to compare with
  const row = 2 * across + 1;
  const places: number[] = [];
  for (let j = 0; j < row; j++) for (let i = 0; i < row; i++) places.push(left + (i * w) / 2, bottom + (j * h) / 2);
  const at = f(places, undefined, 2);
  const good = new Uint8Array(across * across);
  for (let j = 0; j < across; j++) {
    for (let i = 0; i < across; i++) {
      const a = 2 * (2 * j * row + 2 * i);
      const [b, c] = [a + 4, a + 4 * row];
      const d = c + 4;
      const most = Math.hypot(at[b]! - at[a]!, at[b + 1]! - at[a + 1]!) * OFF;
      // the middles of the sides too: the errors of a conformal map cancel out at the centre
      const near = (p: number, ...of: number[]) =>
        [0, 1].every((k) => Math.abs(of.reduce((s, q) => s + at[q + k]!, 0) / of.length - at[p + k]!) <= most);
      const middle = a + 2 * row + 2;
      good[j * across + i] = Number(most < Infinity && near(a + 2, a, b) && near(c + 2, c, d) && near(middle - 2, a, c) && near(middle + 2, b, d) && near(middle, a, b, c, d));
    }
  }
  return (input, output = new Array<number>(input.length), _dimension, stride = 2) => {
    for (let n = 0; n < input.length; n += stride) {
      const [x, y] = [(input[n]! - left) / w, (input[n + 1]! - bottom) / h];
      const [i, j] = [Math.floor(x), Math.floor(y)];
      if (i >= 0 && j >= 0 && i < across && j < across && good[j * across + i]) {
        const a = 2 * (2 * j * row + 2 * i);
        const c = a + 4 * row;
        const [u, v] = [x - i, y - j];
        for (let k = 0; k < 2; k++) {
          output[n + k] = (1 - v) * ((1 - u) * at[a + k]! + u * at[a + k + 4]!) + v * ((1 - u) * at[c + k]! + u * at[c + k + 4]!);
        }
      } else {
        const p = f([input[n]!, input[n + 1]!], undefined, 2);
        output[n] = p[0]!;
        output[n + 1] = p[1]!;
      }
    }
    return output;
  };
}
