import { GulfoMap } from '@gulfo/map';
import { cn } from 'cn';
import { GripVerticalIcon, Loader2Icon, MaximizeIcon, MinusIcon, PlusIcon, XIcon, ZoomInIcon } from 'lucide-react';
import { useEffect, useRef, type PointerEvent as ReactPointerEvent } from 'react';

import { Layers } from '@/components/layers';
import { Letter } from '@/components/marks';
import { Tip } from '@/components/tip';
import { Button } from '@/components/ui/button';
import { replaceable } from '@/components/custom';
import type { Pane } from '@/lib/explorer';
import { degrees, facts, idText, placeText, valueText } from '@/lib/labels';
import type { ComponentProps } from '@/lib/options';
import { useExplorer, useFeature, useHover, useView } from '@/lib/use';

export function MapArea() {
  const explorer = useExplorer();
  const compare = useView((v) => v.compare);
  const n = useView((v) => v.panes.length);
  const split = useView((v) => v.split);
  const area = useRef<HTMLDivElement>(null);
  const zoom = useFeature('zoom');

  const drag = (e: ReactPointerEvent<HTMLDivElement>) => {
    if (!e.currentTarget.hasPointerCapture(e.pointerId)) return;
    const box = area.current!.getBoundingClientRect();
    explorer.setSplit((e.clientX - box.left) / box.width);
  };

  return (
    <div ref={area} className="relative flex min-h-0 min-w-0 flex-1 overflow-hidden bg-muted dark:bg-neutral-900">
      {Array.from({ length: n }, (_, i) => (
        <MapPane
          key={i}
          i={i}
          className={compare === 'swipe' ? 'absolute inset-0' : 'relative flex-1 not-first:border-l'}
          // the second map lies over the first and is cut off at the line
          clip={compare === 'swipe' && i === 1 ? `inset(0 0 0 ${split * 100}%)` : undefined}
        />
      ))}
      {compare === 'swipe' && (
        <div
          role="slider"
          aria-label="Line between the maps"
          aria-valuemin={0}
          aria-valuemax={100}
          aria-valuenow={Math.round(split * 100)}
          tabIndex={0}
          className="absolute inset-y-0 z-10 -ml-3 flex w-6 cursor-ew-resize touch-none items-center justify-center outline-none focus-visible:*:ring-3"
          style={{ left: `${split * 100}%` }}
          onPointerDown={(e) => e.currentTarget.setPointerCapture(e.pointerId)}
          onPointerMove={drag}
          onKeyDown={(e) => {
            const by = { ArrowLeft: -0.02, ArrowRight: 0.02 }[e.key];
            if (by) explorer.setSplit(split + by);
          }}
        >
          <div className="absolute inset-y-0 left-1/2 w-0.5 -translate-x-1/2 bg-background shadow-[0_0_3px_#0008]" />
          <div className="relative grid h-9 w-5 place-items-center rounded-full border bg-background text-muted-foreground shadow-md ring-ring/50">
            <GripVerticalIcon className="size-3.5" />
          </div>
        </div>
      )}
      <div className="absolute top-3 right-3 z-20 flex flex-col gap-2">
        {zoom && (<div className="flex flex-col overflow-hidden rounded-lg border bg-background shadow-sm">
          <Tip text="Zoom in" side="left">
            <Button variant="ghost" size="icon" className="rounded-none" aria-label="Zoom in" onClick={() => explorer.zoom(1)}>
              <PlusIcon />
            </Button>
          </Tip>
          <Tip text="Zoom out" side="left">
            <Button variant="ghost" size="icon" className="rounded-none border-0 border-t" aria-label="Zoom out" onClick={() => explorer.zoom(-1)}>
              <MinusIcon />
            </Button>
          </Tip>
          <Tip text="Zoom to the data" side="left">
            <Button variant="ghost" size="icon" className="rounded-none border-0 border-t" aria-label="Zoom to the data" onClick={() => explorer.fit()}>
              <MaximizeIcon />
            </Button>
          </Tip>
        </div>)}
        <Layers />
      </div>
    </div>
  );
}

