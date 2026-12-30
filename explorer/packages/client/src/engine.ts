// One open source, whose calls take turns between rounds of requests.

import { edges, Shapes, triangulate, type Rings } from './mesh.js';
import { Replay } from './replay.js';
import type { Box, LocalFile, LogEntry, Values } from './types.js';
import { crs, Gulfo, styles } from './wasm/gulfo_wasm.js';

export interface Calls {
  open: { url: string; grids: string[]; direct: boolean; files: LocalFile[] };
  datasets: object;
  state: { request: unknown };
  read: { read: unknown; level: number; ranges: number[]; exact: boolean };
  isExact: { read: unknown; level: number };
  grid: { dataset: string; array: string };
  mesh: { dataset: string; array: string; level: number; crs?: string; key: string };
  edges: { key: string };
  cellAt: { key: string; x: number; y: number };
  rings: { key: string; cell: number };
  within: { key: string; box: Box; max: number };
  release: { key: string };
  ids: { dataset: string; array: string; level: number };
  attributes: { dataset: string; array: string; level: number; cells?: number[]; columns?: string[] };
  percentiles: { read: unknown; low: number; high: number };
  series: { read: unknown; dimension: string; at: number[] };
  about: { dataset: string; array: string };
  storage: { read: unknown };
  chunks: { read: unknown; level: number };
  styles: { attrs: unknown };
  crs: { text: string };
}

/** The result, and what of it to move instead of copying. */
export type Answer = { value: unknown; move?: Transferable[] };
export type Handlers = { [K in keyof Calls]: (a: Calls[K], signal: AbortSignal) => Promise<Answer> | Answer };

const json = JSON.stringify;
const parsed = async (s: Promise<string>): Promise<Answer> => ({ value: JSON.parse(await s) });
const moved = (v: Values): Answer => ({ value: v, move: [v.buffer as ArrayBuffer] });

/** The calls on a source; `load` gets the WebAssembly ready. */
export function engine(load: () => Promise<unknown>, log?: (e: LogEntry) => void, send?: typeof fetch): Handlers {
  const replay = new Replay(log, send);
  let source: Gulfo | undefined;
  /** The polygons of meshes in use, by the key their user gave. */
  const shapes = new Map<string, { rings: Rings; find: Shapes }>();

  function open(): Gulfo {
    if (!source) throw new Error('no source is open');
    return source;
  }
  function shape(key: string) {
    const s = shapes.get(key);
    if (!s) throw new Error('the mesh was released');
    return s;
  }

  return {
    async open({ url, grids, direct, files }, signal) {
      replay.addFiles(files);
      await load();
      source = await replay.run(() => new Gulfo(url, grids, direct, replay.host), signal);
      return { value: JSON.parse(source.info()) };
    },
    datasets: (_, signal) => parsed(replay.run(() => open().datasets(), signal)),
    state: ({ request }, signal) => parsed(replay.run(() => open().state(json(request)), signal)),
    read: async ({ read, level, ranges, exact }, signal) => {
      const [r, w] = [json(read), Uint32Array.from(ranges)];
      return moved((await replay.run(() => open().read(r, level, w, exact), signal)) as Values);
    },
    isExact: async ({ read, level }, signal) => ({ value: await replay.run(() => open().isExact(json(read), level), signal) }),
    grid: ({ dataset, array }, signal) => parsed(replay.run(() => open().grid(dataset, array), signal)),
    async mesh({ dataset, array, level, crs, key }, signal) {
      const rings = (await replay.run(() => open().cells(dataset, array, level, crs), signal)) as Rings;
      const m = triangulate(rings);
      shapes.set(key, { rings, find: new Shapes(rings) });
      // the points stay here too, to find cells with
      const xy = rings.xy.slice();
      return { value: { ...m, xy }, move: [xy.buffer, m.cell.buffer as ArrayBuffer, m.triangles.buffer as ArrayBuffer] };
    },
    edges: ({ key }) => moved(edges(shape(key).rings)),
    cellAt: ({ key, x, y }) => ({ value: shape(key).find.at(x, y) }),
    rings: ({ key, cell }) => ({ value: shape(key).find.rings(cell) }),
    within: ({ key, box, max }) => ({ value: shape(key).find.within(box, max) }),
    release: ({ key }) => ({ value: shapes.delete(key) }),
    ids: async ({ dataset, array, level }, signal) =>
      moved((await replay.run(() => open().ids(dataset, array, level), signal)) as BigInt64Array),
    attributes: ({ dataset, array, level, cells, columns }, signal) =>
      parsed(replay.run(() => open().attributes(dataset, array, level, cells && Uint32Array.from(cells), columns), signal)),
    percentiles: async ({ read, low, high }, signal) => {
      const p = await replay.run(() => open().percentiles(json(read), low, high), signal);
      return { value: p ? Array.from(p) : null };
    },
    async series({ read, dimension, at }, signal) {
      const [info, data] = await replay.run(() => open().series(json(read), dimension, Uint32Array.from(at)), signal);
      return { value: { ...JSON.parse(info as string), data } };
    },
    about: ({ dataset, array }, signal) => parsed(replay.run(() => open().about(dataset, array), signal)),
    storage: ({ read }, signal) => parsed(replay.run(() => open().storage(json(read)), signal)),
    chunks: ({ read, level }, signal) => parsed(replay.run(() => open().chunks(json(read), level), signal)),
    styles: ({ attrs }) => ({ value: JSON.parse(styles(json(attrs))) }),
    crs: ({ text }) => ({ value: JSON.parse(crs(text)) }),
  };
}
