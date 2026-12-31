import { spawn } from 'node:child_process';
import { existsSync, readdirSync, readFileSync, statSync } from 'node:fs';
import { createServer, type IncomingMessage, type ServerResponse } from 'node:http';
import type { AddressInfo } from 'node:net';
import { join } from 'node:path';

import { engine, type Calls } from '../src/engine.js';
import type { LocalFile, LogEntry } from '../src/types.js';
import { initSync } from '../src/wasm/gulfo_wasm.js';

const root = join(import.meta.dirname, '../../..');
export const demo = join(root, 'demo');
if (!existsSync(join(demo, 'gulfo-library.json'))) throw new Error('write the demo library first: npm run demo');

let ready = false;
async function load() {
  if (!ready) initSync({ module: readFileSync(join(import.meta.dirname, '../src/wasm/gulfo_wasm_bg.wasm')) });
  ready = true;
}

/** The worker's calls, in this thread. */
export function client(send?: typeof fetch) {
  const log: LogEntry[] = [];
  const calls = engine(load, (e) => log.push(e), send);
  const call = async <T = any>(op: keyof Calls, args: object = {}, signal = new AbortController().signal): Promise<T> =>
    (await (calls[op] as any)(args, signal)).value;
  const open = (url: string, o: object = {}) => call('open', { url, grids: [], direct: false, files: [], ...o });
  return { call, open, log };
}

export function files(dir = demo, at = ''): LocalFile[] {
  return readdirSync(dir).flatMap((name) => {
    const p = join(dir, name);
    if (statSync(p).isDirectory()) return files(p, `${at}${name}/`);
    return [{ path: at + name, file: new Blob([readFileSync(p)]) }];
  });
}

type Handler = (req: IncomingMessage, res: ServerResponse, file: Buffer | undefined) => void;

/** A static file host that answers ranges. */
export const ranged: Handler = (req, res, file) => {
  const m = /^bytes=(\d*)-(\d*)$/.exec(req.headers.range ?? '');
  if (!file) return void res.writeHead(404).end();
  if (!m) return void res.writeHead(200, { 'Content-Length': file.length }).end(file);
  const from = m[1] ? Number(m[1]) : Math.max(0, file.length - Number(m[2]));
  const to = m[1] && m[2] ? Math.min(Number(m[2]) + 1, file.length) : file.length;
  if (from >= to) return void res.writeHead(416, { 'Content-Range': `bytes */${file.length}` }).end();
  res.writeHead(206, { 'Content-Range': `bytes ${from}-${to - 1}/${file.length}`, 'Content-Length': to - from }).end(file.subarray(from, to));
};

export async function host(handler: Handler = ranged) {
  const server = createServer((req, res) => {
    const p = join(demo, decodeURIComponent(new URL(req.url!, 'http://x').pathname));
    handler(req, res, existsSync(p) && statSync(p).isFile() ? readFileSync(p) : undefined);
  });
  await new Promise<void>((r) => server.listen(0, '127.0.0.1', r));
  const url = `http://127.0.0.1:${(server.address() as AddressInfo).port}/`;
  return { url, close: () => (server.closeAllConnections(), server.close()) };
}

/** `gulfo-server` with the demo library. */
export async function served() {
  const bin = process.env.GULFO_SERVER ?? join(root, '../target/release/gulfo-server');
  if (!existsSync(bin)) throw new Error(`no ${bin}: cargo build --release -p gulfo-server`);
  const port = 20000 + Math.floor(Math.random() * 20000);
  const child = spawn(bin, ['serve', demo, '--addr', `127.0.0.1:${port}`], { stdio: 'ignore' });
  const url = `http://127.0.0.1:${port}/`;
  for (let i = 0; ; i++) {
    if (await fetch(`${url}gulfo-library.json`).then((r) => r.ok, () => false)) break;
    if (i > 100) throw new Error('gulfo-server did not start');
    await new Promise((r) => setTimeout(r, 50));
  }
  return { url, close: () => child.kill() };
}
