// What gulfo-browse and gulfo-wasm answer with (crates/gulfo-browse/src/browser.rs,
// crates/gulfo-wasm/src/session.rs).

export type Scalar = string | number | boolean | null;
/** Red, green, blue and alpha, from 0 to 255. */
export type Color = [number, number, number, number];
/** xmin, ymin, xmax, ymax. */
export type Box = [number, number, number, number];
export type Attrs = Record<string, unknown>;

export type Values =
  | Uint8Array
  | Int8Array
  | Int16Array
  | Int32Array
  | BigInt64Array
  | Uint16Array
  | Uint32Array
  | BigUint64Array
  | Float32Array
  | Float64Array;

/** What to show. Choices left out take their defaults; `state` answers with those made. */
export interface Selection {
  facets?: Record<string, Scalar>;
  dataset?: string;
  array?: string;
  dims?: Record<string, Scalar>;
  tool?: { id: string; dimension: string; params?: Record<string, unknown>; output?: string } | null;
}

export interface Option {
  value: Scalar;
  label: string;
  /** Whether there's data for it, given the choices before it. */
  available: boolean;
  description?: string;
  group?: string;
}

export interface Choice {
  /** What it chooses: a facet, the dataset, the array, a dimension's value, or a tool's settings. */
  stage: string;
  key: string;
  kind?: string;
  long_name: string;
  description?: string;
  units?: string;
  options?: Option[];
  value: Scalar | Scalar[];
  /** The tools offered on a dimension, and the one in use. */
  tools?: { id: string; title: string; label?: string; description?: string }[];
  tool?: string | null;
  dimension?: string;
  [more: string]: unknown;
}

/** One map's values: what `read` takes. */
export interface Read {
  dataset: string;
  array: string;
  entry: number;
  positions: number[];
  [more: string]: unknown;
}

export interface GridInfo {
  type: 'regular' | 'irregular' | 'subset';
  crs: string;
  fingerprint: string;
  levels: number;
  /** The spatial shape of each level. */
  shapes: number[][];
  /** A regular grid's affine transform: x = a·col + b·row + c, y = d·col + e·row + f. */
  transform?: [number, number, number, number, number, number];
}

export type Style =
  | { kind: 'categories'; classes: { value: Scalar; label: string; color: Color }[] }
  | { kind: 'ramp'; stops: [number, Color][]; clip?: boolean; opacity?: number }
  | { kind: 'classes'; breaks: number[]; colors: Color[]; labels: string[]; opacity?: number }
  | {
      kind: 'stretch';
      min?: number | null;
      max?: number | null;
      percentiles?: [number, number] | null;
      colors?: Color[] | null;
      center?: number | null;
      opacity?: number;
      warning?: string;
    };

export interface NamedStyle {
  name: string;
  title: string;
  style: Style;
}

/** How values are shown: `scale` times what's stored, in `units`. */
export interface Display {
  scale: number;
  units?: string;
  decimals?: number;
}

/** Whom to credit for data: plain text, and the web page to link it to. */
export interface Attribution {
  text: string;
  url?: string;
}

export interface ArrayInfo {
  dtype: string;
  fill_value: number | string | boolean | null;
  levels: number;
  attrs: Attrs;
  grid: GridInfo;
  title: string;
  kind: string;
  /** The array's credits, or else its file's. */
  attribution: Attribution[];
}

export interface MapUrls {
  wms?: string;
  xyz?: string;
  tilejson?: string;
  image?: string;
  legend?: string;
  cells?: string;
}

/** Everything a page shows for a selection. */
export interface State {
  choices: Choice[];
  selection: Selection & { dataset?: string; array?: string };
  read: Read | null;
  array?: ArrayInfo;
  style?: Style;
  display?: Display;
  name?: string;
  maps?: MapUrls;
  error?: string;
}

export interface SourceInfo {
  kind: string;
  title: string;
  location: string;
  /** Whether a Gulfo server answers the reads. */
  served: boolean;
  description?: string | null;
  library?: Record<string, unknown>;
}

