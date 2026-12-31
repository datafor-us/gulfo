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

/** Ranges of a file no further apart than this are asked for together, up to this many bytes. */
const GAP = 64 * 1024;
const MOST = 8 * 1024 * 1024;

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
  /** Stop it, if it is all that its request is for. */
  stop(): void;
}

/** A range `bytes=from-to` of a file, `to` included. */
interface Span {
  key: string;
  from: number;
  to: number;
}

/** The part of a response that answers for one of the ranges it was asked for. */
function part(a: HostResponse, s: Span): HostResponse {
  const m = a.status === 206 && /^bytes (\d+)-\d+\/(.*)$/.exec(a.range ?? '');
  if (!m) return a;
  const start = Number(m[1]);
  const body = a.body.subarray(Math.max(0, s.from - start), Math.max(0, s.to + 1 - start));
  return { status: 206, range: `bytes ${s.from}-${s.from + body.length - 1}/${m[2]}`, body };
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
  /** Hosts that don't let this page ask for the last bytes of a file. */
  private strict = new Set<string>();
  /** The sizes of files whose Content-Range the page can't see. */
  private sizes = new Map<string, number>();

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
      this.launch(call.missing);
      await Promise.all([...call.missing].map(([k, r]) => this.answer(call, k, r, signal)));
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

  /** Send what isn't on its way, neighbouring ranges of a file in one request. */
  private launch(missing: Map<string, HostRequest>) {
    const spans = new Map<string, Span[]>();
    for (const [key, r] of missing) {
      if (this.flights.has(key)) continue;
      const m = r.url.startsWith(LOCAL) || r.body ? null : /^bytes=(\d+)-(\d+)$/.exec(r.range ?? '');
      if (!m) this.dispatch(r, [key], (a) => a);
      else spans.set(r.url, [...(spans.get(r.url) ?? []), { key, from: Number(m[1]), to: Number(m[2]) }]);
    }
    for (const [url, all] of spans) {
      all.sort((a, b) => a.from - b.from);
      for (let i = 0; i < all.length; ) {
        const from = all[i]!.from;
        let to = all[i]!.to;
        const some = [all[i++]!];
        while (i < all.length && all[i]!.from <= to + GAP && Math.max(to, all[i]!.to) - from < MOST) {
          to = Math.max(to, all[i]!.to);
          some.push(all[i++]!);
        }
        const of = new Map(some.map((s) => [s.key, s]));
        this.dispatch({ url, range: `bytes=${from}-${to}` }, [...of.keys()], some.length === 1 ? (a) => a : (a, k) => part(a, of.get(k)!));
      }
    }
  }

  /** Send a request that is the answer, or `pick` finds it, to each of `keys`. */
  private dispatch(r: HostRequest, keys: string[], pick: (a: HostResponse, key: string) => HostResponse) {
    const control = new AbortController();
    const response = this.request(r, control.signal);
    let wanted = keys.length;
    for (const k of keys) {
      const f: Flight = {
        done: response.then((a) => pick(a, k)),
        users: 0,
        stop: () => {
          if (--wanted === 0) control.abort();
        },
      };
      this.flights.set(k, f);
      const over = () => this.flights.get(k) === f && this.flights.delete(k);
      f.done.then(over, over); // it may have no one left to tell
    }
  }

  private async answer(call: Call, k: string, r: HostRequest, signal: AbortSignal) {
    const f = this.flights.get(k)!;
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
        f.stop();
        this.flights.delete(k);
      }
    }
  }

  // A page may always ask another site for `bytes=from-to` of a file that all may read, and see how
  // long the answer is. Asking for the last bytes, and seeing Content-Range, take permissions that
  // some hosts can't give, such as GitHub Pages. The file's size makes up for both.
  private async request(r: HostRequest, signal: AbortSignal): Promise<HostResponse> {
    if (r.url.startsWith(LOCAL)) return this.local(r);
    const { origin } = new URL(r.url);
    const last = Number(/^bytes=-(\d+)$/.exec(r.range ?? '')?.[1] ?? 0);
    if (!last || !this.strict.has(origin)) {
      try {
        const a = await this.ask(r, signal);
        if (!r.range || a.status !== 206 || a.range) return a;
        const size = (!last && this.sizes.get(r.url)) || (await this.size(r.url, signal));
        if (typeof size !== 'number') throw new HostError(`${r.url}: the server doesn't let pages see the Content-Range header`, 'hidden-range');
        const from = last ? size - a.body.length : Number(/\d+/.exec(r.range)![0]);
        return { ...a, range: `bytes ${from}-${from + a.body.length - 1}/${size}` };
      } catch (e) {
        if (!last || !(e instanceof HostError) || e.problem !== 'unreachable') throw e;
      }
    }
    const size = await this.size(r.url, signal);
    if (size === 'missing') return { status: 404, body: new Uint8Array() };
    if (size === undefined) throw new HostError(`${r.url}: no answer that this page may read`, 'unreachable');
    this.strict.add(origin);
    if (size === 0) return { status: 416, range: 'bytes */0', body: new Uint8Array() };
    return this.request({ url: r.url, range: `bytes=${Math.max(0, size - last)}-${size - 1}` }, signal);
  }

  /** The size of a file, if the page may know. */
  private async size(url: string, signal: AbortSignal): Promise<number | 'missing' | undefined> {
    // with a range, the size is that of the file rather than of a compressed copy
    const a = await this.ask({ url, range: 'bytes=0-' }, signal, 'HEAD').catch(() => undefined);
    signal.throwIfAborted();
    if (a?.status === 404) return 'missing';
    if (a?.length !== undefined) this.sizes.set(url, a.length);
    return a?.length;
  }

  private async ask(r: HostRequest, signal: AbortSignal, method: LogEntry['method'] = r.body ? 'POST' : 'GET'): Promise<HostResponse & { length?: number }> {
    const start = performance.timeOrigin + performance.now();
    const entry = { url: r.url, method, range: r.range, start };
    const end = (status: number, bytes: number, error?: string) =>
      this.log({ ...entry, status, bytes, ms: performance.timeOrigin + performance.now() - start, error });
    const headers: Record<string, string> = {};
    if (r.range) headers.Range = r.range;
    if (r.body) headers['Content-Type'] = 'application/json';
    let status = 0;
    try {
      const a = await this.send(r.url, {
        method,
        headers,
        body: r.body ?? null,
        signal,
        // Chromium sends parallel requests for ranges of one file twice when it may cache them
        cache: r.range ? 'no-store' : 'default',
      });
      status = a.status;
      const range = a.headers.get('Content-Range') ?? undefined;
      if (method === 'HEAD') {
        end(status, 0);
        const length = a.ok ? a.headers.get('Content-Length') : null;
        return { status, body: new Uint8Array(), ...(length !== null && { length: Number(length) }) };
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
