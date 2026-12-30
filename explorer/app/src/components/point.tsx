import { ChartSplineIcon, TableIcon, XIcon } from 'lucide-react';
import { useMemo, useState } from 'react';

import { Chart } from '@/components/chart';
import { Combobox } from '@/components/combobox';
import { replaceable } from '@/components/custom';
import { Guard } from '@/components/guard';
import { Badge, Letter } from '@/components/marks';
import { Values } from '@/components/table';
import { Tip } from '@/components/tip';
import { Button } from '@/components/ui/button';
import { Tabs, TabsList, TabsTrigger } from '@/components/ui/tabs';
import type { Pin } from '@/lib/explorer';
import { degrees } from '@/lib/labels';
import { distinct, usePlaceSeries, usePlaceValues } from '@/lib/places';
import { useExplorer, useFeature, useView } from '@/lib/use';

/** What is known of the places that were chosen: exact values, and how they go along a dimension. */
export function DefaultPointPanel() {
  const explorer = useExplorer();
  const pins = useView((v) => v.pins);
  const compared = useView((v) => v.panes.length > 1);
  const panel = useView((v) => v.panel);
  const values = usePlaceValues();
  const chart = useFeature('chart');
  const canTable = useFeature('table');
  const [table, setTable] = useState(false);
  const several = pins.length > 1;
  const [first] = pins;

  const own = explorer.options.panels.filter((p) => p.position !== 'sidebar');
  const tabs = [...(chart ? [{ id: 'chart', title: 'Chart' }] : []), ...own];
  const tab = (tabs.find((t) => t.id === panel) ?? tabs[0])?.id;
  const Own = own.find((p) => p.id === tab)?.component;
  const canChart = useView((v) => (v.panes[v.active]?.drawn ?? v.panes.find((p) => p.drawn)?.drawn)?.choices.some((c) => c.stage === 'dims' && !c.tool && (c.options?.length ?? 0) > 1));

  return (
    <section aria-label="Values at a place" className="flex max-h-[45%] shrink-0 flex-col gap-2 overflow-y-auto border-t bg-background p-3 max-md:fixed max-md:inset-x-0 max-md:bottom-0 max-md:z-20 max-md:max-h-[55dvh] max-md:shadow-[0_-4px_16px_#0003]">
      <div className="flex items-start gap-x-4 max-md:flex-wrap-reverse">
        <ul aria-label="Places" className="flex min-w-0 flex-wrap items-start gap-x-6 gap-y-2">
          {pins.map((pin) => (
            <li key={pin.slot} data-testid={`place-${pin.slot + 1}`} className="flex items-start gap-2">
              {several && <Badge slot={pin.slot} title={placeOf(pin)} />}
              {values.map(
                (v) =>
                  v.pin.slot === pin.slot && (
                    <div key={v.pane} className="flex items-start gap-2" data-testid={`exact-${v.pane}`}>
                      {compared && <Letter i={v.pane} on={false} />}
                      <div>
                        <div className="font-medium tabular-nums">{v.text}</div>
                        <div className="text-xs text-muted-foreground tabular-nums">{v.placeText}</div>
                      </div>
                    </div>
                  ),
              )}
              {several && (
                <button type="button" className="mt-0.5 rounded-sm text-muted-foreground hover:text-foreground" aria-label={`Remove place ${pin.slot + 1}`} onClick={() => explorer.unpin(pin.slot)}>
                  <XIcon className="size-3.5" />
                </button>
              )}
            </li>
          ))}
        </ul>
        <div className="ml-auto flex shrink-0 items-center gap-1">
          {!several && first && <span className="mr-2 text-xs text-muted-foreground tabular-nums">{placeOf(first)}</span>}
          {several && pins.length >= explorer.mostPins && <span className="mr-2 text-xs text-muted-foreground">{pins.length} places at most: remove one to add another</span>}
          {tab === 'chart' && canChart && canTable && (
            <Tip text={table ? 'Chart' : 'Table'}>
              <Button variant="ghost" size="icon-sm" aria-label={table ? 'Show a chart' : 'Show a table'} onClick={() => setTable(!table)}>
                {table ? <ChartSplineIcon /> : <TableIcon />}
              </Button>
            </Tip>
          )}
          <Button variant="outline" size="sm" onClick={() => explorer.unpin()}>
            <XIcon /> {several ? `Clear all ${pins.length}` : 'Clear'}
          </Button>
        </div>
      </div>
      {own.length > 0 && tabs.length > 1 && (
        <Tabs value={tab} onValueChange={(id: string) => explorer.setPanel(id === tabs[0]!.id ? undefined : id)}>
          <TabsList aria-label="Panels" className="max-w-full justify-start overflow-x-auto">
            {tabs.map((t) => (
              <TabsTrigger key={t.id} value={t.id} className="flex-none px-3">
                {t.title}
              </TabsTrigger>
            ))}
          </TabsList>
        </Tabs>
      )}
      {tab === 'chart' && canChart && pins.some((p) => p.hits.some(Boolean)) && <Along table={table} />}
      {Own && (
        <Guard key={tab} what={tabs.find((t) => t.id === tab)!.title} reset={pins}>
          <Own />
        </Guard>
      )}
    </section>
  );
}

export const PointPanel = replaceable('PointPanel', DefaultPointPanel);

const placeOf = (p: Pin) => (p.crs ? p.at.join(', ') : degrees(p.at));

/** The values along a dimension that can be chosen, as a chart or a table. */
function Along({ table }: { table: boolean }) {
  const [chosen, choose] = useState<string>();
  const { dims, dim, lines, current, loading, error } = usePlaceSeries(chosen);
  const drawn = useMemo(() => distinct(lines), [lines]);
  if (!dim) return null;
  const { title, sorted } = dim;
  return (
    <>
      {dims.length > 1 && (
        <label className="flex items-center gap-2 text-xs text-muted-foreground">
          Along
          <Combobox label="Along" className="h-7 max-w-56 text-foreground" value={dim.key} options={dims.map((d) => ({ value: d.key, label: d.title, available: true }))} onChange={(v) => choose(v as string)} />
        </label>
      )}
      {error ? (
        <p className="text-sm text-destructive">{error}</p>
      ) : lines.length ? (
        <div className={loading ? 'opacity-60' : undefined}>
          {table ? <Values lines={lines} title={title} /> : <Chart key={dim.key} lines={drawn} dim={dim.key} title={title} sorted={sorted} current={current} />}
        </div>
      ) : loading ? (
        <div className="h-40 animate-pulse rounded-md bg-muted" />
      ) : (
        <p className="text-sm text-muted-foreground">Zoom in to choose one cell.</p>
      )}
    </>
  );
}
