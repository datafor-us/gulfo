// Files from the reader's own computer, which stay there: the worker reads the parts it needs.

import { LOCAL, localUrl as url } from './replay.js';
import type { LocalFile, OpenOptions } from './types.js';

const DATASET = /(\.gulfo-analysis\.(yaml|json)|\.gulfoc|\.gulfo)$/;
const LIBRARY = 'gulfo-library.json';

/** The files of a drop, folders searched too. Call it in the event's handler, before any `await`. */
export async function droppedFiles(data: DataTransfer): Promise<LocalFile[]> {
  const entries = [...data.items].map((i) => i.webkitGetAsEntry?.()).filter((e) => e != null);
  if (!entries.length) return [...data.files].map((file) => ({ path: file.name, file }));
  const out: LocalFile[] = [];
  const walk = async (e: FileSystemEntry): Promise<void> => {
    if (e.isFile) {
      const file = await new Promise<File>((yes, no) => (e as FileSystemFileEntry).file(yes, no));
      out.push({ path: e.fullPath.replace(/^\//, ''), file });
    } else if (e.isDirectory) {
      const reader = (e as FileSystemDirectoryEntry).createReader();
      for (;;) {
        // a directory's entries come in batches, the last one empty
        const batch = await new Promise<FileSystemEntry[]>((yes, no) => reader.readEntries(yes, no));
        if (!batch.length) break;
        for (const x of batch) await walk(x);
      }
    }
  };
  for (const e of entries) await walk(e);
  return out;
}

/** The files of an `<input type="file">`, a folder's with their paths. */
export function chosenFiles(files: FileList): LocalFile[] {
  return [...files].map((file) => ({ path: file.webkitRelativePath || file.name, file }));
}

/**
 * How to `open` local files: the library among them if there is one, the dataset if there's
 * one, or else a library of all of them. Undefined when none is Gulfo's.
 */
export function localSource(files: LocalFile[]): { url: string; title: string; options: OpenOptions } | undefined {
  const name = (path: string) => path.slice(path.lastIndexOf('/') + 1);
  const depth = (path: string) => path.split('/').length;
  const libraries = files.filter((f) => name(f.path) === LIBRARY).sort((a, b) => depth(a.path) - depth(b.path));
  const data = files.filter((f) => DATASET.test(f.path));
  const grids = data.filter((f) => f.path.endsWith('.gulfo')).map((f) => url(f.path));
  const options: OpenOptions = { files, direct: true };
  if (libraries[0]) return { url: url(libraries[0].path), title: libraries[0].path, options };
  // a grid file without data is there for the others, so it isn't a dataset to choose
  const sets = data.filter((f) => data.length === 1 || !/\.grid\.gulfo$/.test(f.path));
  if (!sets.length) return undefined;
  if (sets.length === 1) return { url: url(sets[0]!.path), title: name(sets[0]!.path), options: { ...options, grids } };
  const kind = (p: string) => (p.endsWith('.gulfoc') ? 'collection' : p.endsWith('.gulfo') ? 'file' : 'analysis');
  const library = {
    gulfo_library: 1,
    title: 'Local files',
    datasets: sets.map(({ path }) => ({ href: path, id: path.replace(DATASET, ''), kind: kind(path), title: name(path).replace(DATASET, '') })),
  };
  const file = new Blob([JSON.stringify(library)], { type: 'application/json' });
  return { url: LOCAL + LIBRARY, title: library.title, options: { files: [...files, { path: LIBRARY, file }], direct: true, grids } };
}