export interface DatasetInfo {
  id: string;
  title: string;
  kind: string;
  facets: Record<string, Scalar>;
}

export interface CrsInfo {
  code: string;
  known: boolean;
  proj4: string | null;
  epsg: number | null;
  geographic: boolean;
  metres_per_unit: number;
}

export interface GridDetail {
  crs: CrsInfo;
  /** The typical cell size of each level, in the CRS's units. */
  sizes: number[];
  extent: Box | null;
  /** The number of cells of each level of a grid of polygons. */
  cells?: number[];
}

/** Triangles of a grid's polygons, ready for the GPU. */
export interface Mesh {
  /** x and y of each vertex, relative to `origin`. */
  xy: Float32Array;
  /** The cell of each vertex: its place in the values that `read` gives. */
  cell: Uint32Array;
  /** Three vertices of each triangle. */
  triangles: Uint32Array;
  origin: [number, number];
  bounds: Box | null;
  cells: number;
}

export interface Series {
  dimension: string;
  values: Scalar[];
  labels: string[];
  data: Values;
}

export interface DimInfo {
  name: string;
  kind: 'entry' | 'axis' | 'spatial';
  size: number;
  dtype?: string;
  tz?: string;
  distinct?: number;
  values?: Scalar[];
  first?: Scalar;
  last?: Scalar;
  attrs?: Attrs;
}

export interface About {
  dataset: {
    id: string;
    title: string;
    kind: string;
    location: string;
    attrs: Attrs;
    arrays: string[];
    description?: string | null;
    members?: string[];
    params?: Record<string, unknown>;
    record?: Record<string, unknown>;
  };
  array: {
    name: string;
    title: string;
    dtype: string;
    fill_value: Scalar;
    shape: number[];
    chunks: number[];
    levels: number;
    overview: string | null;
    attrs: Attrs;
    /** The share of its maps that have data. */
    coverage: number | null;
  };
  dims: DimInfo[];
  catalog: { rows: number; columns: (Omit<DimInfo, 'kind' | 'size'> & { dtype: string })[] };
  grid: GridInfo;
}

export interface LevelStorage {
  level: number;
  shape: number[];
  chunks: number;
  /** Chunks with data, their bytes in the file, and once decoded; left out when there are too many to count. */
  stored?: number;
  bytes?: number;
  raw?: number;
}

export interface Storage {
  file: {
    location: string;
    size: number;
    live: number;
    uuid: string | null;
    generation: number | null;
    created_by: string | null;
    grid: unknown;
    attrs: Attrs;
  };
  array: {
    chunks: number[];
    dims: string[];
    entry_chunk: [number, number];
    pipelines: unknown[] | null;
    range: [Scalar, Scalar] | null;
    meta: unknown;
  };
  levels: LevelStorage[];
}

/** A chunk's bounds along each spatial dimension; `bytes` is null when it holds no data. */
export interface Chunk {
  from: number[];
  to: number[];
  bytes: number | null;
}

/** A request the client sent, for a log. */
export interface LogEntry {
  url: string;
  method: 'GET' | 'HEAD' | 'POST';
  range?: string;
  status: number;
  bytes: number;
  /** Milliseconds since the page's `performance.timeOrigin`, and how long it took. */
  start: number;
  ms: number;
  error?: string;
}

/** Why a source couldn't be read, when it's the host's doing. */
export type Problem = 'unreachable' | 'no-ranges' | 'hidden-range';

export interface LocalFile {
  /** Relative to the folder it came from, with `/`. */
  path: string;
  file: Blob;
}

export interface OpenOptions {
  /** Grid files, or files that embed one, for grids that files name by fingerprint only. */
  grids?: string[];
  /** Read files directly even when a Gulfo server could answer. */
  direct?: boolean;
  /** Files at `http://local.invalid/<path>` (`localSource`). */
  files?: LocalFile[];
  signal?: AbortSignal;
}
