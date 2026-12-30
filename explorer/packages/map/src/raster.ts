// Pixels: tiles cut along the grid's own, so that none is resampled in the grid's CRS.

import type { CrsInfo, GridInfo, Read, Source, Values } from '@gulfo/client';
import { getIntersection, isEmpty } from 'ol/extent.js';
import type Projection from 'ol/proj/Projection.js';
import WebGLTile from 'ol/layer/WebGLTile.js';
import DataTile from 'ol/source/DataTile.js';
import TileGrid from 'ol/tilegrid/TileGrid.js';

import type { Hit } from './map.js';
import type { Painter } from './painter.js';
import { projection, transform } from './projection.js';

const TILE = 256;
/** The most bytes of values kept for hovering and restyling. */
const KEEP = 64 * 1024 * 1024;

/** Levels for the screen's own pixels, which there may be several of to a CSS pixel. */
class SharpGrid extends TileGrid {
  override getZForResolution(resolution: number, direction?: Parameters<TileGrid['getZForResolution']>[1]): number {
    return super.getZForResolution(resolution / Math.min(2, globalThis.devicePixelRatio || 1), direction);
  }
}

interface Tile {
  rows: number;
  cols: number;
  values: Values;
}

/** The values of tiles seen lately. */
export class TileCache {
  private tiles = new Map<string, Tile>();
  private bytes = 0;

  get(key: string): Tile | undefined {
    const t = this.tiles.get(key);
    if (t) {
      this.tiles.delete(key);
      this.tiles.set(key, t);
    }
    return t;
  }

  peek(key: string): Tile | undefined {
    return this.tiles.get(key);
  }

  set(key: string, t: Tile) {
    this.bytes += t.values.byteLength - (this.tiles.get(key)?.values.byteLength ?? 0);
    this.tiles.delete(key);
    this.tiles.set(key, t);
    for (const [k, old] of this.tiles) {
      if (this.bytes <= KEEP) break;
      this.tiles.delete(k);
      this.bytes -= old.values.byteLength;
    }
  }

  clear() {
    this.tiles.clear();
    this.bytes = 0;
  }
}

/** Why a grid's pixels can't be drawn, if they can't. */
export function undrawable(grid: GridInfo): string | undefined {
  const t = grid.transform;
  if (!t) return 'The grid has no transform.';
  if (t[1] || t[3]) return "The grid is rotated, which the map can't show yet.";
  if (!(t[0] > 0) || !t[4]) return "The grid runs from right to left, which the map can't show.";
  return undefined;
}

/** Metres per unit of a projection. */
const metres = (p: Projection) => p.getMetersPerUnit() ?? 1;

export class RasterDrawing {
  readonly kind = 'raster';
  readonly layer: WebGLTile;
  private grid: SharpGrid;
  private key: string;

  constructor(
    private source: Source,
    readonly read: Read,
    private info: GridInfo,
    private crs: CrsInfo,
    /** The map's own projection. */
    private view: Projection,
    /** How many overviews the array has, which can be fewer than its grid. */
    private levels: number,
    private fill: unknown,
    readonly painter: Painter,
    private cache: TileCache,
    private failed: (e: unknown) => void,
  ) {
    const [a, , c, , e, f] = info.transform!;
    const [h, w] = info.shapes[0] as [number, number];
    const n = levels;
    this.key = JSON.stringify(read);
    const height = Math.abs(e) * h;
    const top = e < 0 ? f : f + height;
    // pixels as wide as they are tall, but for rounding, tile best
    const ratio = Math.abs(Math.abs(e) / a - 1) < 1e-6 ? 1 : Math.abs(e) / a;
    this.grid = new SharpGrid({
      // a grid stored from the bottom up has its levels' partial pixels at the top
      origins: info.shapes.slice(0, n + 1).map((_, z) => [c, e < 0 ? top : f + info.shapes[n - z]![0]! * e * 2 ** (n - z)]),
      extent: [c, top - height, c + a * w, top],
      tileSize: [TILE, TILE * ratio],
      resolutions: Array.from({ length: n + 1 }, (_, z) => a * 2 ** (n - z)),
    });
    const source_ = new DataTile({
      projection: projection(crs),
      tileGrid: this.grid,
      tileSize: TILE,
      bandCount: 4,
      interpolate: false,
      wrapX: false,
      transition: 0,
      loader: (z, x, y, { signal }) => this.load(n - z, x, y, signal),
    });
    // without levels coarse enough, seeing all of a grid would read all of it
    const [ch, cw] = info.shapes[n]!;
    const all = Math.ceil(ch! / TILE) * Math.ceil(cw! / TILE);
    this.layer = new WebGLTile({
      source: source_,
      opacity: 0,
      cacheSize: 256,
      ...(all > 256 ? { maxResolution: (a * 2 ** n * 4 * metres(projection(crs))) / metres(view) } : {}),
    });
  }

