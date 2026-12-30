// Gulfo's reads are synchronous and a page's requests aren't. A call runs with the responses
// there are, notes which it lacks, and runs again when all of those have come. Calls share
// requests in flight, and one that is cancelled stops those that nothing else waits for.

import type { LocalFile, LogEntry, Problem } from './types.js';

export interface HostRequest {
  url: string;
  range?: string;
  body?: Uint8Array<ArrayBuffer>;
}

export interface HostResponse {
  status: number;
  range?: string;
  body: Uint8Array;
}

/** Where local files are, as far as Gulfo is concerned. */
export const LOCAL = 'http://local.invalid/';

/** The most of a file that is read when a server sends all of it instead of a range. */
const WHOLE = 32 * 1024 * 1024;

/** The URL of a local file. */
export const localUrl = (path: string) => LOCAL + path.split('/').map(encodeURIComponent).join('/');

/** The path in a local file's URL, however much of it is escaped: Gulfo leaves `a=b` as it is. */
function localPath(url: string): string {
  const path = url.slice(LOCAL.length);
  try {
    return decodeURIComponent(path);
  } catch {
    return path; // a % of its own
  }
}

export class HostError extends Error {
  constructor(
    message: string,
    readonly problem?: Problem,
  ) {
    super(message);
  }
}

interface Call {
  /** Responses, and the reasons of requests that failed. */
  have: Map<string, HostResponse | string>;
  missing: Map<string, HostRequest>;
  /** URLs of local files that the page wasn't given. */
  absent: Set<string>;
  problem?: Problem;
}

interface Flight {
  done: Promise<HostResponse>;
  users: number;
  control: AbortController;
}

const text = new TextDecoder();
const key = (r: HostRequest) => `${r.url}\n${r.range ?? ''}\n${r.body ? text.decode(r.body) : ''}`;

/** `p`, or a rejection as soon as `signal` aborts. */
function unless<T>(signal: AbortSignal, p: Promise<T>): Promise<T> {
  return new Promise((yes, no) => {
    const stop = () => no(signal.reason);
    signal.addEventListener('abort', stop, { once: true });
    p.then(yes, no).finally(() => signal.removeEventListener('abort', stop));
  });
}

export class Replay {
  private call: Call | undefined;
  private flights = new Map<string, Flight>();
  private files = new Map<string, Blob>();

  constructor(
    private log: (e: LogEntry) => void = () => {},
    private send: typeof fetch = (...a) => fetch(...a),
  ) {}

  addFiles(files: LocalFile[]) {
    for (const f of files) this.files.set(f.path, f.file);
  }

  /** The function that Gulfo's transport calls (crates/gulfo-wasm/src/web.rs). */
  readonly host = (requests: HostRequest[]): (HostResponse | string | null)[] =>
    requests.map((r) => {
      const c = this.call;
      if (!c) return 'request outside a call';
      const k = key(r);
      const got = c.have.get(k);
      if (got === undefined) c.missing.set(k, r);
      return got ?? null;
    });

  /** The result of `f`, run again until it has every response it asks for. */
  async run<T>(f: () => T, signal: AbortSignal = new AbortController().signal): Promise<T> {
    const call: Call = { have: new Map(), missing: new Map(), absent: new Set() };
    for (;;) {
      signal.throwIfAborted();
      call.missing = new Map();
      this.call = call;
      let out: { value: T } | { error: unknown };
      try {
        out = { value: f() };
      } catch (error) {
        out = { error };
      } finally {
        this.call = undefined;
      }
      if (!call.missing.size) {
        if ('value' in out) return out.value;
        throw new HostError(this.explain(call, out.error), call.problem);
      }
      await Promise.all([...call.missing].map(([k, r]) => this.fetch(call, k, r, signal)));
    }
  }

  /** The message of an error, where local files have paths rather than URLs. */
  private explain(call: Call, e: unknown): string {
    const m = e instanceof Error ? e.message : String(e);
    for (const url of call.absent) {
      if (m.includes(`${url}: HTTP 404`))
        return `${localPath(url)} isn't among the files that were opened. A page can read only the files it is given: open the folder that holds all of them.`;
    }
    return m.replaceAll(LOCAL, '');
  }

