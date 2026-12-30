// A map of one array at a time. What is asked for is loaded out of sight and shown once it is
// complete, so that going from day to day doesn't flicker.

import { isMissing, type Attribution, type Box, type Chunk, type GridDetail, type GridMesh, type Scalar, type Source, type State, type Style, type Values } from '@gulfo/client';
import Feature from 'ol/Feature.js';
import type { MapBrowserEvent } from 'ol';
import { defaults as controls } from 'ol/control/defaults.js';
import ScaleLine from 'ol/control/ScaleLine.js';
import Point from 'ol/geom/Point.js';
import Polygon from 'ol/geom/Polygon.js';
import type BaseLayer from 'ol/layer/Base.js';
import VectorLayer from 'ol/layer/Vector.js';
import OlMap from 'ol/Map.js';
import { unByKey } from 'ol/Observable.js';
import VectorSource from 'ol/source/Vector.js';
import Circle from 'ol/style/Circle.js';
import Fill from 'ol/style/Fill.js';
import Stroke from 'ol/style/Stroke.js';
import OlStyle from 'ol/style/Style.js';
import Text from 'ol/style/Text.js';

import { basemapLayer, overlayLayer, type Basemap, type Overlay } from './basemap.js';
import { chunkLines, inspectLayer, labels, lineFeature, pixelLines } from './inspect.js';
import { needs, Painter } from './painter.js';
import { CellLayer } from './polygons.js';
import { extentIn, projection, related, transform, Viewport, WEB_MERCATOR } from './projection.js';
import { RasterDrawing, TileCache, undrawable } from './raster.js';

