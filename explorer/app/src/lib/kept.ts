/** Results by key, so that asking for one more doesn't load the others again. */
export class Kept<T> {
  private all = new Map<string, { result: Promise<T>; control: AbortController }>();

  get(key: string, load: (signal: AbortSignal) => Promise<T>): Promise<T> {
    const had = this.all.get(key);
    if (had) return had.result;
    const control = new AbortController();
    const mine = { result: load(control.signal), control };
    this.all.set(key, mine);
    // one that failed may be tried again
    mine.result.catch(() => this.all.get(key) === mine && this.all.delete(key));
    return mine.result;
  }

  /** Forget all but `keys`, and stop those that are still loading. */
  keep(keys: string[] = []) {
    for (const [k, { control }] of this.all) {
      if (keys.includes(k)) continue;
      this.all.delete(k);
      control.abort();
    }
  }
}
