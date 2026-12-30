// How to use what is on screen elsewhere.

import type { SourceInfo, State } from '@gulfo/client';

const py = (v: unknown): string => {
  if (v === null || v === undefined) return 'None';
  if (typeof v === 'boolean') return v ? 'True' : 'False';
  if (Array.isArray(v)) return `[${v.map(py).join(', ')}]`;
  return JSON.stringify(v);
};
const NAME = /^(?!(?:and|as|assert|async|await|break|class|continue|def|del|elif|else|except|finally|for|from|global|if|import|in|is|lambda|nonlocal|not|or|pass|raise|return|try|while|with|yield|None|True|False|window|bbox|cells|level|out)$)[A-Za-z_]\w*$/;

/** More cells than a snippet should read without being told to. */
const MANY = 16_000_000;

function whole(st: State): number {
  return (st.array?.grid.shapes[0] ?? []).reduce((a, b) => a * b, 1);
}

export function python(info: SourceInfo, url: string, st: State, grids: string[]): string {
  const { dataset, array, dims = {}, tool } = st.selection;
  const g = grids.length ? `, grids=${grids.length === 1 ? py(grids[0]) : py(grids)}` : '';
  const out = ['import gulfo', ''];
  let name = array!;
  if (info.kind === 'library' || info.kind === 'server') {
    out.push(`library = gulfo.open_library(${py(url)})`);
    if (tool) {
      // the parameters that the choices stand for are in the dataset's name: id?{…}
      const id = st.read!.dataset;
      const params = JSON.parse(id.slice(id.indexOf('?') + 1)) as Record<string, unknown>;
      out.push(`data = library.open_analysis(${py(tool.id)}, params={${Object.entries(params).map(([k, v]) => `${py(k)}: ${py(v)}`).join(', ')}})`);
      name = st.read!.array;
    } else {
      out.push(`data = library.dataset(${py(dataset)})`);
    }
  } else {
    const f = info.kind === 'collection' ? 'open_collection' : info.kind === 'analysis' ? 'open_analysis' : 'open';
    out.push(`data = gulfo.${f}(${py(url)}${g})`);
  }
  const entries = Object.entries(dims);
  const args = entries.filter(([k]) => NAME.test(k)).map(([k, v]) => `${k}=${py(v)}`);
  const odd = entries.filter(([k]) => !NAME.test(k));
  if (odd.length) args.push(`**{${odd.map(([k, v]) => `${py(k)}: ${py(v)}`).join(', ')}}`);
  if (whole(st) > MANY && st.array?.grid.type === 'regular') args.push('window=(0, 1024, 0, 1024)');
  out.push(`selection = data[${py(name)}].read(${args.join(', ')})`);
  // the choices leave one entry, and one value of each axis
  out.push(st.array?.grid.type === 'regular' ? 'values = selection.data.reshape(selection.data.shape[-2:])' : 'values = selection.data.reshape(-1)  # of selection.cells');
  if (args.at(-1)?.startsWith('window')) out.splice(-2, 0, '# window: the first row and the last, the first column and the last; leave it out for all of them');
  return out.join('\n');
}

export function javascript(url: string, st: State, grids: string[]): string {
  const shape = st.array?.grid.shapes[0] ?? [];
  const ranges = shape.flatMap((n) => [0, shape.length > 1 ? Math.min(n, 1024) : n]);
  const { facets: _, ...selection } = st.selection;
  return [
    `import { open } from '@gulfo/client';`,
    '',
    `const source = await open(${JSON.stringify(url)}${grids.length ? `, { grids: ${JSON.stringify(grids)} }` : ''});`,
    `const { read } = await source.state(${JSON.stringify(selection, null, 2)});`,
    `const values = await source.read(read, { level: 0, ranges: [${ranges.join(', ')}] });`,
  ].join('\n');
}

export interface Download {
  title: string;
  note: string;
  url: string;
}

/** Files that a Gulfo server makes of a map's values. */
export function downloads(st: State): Download[] {
  const image = st.maps?.image;
  if (!image || !st.array) return [];
  const url = (ext: string) => image.replace(/\/map\.png(?=\?|$)/, `/data.${ext}`);
  const cells = st.array.grid.type !== 'regular';
  const list: Download[] = [];
  if (!cells) list.push({ title: 'GeoTIFF', note: 'A raster of the stored values', url: url('tif') });
  // a text file with a row for each pixel suits small rasters only
  if (cells || whole(st) <= 2_000_000) list.push({ title: 'CSV', note: cells ? 'A row for each cell' : 'A row for each pixel', url: url('csv') });
  list.push({ title: 'Gulfo', note: 'A file of this map alone', url: url('gulfo') });
  return list;
}