function MapPane({ i, className, clip }: { i: number; className: string; clip?: string }) {
  const explorer = useExplorer();
  const target = useRef<HTMLDivElement>(null);
  const pane = useView((v) => v.panes[i]);
  const compare = useView((v) => v.compare);
  const active = useView((v) => v.active === i);

  useEffect(() => {
    const map = new GulfoMap(target.current!, { viewport: explorer.viewport, scale: i === 0 && explorer.can('scaleBar') });
    const detach = explorer.attach(i, map);
    return () => {
      detach();
      map.dispose();
    };
  }, [explorer, i]);

  // in a swipe one corner is that of both maps
  const panes = useView((v) => v.panes);
  useEffect(() => {
    explorer.maps[i]?.setAttribution(compare === 'swipe' ? panes.flatMap((p) => p.state?.array?.attribution ?? []) : []);
  }, [explorer, i, compare, panes]);

  if (!pane) return null;
  const busy = pane.asking || pane.loading;
  return (
    <div className={cn('min-w-0 overflow-hidden', className)} style={{ clipPath: clip }} data-pane={i} data-busy={busy || undefined} data-drawn={pane.drawn ? '' : undefined}>
      <div ref={target} className="absolute inset-0" role="application" aria-label={pane.state?.name ? `Map of ${pane.state.name}` : 'Map'} onPointerDown={() => explorer.setActive(i)} />
      {busy && (
        <div className="absolute inset-x-0 top-0 z-10 h-0.5 overflow-hidden" role="progressbar" aria-label="Loading">
          <div className="loading h-full w-1/3 bg-primary" />
        </div>
      )}
      {compare !== 'off' && pane.state && (
        <div
          className={cn(
            'pointer-events-none absolute top-3 z-10 flex max-w-[calc(50%-4.5rem)] items-center gap-2 rounded-lg border bg-background/90 px-2 py-1 text-xs shadow-sm',
            // in a swipe both labels are on one map: one goes to each side
            compare === 'swipe' && i === 1 ? 'right-16' : 'left-3',
            compare === 'side' && 'max-w-[calc(100%-4.5rem)]',
          )}
        >
          <Letter i={i} on={active} />
          <span className="truncate">{pane.state.name}</span>
        </div>
      )}
      <Messages i={i} pane={pane} />
      <PointerNote i={i} />
    </div>
  );
}

function Messages({ i, pane }: { i: number; pane: Pane }) {
  const explorer = useExplorer();
  const none = pane.state && !pane.state.read && !pane.asking && !pane.error;
  const error = pane.error ?? pane.state?.error;
  return (
    <div className="pointer-events-none absolute inset-x-3 top-14 z-10 flex flex-col items-center gap-2 *:pointer-events-auto">
      {error && (
        <div role="alert" className="flex max-w-lg items-start gap-2 rounded-lg border border-destructive/40 bg-background px-3 py-2 text-sm text-destructive shadow-md">
          <span className="min-w-0 break-words">{error}</span>
          {pane.error && (
            <button type="button" aria-label="Dismiss" onClick={() => explorer.dismissError(i)}>
              <XIcon className="size-4" />
            </button>
          )}
        </div>
      )}
      {none && !error && <p className="rounded-lg border bg-background px-3 py-2 text-sm shadow-md">There is no data for these choices.</p>}
      {pane.far && pane.drawn && (
        <Button variant="outline" size="sm" className="bg-background! shadow-md" onClick={() => explorer.zoom(1)}>
          <ZoomInIcon /> Zoom in to see the data
        </Button>
      )}
    </div>
  );
}

const Facts = ({ lines }: { lines: (string | undefined)[] }) =>
  lines.map((line, k) => line && <div key={k} className="text-xs break-words text-muted-foreground">{line}</div>);

