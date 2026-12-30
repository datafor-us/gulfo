import { createContext, useCallback, useContext, useEffect, useState, useSyncExternalStore } from 'react';

import type { FeatureName } from './options';
import type { Explorer, Hover, Pane, View } from './explorer';

export const ExplorerContext = createContext<Explorer | null>(null);

export function useExplorer(): Explorer {
  const e = useContext(ExplorerContext);
  if (!e) throw new Error('no explorer');
  return e;
}

/** What is shown; `pick` something of it to render only when that changes. */
export function useView<T>(pick: (v: View) => T): T {
  const { view } = useExplorer();
  return useSyncExternalStore(view.subscribe, () => pick(view.value));
}

export const usePane = (): Pane => useView((v) => v.panes[v.active] ?? v.panes[0]!);

/**
 * Where the pointer is, and what is there. With `rest`, only once it has stayed for so many
 * milliseconds, and undefined until then: for what takes a request of its own.
 */
export function useHover(rest = 0): Hover | undefined {
  const { hover } = useExplorer();
  const now = useSyncExternalStore(hover.subscribe, hover.get);
  const [rested, set] = useState<Hover>();
  useEffect(() => {
    if (!rest || !now) return;
    const timer = setTimeout(() => set(now), rest);
    return () => clearTimeout(timer);
  }, [now, rest]);
  return !rest || rested === now ? now : undefined;
}

export function useFeature(f: FeatureName): boolean {
  return useExplorer().can(f);
}

export type Theme = 'system' | 'light' | 'dark';
const KEY = 'gulfo-explorer-theme';

/** The reader's theme, or the page's; it is kept in the browser. */
export function useTheme(first: Theme): { theme: Theme; dark: boolean; setTheme: (t: Theme) => void } {
  const [theme, set] = useState<Theme>(() => {
    try {
      return (localStorage.getItem(KEY) as Theme | null) ?? first;
    } catch {
      return first; // storage may be off
    }
  });
  const query = '(prefers-color-scheme: dark)';
  const system = useSyncExternalStore(
    (f) => {
      const m = matchMedia(query);
      m.addEventListener('change', f);
      return () => m.removeEventListener('change', f);
    },
    () => matchMedia(query).matches,
  );
  const dark = theme === 'dark' || (theme === 'system' && system);
  useEffect(() => {
    document.documentElement.classList.toggle('dark', dark);
    document.documentElement.style.colorScheme = dark ? 'dark' : 'light';
  }, [dark]);
  const setTheme = useCallback((t: Theme) => {
    set(t);
    try {
      localStorage.setItem(KEY, t);
    } catch {
      // it lasts as long as the page
    }
  }, []);
  return { theme, dark, setTheme };
}

/** The result of `load`, again whenever `deps` change; the one before stays meanwhile. */
export function useLoaded<T>(load: (signal: AbortSignal) => Promise<T>, deps: unknown[]): { value?: T; error?: string; loading: boolean } {
  const [r, set] = useState<{ value?: T; error?: string; loading: boolean }>({ loading: true });
  useEffect(() => {
    const c = new AbortController();
    set((x) => ({ value: x.value, loading: true }));
    load(c.signal).then(
      (value) => c.signal.aborted || set({ value, loading: false }),
      (e) => c.signal.aborted || set({ error: e instanceof Error ? e.message : String(e), loading: false }),
    );
    return () => c.abort();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, deps);
  return r;
}