  /** The rows from the top of the map to those that are stored, which may start at the bottom. */
  private rows(level: number, y: number): [number, number] {
    const h = this.info.shapes[level]![0]!;
    const [r0, r1] = [Math.min(h, y * TILE), Math.min(h, (y + 1) * TILE)];
    return this.info.transform![4] < 0 ? [r0, r1] : [h - r1, h - r0];
  }

  private async load(level: number, x: number, y: number, signal: AbortSignal): Promise<Uint8Array> {
    const w = this.info.shapes[level]![1]!;
    const [r0, r1] = this.rows(level, y);
    const [c0, c1] = [x * TILE, Math.min(w, (x + 1) * TILE)];
    const out = new Uint8Array(TILE * TILE * 4);
    if (r1 <= r0 || c1 <= c0) return out;
    const key = `${this.key} ${level}/${x}/${y}`;
    let t = this.cache.get(key);
    if (!t) {
      try {
        const values = await this.source.read(this.read, { level, ranges: [r0, r1, c0, c1], signal });
        t = { rows: r1 - r0, cols: c1 - c0, values };
      } catch (e) {
        if (!signal.aborted) this.failed(e);
        throw e;
      }
      this.cache.set(key, t);
    }
    const colors = this.painter.paint(t.values, this.fill);
    const up = this.info.transform![4] > 0;
    for (let r = 0; r < t.rows; r++) {
      const from = (up ? t.rows - 1 - r : r) * t.cols * 4;
      out.set(colors.subarray(from, from + t.cols * 4), r * TILE * 4);
    }
    return out;
  }

  /** The same with other colors. */
  restyled(painter: Painter): RasterDrawing {
    const { source, read, info, crs, view, levels, fill, cache, failed } = this;
    return new RasterDrawing(source, read, info, crs, view, levels, fill, painter, cache, failed);
  }

  /** Whether what is in view, `extent`, has been drawn. */
  done(extent: number[]): boolean {
    // OpenLayers doesn't draw a layer that is out of view, so it would never be complete
    const all = this.layer.getSource()?.getTileGridForProjection(this.view).getExtent();
    if (all && isEmpty(getIntersection(extent, all))) return true;
    const r = this.layer.getRenderer() as unknown as { renderComplete?: boolean } | null;
    return r?.renderComplete === true;
  }

  /** The pixel at a place in the CRS `view`, and its value as far as it has been read. */
  hit(at: number[], view: Projection, resolution: number): Hit | undefined {
    const own = projection(this.crs);
    const p = view === own ? at : transform(view, own)(at);
    const [a, , c, , e, f] = this.info.transform!;
    const [h, w] = this.info.shapes[0] as [number, number];
    const col = Math.floor((p[0]! - c) / a);
    const row = Math.floor((p[1]! - f) / e);
    if (!(col >= 0 && col < w && row >= 0 && row < h)) return undefined;
    const shown = this.levels - this.grid.getZForResolution(resolution);
    // the level on screen, or whatever else there is
    const order = [shown, ...Array.from({ length: this.levels + 1 }, (_, i) => i).filter((l) => l !== shown)];
    for (const level of order) {
      const [lh, lw] = this.info.shapes[level] as [number, number];
      const [r, k] = [Math.min(lh - 1, row >> level), Math.min(lw - 1, col >> level)];
      const y = Math.floor((e < 0 ? r : lh - 1 - r) / TILE);
      const t = this.cache.peek(`${this.key} ${level}/${Math.floor(k / TILE)}/${y}`);
      if (!t) continue;
      const r0 = this.rows(level, y)[0];
      return { at: [row, col], level, value: t.values[(r - r0) * t.cols + (k % TILE)] };
    }
    return { at: [row, col], level: shown };
  }

  /** The level drawn at a resolution of the grid's CRS. */
  level(resolution: number): number {
    return this.levels - this.grid.getZForResolution(resolution);
  }

  dispose() {
    const s = this.layer.getSource();
    this.layer.dispose();
    s?.dispose();
  }
}
