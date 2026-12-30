/**
 * Read Gulfo data from a web page: open the URL of a server, library, collection, analysis or
 * file, ask what there is to choose, and read values. Gulfo runs as WebAssembly in a worker.
 */

import type {
  About, Box, Chunk, CrsInfo, DatasetInfo, GridDetail, LogEntry, Mesh, NamedStyle, OpenOptions, Problem, Read, Scalar, Selection, Series, SourceInfo,
  State, Storage, Style, Values,
} from './types.js';
import type { Calls } from './engine.js';
import type { FromWorker, ToWorker } from './worker.js';

export * from './types.js';
export { chosenFiles, droppedFiles, localSource } from './local.js';
export { format, isMissing, shown, stored, toFloat32 } from './values.js';

export class GulfoError extends Error {
  override name = 'GulfoError';
  constructor(
    message: string,
    /** Set when the host of the data is the cause. */
    readonly problem?: Problem,
  ) {
    super(message);
  }
}

const EXTENSION = /(\/|gulfo-library\.json|\.gulfoc?|\.gulfo-analysis\.(yaml|json))$/;

/**
 * A URL as `open` takes it: with a scheme, relative ones resolved against the page, and a
 * `/` at the end of one that names a folder or server.
 */
export function normalizeUrl(text: string, base: string = globalThis.location?.href ?? 'http://localhost/'): string {
  let t = text.trim();
  if (/^(localhost|\d+\.\d+\.\d+\.\d+|\[[\da-f:]+\])(:\d+)?(\/|$)/i.test(t)) t = `http://${t}`;
  else if (!/^[a-z][a-z\d+.-]*:/i.test(t) && /^[\w-]+(\.[\w-]+)+(:\d+)?(\/|$)/.test(t) && !EXTENSION.test(t.split('/')[0]!)) t = `https://${t}`;
  const u = new URL(t, base);
  if (u.protocol !== 'http:' && u.protocol !== 'https:') throw new GulfoError(`${u.protocol} addresses can't be opened, only http and https`);
  u.hash = '';
  if (!EXTENSION.test(u.pathname) && !u.search) u.pathname += '/';
  return u.href;
}

interface Waiting {
  yes(v: never): void;
  no(e: unknown): void;
}

/** The shape of a cell: rings, each polygon's outside before its holes. */
export type CellRings = { hole: boolean; points: [number, number][] }[];

/** An open source. `close` it to free its memory. */
export class Source {
  /** Requests sent, newest last; the oldest are dropped. */
  readonly log: LogEntry[] = [];
  info!: SourceInfo;
  private waiting = new Map<number, Waiting>();
  private next = 0;
  private listeners = new Set<() => void>();
  private meshes = 0;
  private closed = false;

  private constructor(private worker: Worker) {
    worker.onmessage = ({ data }: MessageEvent<FromWorker>) => {
      if ('log' in data) {
        if (this.log.push(data.log) > 1000) this.log.splice(0, 200);
        for (const f of this.listeners) f();
        return;
      }
      const w = this.waiting.get(data.id);
      this.waiting.delete(data.id);
      if ('error' in data) w?.no(new GulfoError(data.error, data.problem as Problem | undefined));
      else w?.yes(data.value as never);
    };
    worker.onerror = (e) => {
      e.preventDefault();
      this.fail(new GulfoError(`Gulfo could not run in this browser: ${e.message || 'the worker failed to load'}`));
    };
  }

  /** Open the URL of a server, library, collection, analysis or file. */
  static async open(url: string, { grids = [], direct = false, files = [], signal }: OpenOptions = {}): Promise<Source> {
    const s = new Source(new Worker(new URL('./worker.js', import.meta.url), { type: 'module', name: 'gulfo' }));
    try {
      s.info = await s.call('open', { url, grids, direct, files }, signal);
      return s;
    } catch (e) {
      s.close();
      throw e;
    }
  }

  private fail(e: unknown) {
    for (const w of this.waiting.values()) w.no(e);
    this.waiting.clear();
  }

  private call<K extends keyof Calls, T>(op: K, args: Calls[K], signal?: AbortSignal): Promise<T> {
    if (signal?.aborted) return Promise.reject(signal.reason);
    if (this.closed) return Promise.reject(new DOMException('the source was closed', 'AbortError'));
    const id = this.next++;
    return new Promise<T>((yes, no) => {
      const stop = () => {
        this.waiting.delete(id);
        this.worker.postMessage({ cancel: id } satisfies ToWorker);
        no(signal!.reason);
      };
      const over = () => signal?.removeEventListener('abort', stop);
      this.waiting.set(id, {
        yes: (v) => (over(), yes(v)),
        no: (e) => (over(), no(e)),
      });
      signal?.addEventListener('abort', stop, { once: true });
      this.worker.postMessage({ id, op, args } satisfies ToWorker);
    });
  }

  /** Call `f` after each request; the function it returns stops that. */
  onRequest(f: () => void): () => void {
    this.listeners.add(f);
    return () => this.listeners.delete(f);
  }

  datasets(signal?: AbortSignal): Promise<DatasetInfo[]> {
    return this.call('datasets', {}, signal);
  }

  /** What there is to choose given `selection`, and what that shows. */
  state(selection: Selection, signal?: AbortSignal): Promise<State> {
    return this.call('state', { request: selection }, signal);
  }

