// Coordinate systems, and a view that several maps share.

import type { Box, CrsInfo } from '@gulfo/client';
import type OlMap from 'ol/Map.js';
import { containsCoordinate, getCenter, intersects } from 'ol/extent.js';
import Projection from 'ol/proj/Projection.js';
import { register } from 'ol/proj/proj4.js';
import { addProjection, get, getPointResolution, getTransform } from 'ol/proj.js';
import View from 'ol/View.js';
import proj4 from 'proj4';

export const WEB_MERCATOR: CrsInfo = {
  code: 'EPSG:3857',
  known: true,
  proj4: null,
  epsg: 3857,
  geographic: false,
  metres_per_unit: 1,
};

/**
 * proj4, but what is nowhere stays nowhere. A place too far from a CRS's own has no finite coordinates in it;
 * proj4 throws when OpenLayers asks where those are, in the midst of drawing, and the map never completes.
 */
const calm = Object.assign(
  (from: string, to: string) => {
    const t = proj4(from, to);
    const safe = (f: (at: number[]) => number[]) => (at: number[]) => (Number.isFinite(at[0]) && Number.isFinite(at[1]) ? f(at) : at.map(() => NaN));
    return { ...t, forward: safe(t.forward), inverse: safe(t.inverse) };
  },
  { defs: proj4.defs },
) as unknown as typeof proj4;

/** The OpenLayers projection of a CRS. One that isn't known can still be shown, on its own. */
export function projection(crs: CrsInfo): Projection {
  const have = get(crs.code);
  if (have) return have;
  if (crs.proj4) {
    proj4.defs(crs.code, crs.proj4);
    register(calm);
    const p = get(crs.code);
    if (p) return p;
  }
  const p = new Projection({ code: crs.code, units: crs.geographic ? 'degrees' : 'm', metersPerUnit: crs.metres_per_unit });
  addProjection(p);
  return p;
}

const LONLAT = get('EPSG:4326')!;

/** The function that changes coordinates from one CRS to another; it leaves them if it can't. */
export function transform(from: Projection, to: Projection): (at: number[]) => number[] {
  const f = from === to ? null : getTransform(from, to);
  return f ? (at) => f(at.slice(), undefined, 2) : (at) => at;
}

/** Whether coordinates can be changed from one CRS to the other. */
export function related(a: CrsInfo, b: CrsInfo): boolean {
  const located = (c: CrsInfo) => c.proj4 !== null || c.epsg === 3857 || c.epsg === 4326;
  return a.code === b.code || (located(a) && located(b));
}

/** The part of `to` that `extent`, in `from`, covers. */
export function extentIn(extent: Box, from: Projection, to: Projection): Box | undefined {
  if (from === to) return extent;
  const f = transform(from, to);
  const limit = to.getCode() === 'EPSG:3857' ? 20037508.342789244 : Infinity;
  const out: Box = [Infinity, Infinity, -Infinity, -Infinity];
  // inside too: a map of the pole has its northernmost point there
  const n = 16;
  for (let i = 0; i <= n; i++) {
    for (let j = 0; j <= n; j++) {
      const p = f([extent[0] + ((extent[2] - extent[0]) * i) / n, extent[1] + ((extent[3] - extent[1]) * j) / n]);
      if (!Number.isFinite(p[0]) || !Number.isFinite(p[1])) continue;
      const [x, y] = [0, 1].map((k) => Math.min(limit, Math.max(-limit, p[k]!))) as [number, number];
      out[0] = Math.min(out[0], x);
      out[1] = Math.min(out[1], y);
      out[2] = Math.max(out[2], x);
      out[3] = Math.max(out[3], y);
    }
  }
  return out[0] <= out[2] ? out : undefined;
}

/** Where a view looks: at a place, with a number of metres to a pixel there. */
export interface Place {
  /** Longitude and latitude, or `x` and `y` in a CRS that isn't known. */
  center: [number, number];
  resolution: number;
}

/** A view, in a CRS that can change, of one or more maps. */
export class Viewport {
  view = new View({ center: [0, 0], resolution: 1 });
  crs: CrsInfo = WEB_MERCATOR;
  /** Space, in pixels, to keep free when fitting: top, right, bottom, left. */
  padding: [number, number, number, number] = [24, 24, 24, 24];
  private maps = new Set<OlMap>();
  private moved = new Set<() => void>();
  private placed = false;

  add(map: OlMap) {
    this.maps.add(map);
    map.setView(this.view);
  }

  remove(map: OlMap) {
    this.maps.delete(map);
  }

  /** Call `f` when the view has moved. */
  onMove(f: () => void): () => void {
    this.moved.add(f);
    return () => this.moved.delete(f);
  }

  get projection(): Projection {
    return projection(this.crs);
  }

  /** Whether anything has been looked at yet. */
  get isPlaced(): boolean {
    return this.placed;
  }