const escaped = (s: string) => s.replace(/[&<>"']/g, (c) => `&#${c.charCodeAt(0)};`);

/** A credit as HTML, which OpenLayers takes. The text and address come from the data, which nobody has checked. */
const credit = ({ text, url }: Attribution) =>
  url && /^https?:\/\//i.test(url) ? `<a href="${escaped(url)}" target="_blank" rel="noreferrer">${escaped(text)}</a>` : escaped(text);

/** What to draw: a state of a source, and its grid. `style` takes the place of the state's own. */
export interface Subject {
  state: State;
  grid: GridDetail;
  style?: Style;
}

/** The pixel or cell at a place. */
export interface Hit {
  /** The row and column at full resolution, or the cell at `level`. */
  at: number[];
  /** The overview level that `value` is of. */
  level: number;
  /** As stored. Undefined when it hasn't been read, null when it's missing. */
  value?: number | bigint | null;
  id?: bigint;
  /** What the grid says of the cell, such as its name. */
  attributes?: Record<string, Scalar>;
}

/** A shape of an overlay. */
export interface Shape {
  overlay: Overlay;
  properties: Record<string, unknown>;
}

/** A place to mark, and the pixel or cell there. */
export interface Mark {
  /** In the view's CRS. */
  at: [number, number];
  hit?: Hit;
  color?: string;
  /** A character or two, to tell marks apart by. */
  text?: string;
}

export interface PointerInfo {
  /** In the view's CRS, and on the screen. */
  coordinate: [number, number];
  pixel: [number, number];
  /** Longitude and latitude, when the CRS is known. */
  lonlat?: [number, number];
  hit?: Hit;
  /** The shapes there of overlays that have `hover`, the topmost first. */
  shapes: Shape[];
}

/** Something loaded and ready to `swap` in. */
export interface Drawing {
  subject: Subject;
  painter: Painter;
  /** The overview level drawn, of a grid of polygons. */
  level?: number;
}

interface CellDrawing extends Drawing {
  kind: 'cells';
  mesh: GridMesh;
  level: number;
  values: Values;
}
interface PixelDrawing extends Drawing {
  kind: 'pixels';
  raster: RasterDrawing;
}
type Any = CellDrawing | PixelDrawing;

/** More cells than this at once aren't drawn; a coarser level is. */
const MOST_CELLS = 2_000_000;
const FEW_CELLS = 150_000;

export interface MapEvents {
  hover: PointerInfo | undefined;
  click: PointerInfo;
  /** Whether anything is loading. */
  busy: boolean;
  error: unknown;
  /** Whether the data is too fine to draw at the scale of the view. */
  far: boolean;
  /** Another drawing is on the map, or another level of the one there was: pixels and cells may differ. */
  shown: Drawing;
}

export class GulfoMap {
  readonly ol: OlMap;
  readonly viewport: Viewport;
  private source: Source | undefined;
  private base: { layer: BaseLayer; of: Basemap; crs: string } | undefined;
  private over: { layer: BaseLayer; of: Overlay; crs: string }[] = [];
  private cells: CellLayer | undefined;
  private marks = new VectorLayer({ source: new VectorSource(), zIndex: 30 });
  private grid = inspectLayer();
  private current: Any | undefined;
  private cache = new TileCache();
  /** Meshes in use or used lately, the latest last. */
  private meshes = new Map<string, { mesh: Promise<GridMesh>; ids?: Promise<BigInt64Array>; cell?: number; attributes?: Promise<Record<string, Scalar[]>> }>();
  private inUse = new Map<string, number>();
  private waiting = new Set<PixelDrawing>();
  private opacity = 1;
  private credits: Attribution[] = [];
  private chosen: Mark[] = [];
  private marking = 0;
  private inspecting = false;
  private chunksOf: { key: string; chunks: Promise<Chunk[] | null> } | undefined;
  private listeners: { [K in keyof MapEvents]?: Set<(e: MapEvents[K]) => void> } = {};
  private pending = 0;
  private was = { busy: false, far: false };
  private stops: (() => void)[] = [];
  private latest = 0;

  constructor(target: HTMLElement, { viewport = new Viewport(), scale = true }: { viewport?: Viewport; scale?: boolean } = {}) {
    this.viewport = viewport;
    this.ol = new OlMap({
      target,
      layers: [this.grid, this.marks],
      controls: controls({ zoom: false, rotate: false, attributionOptions: { collapsible: false } }).extend(scale ? [new ScaleLine()] : []),
      maxTilesLoading: 32,
    });
    viewport.add(this.ol);
    this.marks.setStyle((f) => markStyle(f.get('mark') as Mark, f.getGeometry()!.getType() === 'Point'));
    let last = 0;
    const at = async (e: MapBrowserEvent, name: 'hover' | 'click') => {
      const n = ++last;
      const p = await this.describe(e.coordinate as [number, number], e.pixel as [number, number]);
      if (name === 'click' || n === last) this.emit(name, p as PointerInfo);
    };
    const leave = () => {
      last++;
      this.emit('hover', undefined);
    };
    const keys = [
      this.ol.on('pointermove', (e) => {
        if (!e.dragging) void at(e, 'hover');
      }),
      this.ol.on('singleclick', (e) => void at(e, 'click')),
      this.ol.on('moveend', () => this.settled()),
      // what was under the pointer isn't any more
      this.ol.on('change:size', leave),
      this.ol.on('postrender', () => this.tell()),
      this.ol.on('loadend', () => this.tell()),
    ];
    this.ol.getViewport()!.addEventListener('pointerleave', leave);
    this.stops.push(() => unByKey(keys));
  }

  on<K extends keyof MapEvents>(name: K, f: (e: MapEvents[K]) => void): () => void {
    const set = ((this.listeners[name] as Set<typeof f> | undefined) ??= new Set() as never) as Set<typeof f>;
    set.add(f);
    return () => set.delete(f);
  }

  private emit<K extends keyof MapEvents>(name: K, e: MapEvents[K]) {
    for (const f of (this.listeners[name] ?? []) as Set<(e: MapEvents[K]) => void>) f(e);
  }

  /** Whether all of a drawing's pixels in view are on screen. */
  private drawn(d: PixelDrawing): boolean {
    return d.raster.done(this.viewport.view.calculateExtent(this.ol.getSize()));
  }

  /** Tell of loading that started or ended. */
  private tell() {
    const busy = this.pending > 0 || this.waiting.size > 0 || (this.current?.kind === 'pixels' && !this.drawn(this.current));
    if (busy !== this.was.busy) this.emit('busy', (this.was.busy = busy));
    const limit = this.current?.kind === 'pixels' ? this.current.raster.layer.getMaxResolution() : Infinity;
    const far = (this.viewport.view.getResolution() ?? 0) > limit;
    if (far !== this.was.far) this.emit('far', (this.was.far = far));
  }

  private async working<T>(p: Promise<T>): Promise<T> {
    this.pending++;
    this.tell();
    try {
      return await p;
    } finally {
      this.pending--;
      this.tell();
    }
  }

  /** Draw data of `source` from now on. */
  setSource(source: Source | undefined) {
    if (source === this.source) return;
    this.clear();
    this.source = source;
  }

  /** Show no data. */
  clear() {
    this.latest++;
    if (this.current) this.remove(this.current);
    this.current = undefined;
    for (const d of this.waiting) this.remove(d);
    this.waiting.clear();
    this.cells?.show(undefined);
    for (const k of [...this.meshes.keys()]) this.forget(k);
    this.inUse.clear();
    this.cache.clear();
    this.chunksOf = undefined;
    this.select([]);
    this.grid.getSource()!.clear();
    this.credit();
    this.tell();
  }

  /** Show a basemap, or none, beneath the data. None shows in a CRS that isn't known. */
  setBasemap(b: Basemap | undefined) {
    const { projection, crs } = this.viewport;
    const shown = b && related(crs, WEB_MERCATOR) ? b : undefined;
    if (shown ? this.base?.crs === crs.code && alike(this.base.of, shown) : !this.base) return;
    if (this.base) this.drop(this.base.layer);
    this.base = undefined;
    // the data is worth showing without it, so this is no error of the map's
    const layer = shown && attempt(() => basemapLayer(shown, projection, notShown('basemap')), 'basemap');
    if (!layer) return;
    this.base = { layer, of: shown, crs: crs.code };
    this.ol.getLayers().insertAt(0, layer);
  }

  /** Show layers over the data, the last on top. As with basemaps, none shows in a CRS that isn't known. */
  setOverlays(overlays: Overlay[]) {
    const { projection, crs } = this.viewport;
    const shown = related(crs, WEB_MERCATOR) ? overlays : [];
    const left = [...this.over];
    this.over = shown.flatMap((of) => {
      const k = left.findIndex((o) => o.crs === crs.code && alike(o.of, of));
      if (k >= 0) return left.splice(k, 1);
      const layer = attempt(() => overlayLayer(of, projection, notShown('overlay')), 'overlay');
      if (!layer) return [];
      this.ol.addLayer(layer);
      return [{ layer, of, crs: crs.code }];
    });
    for (const o of left) this.drop(o.layer);
    // between the lines of the grid and the marks
    this.over.forEach((o, k) => o.layer.setZIndex(21 + k / 1000));
  }

  /** Credit others besides the data shown, which is credited anyway: that of a map beneath this one, say. */
  setAttribution(credits: Attribution[]) {
    this.credits = credits;
    this.credit();
  }

  private credit() {
    const shown = this.current?.subject.state.array?.attribution ?? [];
    // the layer of the marks is always there
    this.marks.getSource()!.setAttributions([...new Set([...this.credits, ...shown].map(credit))]);
  }

  private drop(layer: BaseLayer) {
    this.ol.removeLayer(layer);
    layer.dispose();
  }

  setOpacity(opacity: number) {
    this.opacity = opacity;
    if (this.current?.kind === 'pixels') this.current.raster.layer.setOpacity(opacity);
    this.cells?.setOpacity(opacity);
  }

  /** The painter for a style, with the range of the data if it takes that. */
  private async painter(subject: Subject, signal?: AbortSignal): Promise<Painter> {
    const style = subject.style ?? subject.state.style ?? { kind: 'stretch' };
    const p = needs(style);
    return new Painter(style, p && (await this.source!.percentiles(subject.state.read!, p[0], p[1], signal)));
  }

  /** The level of a grid of polygons to draw at the view's scale. */
  private levelFor(grid: GridDetail): number {
    const cells = grid.cells ?? [];
    if (!cells.length || cells[0]! <= FEW_CELLS) return 0;
    const metres = this.viewport.place?.resolution ?? (this.viewport.view.getResolution() ?? 0) * this.viewport.crs.metres_per_unit;
    const units = (metres / grid.crs.metres_per_unit) * 2;
    let level = 0;
    // cells about two pixels wide are as fine as can be told apart
    while (level + 1 < cells.length && (cells[level]! > MOST_CELLS || grid.sizes[level + 1]! <= units)) level++;
    return level;
  }

  private meshKey(s: Subject, level: number) {
    return `${s.state.array!.grid.fingerprint} ${level} ${this.viewport.crs.code}`;
  }

  /** Load what the view needs of `subject`. `swap` shows it; `discard` it otherwise. */
  async prepare(subject: Subject, signal?: AbortSignal): Promise<Drawing> {
    const d = await this.start(subject, signal);
    if (d.kind === 'pixels') await this.complete(d, signal);
    return d;
  }

  private start(subject: Subject, signal?: AbortSignal): Promise<Any> {
    return this.working(this.begin(subject, signal));
  }

  private async begin(subject: Subject, signal?: AbortSignal): Promise<Any> {
    const { source } = this;
    const { read, array } = subject.state;
    if (!source || !read || !array) throw new Error('there is nothing to draw');
    if (!related(subject.grid.crs, this.viewport.crs)) throw new Error(`${subject.grid.crs.code} can't be shown in ${this.viewport.crs.code}`);
    if (array.grid.type === 'regular') {
      const why = undrawable(array.grid);
      if (why) throw new Error(why);
      const painter = await this.painter(subject, signal);
      const raster = new RasterDrawing(source, read, array.grid, subject.grid.crs, this.viewport.projection, array.levels, array.fill_value, painter, this.cache, (e) => this.emit('error', e));
      return { kind: 'pixels', subject, painter, raster };
    }
    const level = this.levelFor(subject.grid);
    const key = this.meshKey(subject, level);
    this.inUse.set(key, (this.inUse.get(key) ?? 0) + 1);
    try {
      const [painter, mesh, values] = await Promise.all([
        this.painter(subject, signal),
        this.mesh(key, subject, level, signal),
        source.read(read, { level, ranges: [0, subject.grid.cells![level]!], signal }),
      ]);
      signal?.throwIfAborted();
      return { kind: 'cells', subject, painter, mesh, level, values };
    } catch (e) {
      this.free(key);
      throw e;
    }
  }

  private async mesh(key: string, s: Subject, level: number, signal?: AbortSignal): Promise<GridMesh> {
    let m = this.meshes.get(key);
    if (!m) {
      const crs = s.grid.crs.code === this.viewport.crs.code ? undefined : this.viewport.crs.code;
      m = { mesh: this.source!.mesh(s.state.read!.dataset, s.state.read!.array, { level, crs, signal }) };
      const mine = m;
      m.mesh.catch(() => this.meshes.get(key) === mine && this.meshes.delete(key));
    }
    this.meshes.delete(key);
    this.meshes.set(key, m);
    let mesh: GridMesh;
    try {
      mesh = await m.mesh;
    } catch (e) {
      // the one who asked first may have given up; this one hasn't
      if (signal && !signal.aborted && (e as Error)?.name === 'AbortError') return this.mesh(key, s, level, signal);
      throw e;
    }
    if (!this.cells) {
      this.cells = new CellLayer(() => this.restore());
      this.cells.setZIndex(10);
      this.cells.setOpacity(this.opacity);
      this.ol.addLayer(this.cells);
    }
    this.cells.upload(mesh);
    return mesh;
  }

  private free(key: string) {
    const n = (this.inUse.get(key) ?? 0) - 1;
    if (n > 0) this.inUse.set(key, n);
    else this.inUse.delete(key);
    // keep the last one that isn't used, as people go back and forth
    const spare = [...this.meshes.keys()].filter((k) => !this.inUse.has(k));
    for (const k of spare.slice(0, -1)) this.forget(k);
  }

  private forget(key: string) {
    const m = this.meshes.get(key);
    this.meshes.delete(key);
    m?.mesh.then(
      (mesh) => {
        this.cells?.forget(mesh);
        mesh.release();
      },
      () => {},
    );
  }

  /** The browser emptied the GPU's memory: load everything again. */
  private restore() {
    const s = this.current?.subject;
    this.meshes.clear();
    this.inUse.clear();
    this.current = undefined;
    if (s) this.show(s).catch((e) => this.emit('error', e));
  }

  /** Wait until all that's in view is drawn, out of sight. */
  private complete(d: PixelDrawing, signal?: AbortSignal): Promise<void> {
    const { layer } = d.raster;
    layer.setZIndex(9);
    this.waiting.add(d);
    this.ol.addLayer(layer);
    this.tell();
    return new Promise((yes, no) => {
      const over = () => {
        unByKey(key);
        signal?.removeEventListener('abort', stop);
        this.waiting.delete(d);
        this.tell();
      };
      const stop = () => {
        over();
        this.remove(d);
        no(signal!.reason);
      };
      const key = this.ol.on('postrender', () => {
        if (!this.waiting.has(d)) return over(), no(new DOMException('the map was cleared', 'AbortError'));
        const limit = (this.viewport.view.getResolution() ?? 0) > layer.getMaxResolution();
        if (this.drawn(d) || limit) over(), yes();
      });
      if (signal?.aborted) return stop();
      signal?.addEventListener('abort', stop);
      this.ol.render();
    });
  }

  /** Show a drawing in place of the one there is. */
  swap(drawing: Drawing) {
    const d = drawing as Any;
    const old = this.current;
    this.current = d;
    if (d.kind === 'pixels') {
      if (!this.ol.getAllLayers().includes(d.raster.layer)) this.ol.addLayer(d.raster.layer);
      d.raster.layer.setZIndex(10);
      d.raster.layer.setOpacity(this.opacity);
      this.cells?.show(undefined);
    } else {
      this.cells!.show(d.mesh, d.painter.paint(d.values, d.subject.state.array!.fill_value));
    }
    if (old && old !== d) this.remove(old);
    this.credit();
    this.settled();
    this.tell();
    this.emit('shown', d);
  }

  discard(drawing: Drawing) {
    if (drawing !== this.current) this.remove(drawing as Any);
  }

  private remove(d: Any) {
    if (d.kind === 'pixels') {
      this.ol.removeLayer(d.raster.layer);
      d.raster.dispose();
    } else {
      this.free(this.meshKeyOf(d));
    }
  }

  private meshKeyOf(d: CellDrawing): string {
    // by the mesh, as the view's CRS may have changed since
    const start = `${d.subject.state.array!.grid.fingerprint} ${d.level} `;
    for (const k of this.inUse.keys()) if (k.startsWith(start) && !k.endsWith(` ${this.viewport.crs.code}`)) return k;
    return start + this.viewport.crs.code;
  }

  /**
   * Show `subject`. What's shown now stays until all of it is there if it's of the same array;
   * another array comes in piece by piece. The latest call wins: earlier ones end undone.
   */
  async show(subject: Subject, signal?: AbortSignal): Promise<Drawing | undefined> {
    const n = ++this.latest;
    const now = this.current?.subject.state;
    const same = now?.read?.dataset === subject.state.read?.dataset && now?.read?.array === subject.state.read?.array;
    const d = same ? await this.prepare(subject, signal) : await this.start(subject, signal);
    if (n !== this.latest) {
      this.discard(d);
      return undefined;
    }
    this.swap(d);
    return d;
  }

  private styling: { style: Style; done: Promise<void> } | undefined;

  /** Draw what's shown in another style. Calls that come faster than the map draws are merged. */
  restyle(style: Style): Promise<void> {
    if (this.styling) {
      this.styling.style = style;
      return this.styling.done;
    }
    const s = { style, done: Promise.resolve() };
    this.styling = s;
    s.done = (async () => {
      try {
        for (;;) {
          const now = s.style;
          const d = this.current;
          if (!d) return;
          const subject = { ...d.subject, style: now };
          const painter = await this.painter(subject);
          if (d.kind === 'cells') {
            if (d === this.current) {
              Object.assign(d, { subject, painter });
              this.cells!.show(d.mesh, painter.paint(d.values, subject.state.array!.fill_value));
            }
          } else {
            const next: PixelDrawing = { kind: 'pixels', subject, painter, raster: d.raster.restyled(painter) };
            await this.complete(next);
            if (d === this.current) this.swap(next);
            else this.remove(next);
          }
          if (s.style === now) return;
        }
      } finally {
        this.styling = undefined;
      }
    })();
    return s.done;
  }

  /** What is drawn. */
  get drawing(): Drawing | undefined {
    return this.current;
  }

  /** The overview level on screen. */
  get level(): number {
    if (this.current?.kind === 'cells') return this.current.level;
    return this.current ? this.current.raster.level(this.gridResolution(this.current.subject)) : 0;
  }

  /** The view's scale in units of the grid's CRS. */
  private gridResolution(s: Subject): number {
    const r = this.viewport.view.getResolution() ?? 1;
    if (s.grid.crs.code === this.viewport.crs.code) return r;
    return (this.viewport.place?.resolution ?? r) / s.grid.crs.metres_per_unit;
  }

  /** The pixel or cell at a place in the view's CRS. */
  async hit(at: [number, number]): Promise<Hit | undefined> {
    const d = this.current;
    if (!d) return undefined;
    const fill = d.subject.state.array!.fill_value;
    const value = (v: number | bigint | undefined) => (v === undefined ? undefined : isMissing(v, fill) ? null : v);
    if (d.kind === 'pixels') {
      const h = d.raster.hit(at, this.viewport.projection, this.gridResolution(d.subject));
      return h && { ...h, value: value(h.value as number | bigint | undefined) };
    }
    const cell = await d.mesh.cellAt(at[0], at[1]).catch(() => -1);
    if (cell < 0) return undefined;
    return { at: [cell], level: d.level, value: value(d.values[cell]), ...(await this.cell(d, cell)) };
  }

  /** What a cell is called. */
  private async cell(d: CellDrawing, cell: number): Promise<Pick<Hit, 'id' | 'attributes'>> {
    const [ids, lists] = await Promise.all([this.ids(d), this.attributes(d, cell)].map((p) => p.catch(() => undefined))) as [BigInt64Array?, Record<string, Scalar[]>?];
    const attributes = lists && Object.fromEntries(Object.entries(lists).map(([k, v]) => [k, v[0]!]));
    return { id: ids?.[cell], attributes: attributes && Object.keys(attributes).length ? attributes : undefined };
  }

  private async attributes(d: CellDrawing, cell: number) {
    const m = this.meshes.get(this.meshKeyOf(d));
    // cells of an overview have none
    if (!m || !this.source || d.level > 0) return undefined;
    // a pointer mostly moves within a cell
    if (m.cell !== cell) {
      const { dataset, array } = d.subject.state.read!;
      m.cell = cell;
      m.attributes = this.source.attributes(dataset, array, { cells: [cell] });
    }
    return m.attributes;
  }

  private async ids(d: CellDrawing): Promise<BigInt64Array | undefined> {
    const m = this.meshes.get(this.meshKeyOf(d));
    if (!m || !this.source) return undefined;
    const { dataset, array } = d.subject.state.read!;
    return (m.ids ??= this.source.ids(dataset, array, d.level));
  }

  private async describe(coordinate: [number, number], pixel: [number, number]): Promise<PointerInfo> {
    const lonlat = this.lonlat(coordinate);
    return { coordinate, pixel, lonlat, shapes: this.shapesAt(coordinate, pixel), hit: await this.hit(coordinate) };
  }

  private shapesAt(coordinate: [number, number], pixel: [number, number]): Shape[] {
    return this.over
      .filter(({ of }) => of.hover?.length)
      .reverse()
      .flatMap(({ of, layer }) => {
        // lines and points take some aim; a polygon counts though only its outline is drawn
        const near = this.ol.getFeaturesAtPixel(pixel, { layerFilter: (l) => l === layer, hitTolerance: 4 });
        const source = layer instanceof VectorLayer ? layer.getSource() : undefined;
        const around = source instanceof VectorSource ? source.getFeaturesAtCoordinate(coordinate) : [];
        return [...new Set([...near, ...around])].map((f) => {
          const { [f instanceof Feature ? f.getGeometryName() : 'geometry']: _, ...properties } = f.getProperties();
          return { overlay: of, properties };
        });
      });
  }

  lonlat(at: [number, number]): [number, number] | undefined {
    if (!related(this.viewport.crs, WEB_MERCATOR)) return undefined;
    const p = transform(this.viewport.projection, projection({ ...WEB_MERCATOR, code: 'EPSG:4326' }))(at);
    return p.every(Number.isFinite) ? (p as [number, number]) : undefined;
  }

  /** Mark places, and their pixels or cells, in place of those marked. */
  select(marks: Mark[]) {
    this.chosen = marks;
    void this.mark();
  }

  private async mark() {
    const n = ++this.marking;
    const d = this.current;
    const shapes = await Promise.all(this.chosen.map(async (mark) => {
      const outline = d && mark.hit ? await this.outline(d, mark.hit) : [];
      return [...outline.map((g) => new Feature({ geometry: g, mark })), new Feature({ geometry: new Point(mark.at), mark })];
    }));
    if (n !== this.marking) return;
    const source = this.marks.getSource()!;
    source.clear();
    source.addFeatures(shapes.flat());
  }

  /** The shape of a pixel or cell in the view's CRS, if it is one of those drawn. */
  private async outline(d: Any, h: Hit): Promise<Polygon[]> {
    if (d.kind === 'cells') {
      if (d.level !== h.level || h.at.length !== 1) return [];
      const polygons: [number, number][][][] = [];
      for (const r of await d.mesh.rings(h.at[0]!).catch(() => [])) {
        if (r.hole && polygons.length) polygons[polygons.length - 1]!.push(r.points);
        else polygons.push([r.points]);
      }
      return polygons.map((p) => new Polygon(p));
    }
    if (h.at.length !== 2) return [];
    const [a, , c, , e, f] = d.subject.state.array!.grid.transform!;
    const [r, k] = h.at as [number, number];
    const to = transform(projection(d.subject.grid.crs), this.viewport.projection);
    return [new Polygon([[[k, r], [k + 1, r], [k + 1, r + 1], [k, r + 1], [k, r]].map(([x, y]) => to([c + a * x!, f + e * y!]))])];
  }

  /** Show the grid: cells' edges and ids, or pixels' edges and chunks. */
  inspect(on: boolean) {
    this.inspecting = on;
    this.cells?.setOutline([0.1, 0.1, 0.1, on ? 0.55 : 0]);
    void this.drawGrid();
  }

  private async drawGrid() {
    const d = this.current;
    const layer = this.grid.getSource()!;
    if (!this.inspecting || !d || !this.source) return layer.clear();
    this.cells?.setOutline([0.1, 0.1, 0.1, 0.55]);
    const size = this.ol.getSize();
    if (!size) return;
    const box = this.viewport.view.calculateExtent(size) as Box;
    const resolution = this.viewport.view.getResolution()!;
    const crs = d.subject.grid.crs;
    const features: Feature[] = [];
    if (d.kind === 'cells') {
      if (!this.cells!.hasEdges(d.mesh)) d.mesh.edges().then((e) => this.cells?.addEdges(d.mesh, e), () => {});
      const [seen, ids] = await Promise.all([d.mesh.within(box, 400).catch(() => []), this.ids(d).catch(() => undefined)]);
      // as many labels as fit
      const width = Math.sqrt((size[0]! * size[1]!) / Math.max(1, seen.length));
      if (width > 45) features.push(...labels(seen.map((s) => ({ at: s.at, text: String(ids?.[s.cell] ?? `#${s.cell}`) }))));
    } else {
      const { grid } = d.subject.state.array!;
      const there = extentIn(box, this.viewport.projection, projection(crs));
      const level = this.level;
      if (there) {
        if ((grid.transform![0] * 2 ** level) / this.gridResolution(d.subject) >= 6) {
          features.push(lineFeature('pixels', pixelLines(grid, level, there), crs, this.viewport.crs));
        }
        const read = d.subject.state.read!;
        const key = `${JSON.stringify(read)} ${level}`;
        if (this.chunksOf?.key !== key) this.chunksOf = { key, chunks: this.source.chunks(read, level).catch(() => null) };
        const chunks = await this.chunksOf.chunks;
        if (chunks) {
          const c = chunkLines(grid, level, there, chunks);
          features.push(lineFeature('chunks', c.lines, crs, this.viewport.crs));
          const to = transform(projection(crs), this.viewport.projection);
          features.push(...labels(c.labels.map((l) => ({ ...l, at: to(l.at) as [number, number] }))));
        }
      }
    }
    if (d !== this.current || !this.inspecting || resolution !== this.viewport.view.getResolution()) return;
    layer.clear();
    layer.addFeatures(features);
  }

  /** After moving or showing something else. */
  private settled() {
    void this.mark();
    void this.drawGrid();
    const d = this.current;
    if (d?.kind === 'cells' && this.meshKey(d.subject, this.levelFor(d.subject.grid)) !== this.meshKeyOf(d)) {
      this.show(d.subject).catch((e) => (e as Error).name === 'AbortError' || this.emit('error', e));
    }
  }

  /** The map as a picture, with the credits of what it shows. */
  async image(): Promise<Blob> {
    this.ol.renderSync();
    const [w, h] = this.ol.getSize()!;
    const ratio = globalThis.devicePixelRatio || 1;
    const out = document.createElement('canvas');
    out.width = Math.round(w! * ratio);
    out.height = Math.round(h! * ratio);
    const ctx = out.getContext('2d')!;
    ctx.fillStyle = '#fff';
    ctx.fillRect(0, 0, out.width, out.height);
    for (const c of this.ol.getViewport()!.querySelectorAll<HTMLCanvasElement>('.ol-layers canvas')) {
      if (!c.width) continue;
      ctx.globalAlpha = Number(c.style.opacity || c.parentElement?.style.opacity || 1);
      const m = /^matrix\(([^)]*)\)$/.exec(c.style.transform);
      const t: number[] = m ? m[1]!.split(',').map(Number) : [parseFloat(c.style.width) / c.width, 0, 0, parseFloat(c.style.height) / c.height, 0, 0];
      const behind = c.parentElement?.style.backgroundColor;
      if (behind) {
        ctx.setTransform(1, 0, 0, 1, 0, 0);
        ctx.fillStyle = behind;
        ctx.fillRect(0, 0, out.width, out.height);
      }
      ctx.setTransform(...(t.map((x) => x * ratio) as [number, number, number, number, number, number]));
      ctx.drawImage(c, 0, 0);
    }
    const lines = [...this.ol.getViewport()!.querySelectorAll('.ol-attribution li')].map((x) => x.textContent!.trim());
    const credit = lines.filter(Boolean).join(' | ');
    if (credit) {
      ctx.setTransform(ratio, 0, 0, ratio, 0, 0);
      ctx.globalAlpha = 1;
      ctx.font = `11px ${getComputedStyle(this.ol.getViewport()!).fontFamily}`;
      const wide = Math.min(w!, ctx.measureText(credit).width + 12);
      ctx.fillStyle = 'rgba(255, 255, 255, 0.8)';
      ctx.fillRect(w! - wide, h! - 18, wide, 18);
      ctx.fillStyle = '#333';
      ctx.fillText(credit, w! - wide + 6, h! - 5, wide - 12);
    }
    return new Promise((yes, no) => out.toBlob((b) => (b ? yes(b) : no(new Error('the picture could not be made')))));
  }

  dispose() {
    this.clear();
    for (const f of this.stops) f();
    this.viewport.remove(this.ol);
    this.cells?.dispose();
    this.ol.setTarget(undefined);
    this.ol.dispose();
  }
}

/** Whether two descriptions are of the same layer. */
function alike(a: object, b: object): boolean {
  const [x, y] = [Object.entries(a), b as Record<string, unknown>];
  return a === b || (x.length === Object.keys(b).length && x.every(([k, v]) => v === y[k]));
}

const notShown = (what: string) => (e: unknown) => console.warn(`The ${what} can't be shown.`, e);

function attempt<T>(make: () => T, what: string): T | undefined {
  try {
    return make();
  } catch (e) {
    notShown(what)(e);
    return undefined;
  }
}

function markStyle({ color = '#111', text }: Mark, point: boolean): OlStyle[] {
  if (!point) {
    return [
      new OlStyle({ stroke: new Stroke({ color: '#fff', width: 5 }), fill: new Fill({ color: 'transparent' }) }),
      new OlStyle({ stroke: new Stroke({ color, width: 2.5 }) }),
    ];
  }
  const circle = (radius: number, fill: string, stroke?: Stroke) => new Circle({ radius, fill: new Fill({ color: fill }), stroke });
  if (!text) return [new OlStyle({ image: circle(4.5, color, new Stroke({ color: '#fff', width: 2 })), zIndex: 1 })];
  return [
    new OlStyle({ image: circle(12, '#fff'), zIndex: 1 }),
    new OlStyle({
      image: circle(9.5, '#fff', new Stroke({ color, width: 3 })),
      text: new Text({ text, font: '600 11px sans-serif', offsetY: 0.5, fill: new Fill({ color: '#111' }) }),
      zIndex: 1,
    }),
  ];
}