  /**
   * Values at an overview `level`, over `ranges`: the start and end along each spatial
   * dimension (rows and columns, or cells), one after the other. `exact` asks for an
   * analysis's values as computed from full resolution.
   */
  read(read: Read, o: { level?: number; ranges: number[]; exact?: boolean; signal?: AbortSignal }): Promise<Values> {
    return this.call('read', { read, level: o.level ?? 0, ranges: o.ranges, exact: o.exact ?? false }, o.signal);
  }

  /** Whether `read` without `exact` gives the same values at `level` as with it. */
  isExact(read: Read, level: number, signal?: AbortSignal): Promise<boolean> {
    return this.call('isExact', { read, level }, signal);
  }

  /** The CRS, extent and cell sizes of an array's grid. */
  grid(dataset: string, array: string, signal?: AbortSignal): Promise<GridDetail> {
    return this.call('grid', { dataset, array }, signal);
  }

  /** The polygons of an array's grid, in the CRS `crs` (the grid's own without one). */
  async mesh(dataset: string, array: string, o: { level?: number; crs?: string; signal?: AbortSignal } = {}): Promise<GridMesh> {
    const key = String(this.meshes++);
    try {
      const m = await this.call<'mesh', Mesh>('mesh', { dataset, array, level: o.level ?? 0, crs: o.crs, key }, o.signal);
      return new GridMesh(m, {
        edges: () => this.call('edges', { key }),
        cellAt: (x, y) => this.call('cellAt', { key, x, y }),
        rings: (cell) => this.call('rings', { key, cell }),
        within: (box, max) => this.call('within', { key, box, max }),
        release: () => void this.call('release', { key }).catch(() => {}),
      });
    } catch (e) {
      // it may have been made before the call was cancelled
      this.call('release', { key }).catch(() => {});
      throw e;
    }
  }

  /** The ids of the cells of a grid of polygons. */
  ids(dataset: string, array: string, level = 0, signal?: AbortSignal): Promise<BigInt64Array> {
    return this.call('ids', { dataset, array, level }, signal);
  }

  /**
   * What the grid says of its cells, such as their names: a list for each attribute, with a value
   * for each of `cells`, or for all of them. Without `columns`, all the attributes there are.
   */
  attributes(
    dataset: string,
    array: string,
    o: { cells?: number[]; columns?: string[]; level?: number; signal?: AbortSignal } = {},
  ): Promise<Record<string, Scalar[]>> {
    return this.call('attributes', { dataset, array, level: o.level ?? 0, cells: o.cells, columns: o.columns }, o.signal);
  }

  /** The values at two percentiles of a map, or null when it has none. */
  percentiles(read: Read, low: number, high: number, signal?: AbortSignal): Promise<[number, number] | null> {
    return this.call('percentiles', { read, low, high }, signal);
  }

  /** The exact values along a dimension at one place: a row and column, or a cell. */
  series(read: Read, dimension: string, at: number[], signal?: AbortSignal): Promise<Series> {
    return this.call('series', { read, dimension, at }, signal);
  }

  about(dataset: string, array: string, signal?: AbortSignal): Promise<About> {
    return this.call('about', { dataset, array }, signal);
  }

  /** How the file with a map stores it; null for an analysis. */
  storage(read: Read, signal?: AbortSignal): Promise<Storage | null> {
    return this.call('storage', { read }, signal);
  }

  /** The chunks that hold a map at `level`; null for an analysis. */
  chunks(read: Read, level = 0, signal?: AbortSignal): Promise<Chunk[] | null> {
    return this.call('chunks', { read, level }, signal);
  }

  /** The styles that an array's attributes offer besides its default. */
  styles(attrs: object): Promise<NamedStyle[]> {
    return this.call('styles', { attrs });
  }

  /** What is known of a CRS. */
  crs(text: string): Promise<CrsInfo> {
    return this.call('crs', { text });
  }

  close() {
    this.closed = true;
    this.fail(new DOMException('the source was closed', 'AbortError'));
    this.worker.terminate();
  }
}

/** A mesh, and what the worker knows of its cells. `release` it to free that. */
export class GridMesh implements Mesh {
  xy: Mesh['xy'];
  cell: Mesh['cell'];
  triangles: Mesh['triangles'];
  readonly origin: Mesh['origin'];
  readonly bounds: Mesh['bounds'];
  readonly cells: number;

  constructor(
    m: Mesh,
    private ask: {
      edges(): Promise<Uint32Array>;
      cellAt(x: number, y: number): Promise<number>;
      rings(cell: number): Promise<CellRings>;
      within(box: Box, max: number): Promise<{ cell: number; at: [number, number] }[]>;
      release(): void;
    },
  ) {
    ({ xy: this.xy, cell: this.cell, triangles: this.triangles } = m);
    ({ origin: this.origin, bounds: this.bounds, cells: this.cells } = m);
  }

  /** The cells' edges, as pairs of vertices. */
  edges(): Promise<Uint32Array> {
    return this.ask.edges();
  }

  /** The cell at a place in the mesh's CRS, or -1. */
  cellAt(x: number, y: number): Promise<number> {
    return this.ask.cellAt(x, y);
  }

  rings(cell: number): Promise<CellRings> {
    return this.ask.rings(cell);
  }

  /** Cells about `box`, with a point inside each; none when there are more than `max`. */
  within(box: Box, max: number): Promise<{ cell: number; at: [number, number] }[]> {
    return this.ask.within(box, max);
  }

  /** Forget the triangles, once the GPU has them. */
  drop() {
    this.xy = new Float32Array();
    this.cell = new Uint32Array();
    this.triangles = new Uint32Array();
  }

  release() {
    this.ask.release();
  }
}

/** A style to draw with: `Style` as resolved. */
export type { Style };
export const open = Source.open;