  get place(): Place | undefined {
    const c = this.view.getCenter();
    const r = this.view.getResolution();
    if (!this.placed || !c || !r) return undefined;
    const p = this.projection;
    if (!related(this.crs, WEB_MERCATOR)) return { center: [c[0]!, c[1]!], resolution: r * this.crs.metres_per_unit };
    const center = transform(p, LONLAT)(c) as [number, number];
    const resolution = getPointResolution(p, r, c, 'm');
    return Number.isFinite(center[0]) && Number.isFinite(center[1]) ? { center, resolution } : undefined;
  }

  /** Look at `place`; false when it isn't in this CRS. */
  go(place: Place): boolean {
    const p = this.projection;
    let c: number[] = place.center;
    let r = place.resolution / this.crs.metres_per_unit;
    if (related(this.crs, WEB_MERCATOR)) {
      c = transform(LONLAT, p)(place.center);
      r = place.resolution / getPointResolution(p, 1, c, 'm');
    }
    if (!c.every(Number.isFinite) || !Number.isFinite(r) || r <= 0) return false;
    this.view.setCenter(c);
    this.view.setResolution(r);
    this.placed = true;
    return true;
  }

  /**
   * Where a longitude and latitude are in the view's CRS; undefined when that can't be told.
   * A place has more than one longitude (190 is -170): the one within `box` is taken.
   */
  locate([lon, lat]: [number, number], box?: Box): [number, number] | undefined {
    if (!related(this.crs, WEB_MERCATOR)) return undefined;
    const to = transform(LONLAT, this.projection);
    const all = [lon, lon - 360, lon + 360].map((l) => to([l, lat]) as [number, number]).filter((p) => p.every(Number.isFinite));
    return (box && all.find((p) => containsCoordinate(box, p))) ?? all[0];
  }

  /**
   * Show `crs`, staying at the same place if it is over `extent` (which is in `data`'s CRS)
   * and fitting that if it isn't.
   */
  setCrs(crs: CrsInfo, extent: Box | null, data: CrsInfo) {
    const box = (extent && extentIn(extent, projection(data), projection(crs))) ?? undefined;
    const before = this.place;
    if (crs.code !== this.crs.code || !this.placed) {
      this.crs = crs;
      const p = projection(crs);
      const old = this.view;
      const size = box ? Math.max(box[2] - box[0], box[3] - box[1]) || 1 : 1;
      const web = crs.epsg === 3857;
      this.view = new View({
        projection: p,
        center: box ? getCenter(box) : [0, 0],
        resolution: size / 512,
        enableRotation: false,
        minResolution: web ? 0.02 : size / 2 ** 30,
        // far enough out to see what's around the data, but not past the world
        maxResolution: Math.max(size / 32, web ? 156543 : Math.min(40_000_000 / crs.metres_per_unit / 256, (size / 256) * 64)),
        multiWorld: true,
      });
      this.view.on('change', () => this.moved.forEach((f) => f()));
      for (const m of this.maps) m.setView(this.view);
      old.dispose();
      if (before && this.go(before) && (!box || this.sees(box))) return;
    } else if (!box || this.sees(box)) {
      return;
    }
    if (box) this.fitTo(box);
  }

  private sees(box: Box): boolean {
    const size = this.size();
    const at = this.view.calculateExtent(size);
    if (!intersects(at, box)) return false;
    // from far away the data would be a dot
    const r = this.view.getResolution()!;
    return containsCoordinate(at, getCenter(box)) ? Math.max(box[2] - box[0], box[3] - box[1]) / r > 32 : true;
  }

  private size(): [number, number] {
    for (const m of this.maps) {
      const s = m.getSize();
      if (s && s[0]! > 0) return s as [number, number];
    }
    return [1024, 768];
  }

  /** Move just enough for `at`, a coordinate of the view, to be on the map. */
  reveal(at: number[]) {
    const c = this.view.getCenter();
    const r = this.view.getResolution();
    if (!c || !r) return;
    const margin = 32;
    const [w, h] = this.size();
    const to = [w, h].map((n, i) => {
      const room = Math.max(0, n / 2 - margin) * r;
      return Math.min(at[i]! + room, Math.max(at[i]! - room, c[i]!));
    });
    if (to[0] !== c[0] || to[1] !== c[1]) this.view.animate({ center: to, duration: 200 });
  }

  /** Show all of `extent`, which is in `crs`. */
  fit(extent: Box, crs: CrsInfo, duration = 250) {
    const box = extentIn(extent, projection(crs), this.projection);
    if (box) this.fitTo(box, duration);
  }

  private fitTo(box: Box, duration = 0) {
    const size = this.size();
    const [t, r, b, l] = this.padding;
    // a small map keeps some of itself
    const padding = l + r < size[0] * 0.7 && t + b < size[1] * 0.7 ? this.padding : [8, 8, 8, 8];
    this.view.fit(box, { size, padding, duration });
    this.placed = true;
  }
}