  private async fetch(call: Call, k: string, r: HostRequest, signal: AbortSignal) {
    let f = this.flights.get(k);
    if (!f) {
      const control = new AbortController();
      f = { done: this.request(r, control.signal), users: 0, control };
      f.done.catch(() => {}); // it may have no one left to tell
      this.flights.set(k, f);
      const mine = f;
      const over = () => this.flights.get(k) === mine && this.flights.delete(k);
      f.done.then(over, over);
    }
    f.users++;
    try {
      const a = await unless(signal, f.done);
      if (a.status === 404 && r.url.startsWith(LOCAL)) call.absent.add(r.url);
      call.have.set(k, a);
    } catch (e) {
      if (signal.aborted) throw signal.reason;
      if (e instanceof HostError) call.problem ??= e.problem;
      call.have.set(k, e instanceof Error ? e.message : String(e));
    } finally {
      if (--f.users === 0 && signal.aborted) {
        f.control.abort();
        this.flights.delete(k);
      }
    }
  }

  private async request(r: HostRequest, signal: AbortSignal): Promise<HostResponse> {
    if (r.url.startsWith(LOCAL)) return this.local(r);
    const start = performance.timeOrigin + performance.now();
    const entry = { url: r.url, method: r.body ? 'POST' : 'GET', range: r.range, start } as const;
    const end = (status: number, bytes: number, error?: string) =>
      this.log({ ...entry, status, bytes, ms: performance.timeOrigin + performance.now() - start, error });
    const headers: Record<string, string> = {};
    if (r.range) headers.Range = r.range;
    if (r.body) headers['Content-Type'] = 'application/json';
    let status = 0;
    try {
      const a = await this.send(r.url, {
        method: entry.method,
        headers,
        body: r.body ?? null,
        signal,
        // Chromium sends parallel requests for ranges of one file twice when it may cache them
        cache: r.range ? 'no-store' : 'default',
      });
      status = a.status;
      const range = a.headers.get('Content-Range') ?? undefined;
      if (r.range && status === 206 && !range) {
        void a.body?.cancel();
        throw new HostError(`${r.url}: the server doesn't let pages see the Content-Range header`, 'hidden-range');
      }
      if (r.range && status === 200 && !(Number(a.headers.get('Content-Length') ?? Infinity) <= WHOLE)) {
        void a.body?.cancel();
        throw new HostError(`${r.url}: the server sends the whole file when asked for part of it`, 'no-ranges');
      }
      const body = new Uint8Array(await a.arrayBuffer());
      end(status, body.length);
      return { status, range, body };
    } catch (e) {
      const why =
        e instanceof HostError || signal.aborted
          ? (e as Error)
          : new HostError(`${r.url}: no answer that this page may read`, 'unreachable');
      end(status, 0, signal.aborted ? 'cancelled' : why.message);
      throw why;
    }
  }

  private async local(r: HostRequest): Promise<HostResponse> {
    const f = this.files.get(localPath(r.url)) ?? this.files.get(localPath(new URL(r.url).href));
    if (!f) return { status: 404, body: new Uint8Array() };
    const bytes = async (a: number, b: number) => new Uint8Array(await f.slice(a, b).arrayBuffer());
    if (!r.range) return { status: 200, body: await bytes(0, f.size) };
    const m = /^bytes=(\d*)-(\d*)$/.exec(r.range);
    if (!m) return { status: 400, body: new Uint8Array() };
    const from = m[1] === '' ? Math.max(0, f.size - Number(m[2])) : Number(m[1]);
    const to = m[1] === '' || m[2] === '' ? f.size : Math.min(f.size, Number(m[2]) + 1);
    if (from >= to) return { status: 416, range: `bytes */${f.size}`, body: new Uint8Array() };
    return { status: 206, range: `bytes ${from}-${to - 1}/${f.size}`, body: await bytes(from, to) };
  }
}
