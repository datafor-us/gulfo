import { cn } from 'cn';
import { Loader2Icon } from 'lucide-react';
import { useEffect, useState, type DragEvent } from 'react';

import { Choices } from '@/components/choices';
import { SidebarPanels } from '@/components/custom';
import { Details } from '@/components/details';
import { Guard } from '@/components/guard';
import { Header } from '@/components/header';
import { Legend } from '@/components/legend';
import { MapArea, StatusBar } from '@/components/map-area';
import { Letter } from '@/components/marks';
import { PointPanel } from '@/components/point';
import { Welcome } from '@/components/welcome';
import { Button } from '@/components/ui/button';
import { TooltipProvider } from '@/components/ui/tooltip';
import { useExplorer, useFeature, usePane, useTheme, useView } from '@/lib/use';

export function App({ problems }: { problems: string[] }) {
  const explorer = useExplorer();
  const { options } = explorer;
  const { theme, dark, setTheme } = useTheme(options.defaultTheme);
  const opened = useView((v) => v.opened);
  const opening = useView((v) => v.opening);
  const failure = useView((v) => v.failure);
  const pins = useView((v) => v.pins);
  const basemap = useView((v) => v.basemap);
  const [details, setDetails] = useState(false);
  const chart = useFeature('chart') || options.panels.some((p) => p.position !== 'sidebar');

  useEffect(() => {
    const own = options.cssVars?.[dark ? 'dark' : 'light'] ?? {};
    const { style } = document.documentElement;
    for (const [k, v] of Object.entries(own)) style.setProperty(`--${k}`, v);
    return () => Object.keys(own).forEach((k) => style.removeProperty(`--${k}`));
  }, [options, dark]);

  useEffect(() => explorer.setDark(dark), [explorer, dark]);

  const title = opened?.title;
  useEffect(() => {
    document.title = title ? `${title} – ${options.title}` : options.title;
  }, [title, options]);

  const invert = dark && options.basemaps.find((b) => b.id === basemap)?.dark === 'invert';

  return (
    <TooltipProvider>
      <Drop>
        <div className={cn('flex h-dvh flex-col', invert && 'invert-basemap')}>
          <Header theme={theme} setTheme={setTheme} details={details} setDetails={setDetails} />
          {problems.length > 0 && (
            <p role="alert" className="border-b bg-destructive/10 px-4 py-2 text-sm text-destructive">
              Some of this page's options can't be used: {problems.join(' ')}
            </p>
          )}
          {opened ? (
            <div className="relative flex min-h-0 flex-1 flex-col md:flex-row">
              <Sidebar />
              <main className="flex min-h-0 min-w-0 flex-1 flex-col max-md:order-first max-md:flex-[1.3]">
                <MapArea />
                {pins.length > 0 && chart && (
                  <Guard what="The values here" reset={pins}>
                    <PointPanel />
                  </Guard>
                )}
                {explorer.can('statusBar') && <StatusBar />}
              </main>
              {details && <Details close={() => setDetails(false)} />}
            </div>
          ) : (
            !opening && <Welcome />
          )}
          {opening && (
            <div className={cn('grid place-items-center', opened ? 'fixed inset-0 z-50 bg-background/60' : 'flex-1')}>
              <div role="status" className="flex max-w-[90vw] items-center gap-3 rounded-lg border bg-background px-4 py-3 text-sm shadow-md">
                <Loader2Icon className="size-4 shrink-0 animate-spin" />
                <span className="truncate">Opening {opening}</span>
                <Button variant="ghost" size="sm" onClick={() => explorer.dismiss()}>
                  Cancel
                </Button>
              </div>
            </div>
          )}
          {opened && failure && <Welcome over />}
        </div>
      </Drop>
    </TooltipProvider>
  );
}

function Sidebar() {
  const explorer = useExplorer();
  const n = useView((v) => v.panes.length);
  const active = useView((v) => v.active);
  const compare = useView((v) => v.compare);
  const { state, error } = usePane();
  return (
    <aside aria-label="Choices" className="flex min-h-0 flex-col gap-5 overflow-y-auto border-r p-4 max-md:flex-1 max-md:border-t max-md:border-r-0 md:w-80 md:shrink-0">
      {n > 1 && (
        <div role="tablist" aria-label="Map to change" className="grid grid-cols-2 gap-1 rounded-lg bg-muted p-1">
          {['Left map', 'Right map'].map((label, i) => (
            <button
              key={i}
              type="button"
              role="tab"
              aria-selected={active === i}
              className="flex items-center justify-center gap-2 rounded-md py-1 text-sm aria-selected:bg-background aria-selected:shadow-sm dark:aria-selected:bg-input"
              onClick={() => explorer.setActive(i)}
              title={compare === 'swipe' ? `The map ${i ? 'right' : 'left'} of the line` : undefined}
            >
              <Letter i={i} on={active === i} /> {label}
            </button>
          ))}
        </div>
      )}
      {state ? (
        <>
          <Choices />
          {explorer.can('legend') && <Legend />}
          <SidebarPanels />
        </>
      ) : (
        !error && (
          <div aria-hidden className="flex animate-pulse flex-col gap-4">
            {[1, 2, 3].map((k) => (
              <div key={k} className="h-12 rounded-lg bg-muted" />
            ))}
          </div>
        )
      )}
    </aside>
  );
}

/** The whole page takes files. */
function Drop({ children }: { children: React.ReactNode }) {
  const explorer = useExplorer();
  const [over, setOver] = useState(0);
  const files = (e: DragEvent) => explorer.can('open') && e.dataTransfer.types.includes('Files');
  return (
    <div
      onDragEnter={(e) => files(e) && setOver((n) => n + 1)}
      onDragLeave={(e) => files(e) && setOver((n) => Math.max(0, n - 1))}
      onDragOver={(e) => files(e) && e.preventDefault()}
      onDrop={(e) => {
        if (!files(e)) return;
        e.preventDefault();
        setOver(0);
        void explorer.openDropped(e.dataTransfer);
      }}
    >
      {children}
      {over > 0 && (
        <div className="pointer-events-none fixed inset-3 z-50 grid place-items-center rounded-xl border-2 border-dashed border-foreground/50 bg-background/80">
          <p className="text-lg font-medium">Drop files or a folder to open them</p>
        </div>
      )}
    </div>
  );
}