/** What the note at the pointer says of one map. */
export function DefaultHoverContent({ state, hit }: ComponentProps['HoverContent']) {
  const { cell = [] } = useExplorer().options.hover ?? {};
  const place = placeText(state, hit);
  const id = cell.includes('id') && hit?.level === 0 ? idText(state, hit) : undefined;
  return (
    <>
      <div className="text-sm font-medium break-words tabular-nums">{valueText(state, hit)}</div>
      <div className="text-xs text-muted-foreground tabular-nums">{place}</div>
      {id !== place && <Facts lines={[id]} />}
      <Facts lines={facts(cell, hit?.attributes)} />
      {hit && hit.level > 0 && hit.at.length === 2 && <div className="text-xs text-muted-foreground">From an overview; click for the exact value</div>}
    </>
  );
}

const HoverContent = replaceable('HoverContent', DefaultHoverContent);

function PointerNote({ i }: { i: number }) {
  const hover = useHover();
  const panes = useView((v) => v.panes);
  const compare = useView((v) => v.compare);
  const explorer = useExplorer();
  const box = useRef<HTMLDivElement>(null);
  // the maps show the same place at the same point of each, so the note is on both side by side
  if (!hover || (compare !== 'side' && hover.pane !== i)) return null;
  const rows = compare === 'swipe' ? [0, 1] : [i];
  const shapes = hover.info.shapes.map(({ overlay, properties }) => facts(overlay.hover!, properties)).filter((lines) => lines.length);
  if (!(shapes.length || rows.some((k) => hover.hits[k])) || explorer.options.components.HoverContent === null) return null;
  const [x, y] = hover.info.pixel;
  const w = box.current?.parentElement?.clientWidth ?? 1000;
  const h = box.current?.parentElement?.clientHeight ?? 1000;
  return (
    <div
      ref={box}
      role="status"
      data-testid={`note-${i}`}
      className="pointer-events-none absolute z-30 max-w-64 [@media(hover:none)]:hidden rounded-md border bg-popover px-2.5 py-1.5 text-popover-foreground shadow-md"
      style={{
        ...(x > w - 200 ? { right: w - x + 14 } : { left: x + 14 }),
        ...(y > h - 90 ? { bottom: h - y + 14 } : { top: y + 14 }),
      }}
    >
      {rows.map((k) => {
        const s = panes[k]?.drawn;
        const hit = hover.hits[k];
        if (!s) return null;
        return (
          <div key={k} className="flex items-start gap-2 not-first:mt-1">
            {rows.length > 1 && <Letter i={k} on={false} />}
            <div className="min-w-0">
              <HoverContent state={s} hit={hit} info={hover.info} pane={k} />
            </div>
          </div>
        );
      })}
      {shapes.map((lines, k) => (
        <div key={k} className="mt-1 border-t pt-1">
          <Facts lines={lines} />
        </div>
      ))}
    </div>
  );
}

/** Where the pointer is, in a line below the map. */
export function DefaultStatusBar() {
  const hover = useHover();
  const explorer = useExplorer();
  const crs = useView((v) => {
    const g = v.panes[v.active]?.grid;
    return !g ? undefined : v.mercator ? 'EPSG:3857' : g.crs.code;
  });
  const busy = useView((v) => v.panes.some((p) => p.asking || p.loading));
  const digits = explorer.viewport.crs.geographic ? 4 : 0;
  const { lonlat, coordinate } = hover?.info ?? {};
  return (
    <footer className="flex h-6 shrink-0 items-center gap-4 border-t px-3 text-xs text-muted-foreground tabular-nums">
      {busy && <Loader2Icon className="size-3 animate-spin" aria-hidden />}
      <span className="max-w-64 truncate" title="Coordinate system of the map">
        {crs}
      </span>
      {coordinate && !explorer.viewport.crs.geographic && (
        <span className="hidden sm:inline">{coordinate.map((c) => c.toFixed(digits)).join(', ')}</span>
      )}
      {lonlat && <span>{degrees(lonlat)}</span>}
    </footer>
  );
}

export const StatusBar = replaceable('StatusBar', DefaultStatusBar);
