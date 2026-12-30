// Gulfo in a worker.

import { engine, type Answer, type Calls } from './engine.js';
import { HostError } from './replay.js';
import type { LogEntry } from './types.js';
import init from './wasm/gulfo_wasm.js';

export type ToWorker = { id: number; op: keyof Calls; args: unknown } | { cancel: number };
export type FromWorker =
  | { id: number; value: unknown }
  | { id: number; error: string; problem?: string }
  | { log: LogEntry };

const scope = globalThis as unknown as {
  postMessage(m: FromWorker, transfer?: Transferable[]): void;
  onmessage: (e: MessageEvent<ToWorker>) => void;
};

const calls = engine(init, (log) => scope.postMessage({ log }));
const running = new Map<number, AbortController>();

scope.onmessage = async ({ data }) => {
  if ('cancel' in data) {
    running.get(data.cancel)?.abort();
    return;
  }
  const { id, op, args } = data;
  const control = new AbortController();
  running.set(id, control);
  // let a cancellation that is already waiting be heard before the work starts
  await new Promise((r) => setTimeout(r));
  try {
    control.signal.throwIfAborted();
    const { value, move } = await (calls[op] as (a: unknown, s: AbortSignal) => Promise<Answer>)(args, control.signal);
    scope.postMessage({ id, value }, move);
  } catch (e) {
    const problem = e instanceof HostError ? e.problem : undefined;
    scope.postMessage({ id, error: e instanceof Error ? e.message : String(e), problem });
  } finally {
    running.delete(id);
  }
};
