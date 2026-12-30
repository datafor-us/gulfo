import { related, WEB_MERCATOR } from '@gulfo/map';
import { GridIcon, LayersIcon } from 'lucide-react';

import { Tip } from '@/components/tip';
import { Button } from '@/components/ui/button';
import {
  DropdownMenu, DropdownMenuCheckboxItem, DropdownMenuContent, DropdownMenuGroup, DropdownMenuLabel, DropdownMenuRadioGroup, DropdownMenuRadioItem, DropdownMenuSeparator, DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu';
import { useExplorer, useFeature, usePane, useView } from '@/lib/use';

/** What is around the data: the basemap, the map's CRS, and the grid. */
export function Layers() {
  const explorer = useExplorer();
  const basemap = useView((v) => v.basemap);
  const visible = useView((v) => v.overlays);
  const mercator = useView((v) => v.mercator);
  const inspect = useView((v) => v.inspect);
  const grid = usePane().grid;
  const canInspect = useFeature('inspect');
  const { overlays } = explorer.options;
  const basemaps = useFeature('basemaps') ? explorer.options.basemaps : [];
  const canProject = useFeature('projection');
  const parts = [basemaps.length && 'basemap', overlays.length && 'overlays', canProject && 'projection'].filter((x) => !!x) as string[];
  const all = parts.length > 1 ? `${parts.slice(0, -1).join(', ')} and ${parts.at(-1)}` : (parts[0] ?? '');
  const name = all.slice(0, 1).toUpperCase() + all.slice(1);
  if (!parts.length && !canInspect) return null;
  const located = !grid || related(grid.crs, WEB_MERCATOR);
  return (
    <div className="flex flex-col overflow-hidden rounded-lg border bg-background shadow-sm">
      {parts.length > 0 && (
        <DropdownMenu>
          <Tip text={name} side="left">
            <DropdownMenuTrigger
              render={
                <Button variant="ghost" size="icon" className="rounded-none" aria-label={name}>
                  <LayersIcon />
                </Button>
              }
            />
          </Tip>
          <DropdownMenuContent align="end" side="left" className="w-auto min-w-52">
            {basemaps.length > 0 && (
              <DropdownMenuGroup>
                <DropdownMenuLabel>Basemap</DropdownMenuLabel>
                <DropdownMenuRadioGroup value={basemap ?? ''} onValueChange={(v: string) => explorer.setBasemap(v || null)}>
                  {basemaps.map((b) => (
                    <DropdownMenuRadioItem key={b.id} value={b.id} disabled={!located}>
                      {b.title}
                    </DropdownMenuRadioItem>
                  ))}
                  <DropdownMenuRadioItem value="">None</DropdownMenuRadioItem>
                </DropdownMenuRadioGroup>
              </DropdownMenuGroup>
            )}
            {overlays.length > 0 && (
              <>
                {basemaps.length > 0 && <DropdownMenuSeparator />}
                <DropdownMenuGroup>
                  <DropdownMenuLabel>Overlays</DropdownMenuLabel>
                  {overlays.map((o) => (
                    <DropdownMenuCheckboxItem key={o.id} checked={visible.includes(o.id)} disabled={!located} closeOnClick={false} onCheckedChange={(on: boolean) => explorer.setOverlay(o.id, on)}>
                      {o.title}
                    </DropdownMenuCheckboxItem>
                  ))}
                </DropdownMenuGroup>
              </>
            )}
            {canProject && (
              <>
                {parts.length > 1 && <DropdownMenuSeparator />}
                <DropdownMenuGroup>
                  <DropdownMenuLabel>Projection</DropdownMenuLabel>
                  <DropdownMenuRadioGroup value={mercator ? 'web' : 'data'} onValueChange={(v: string) => explorer.setMercator(v === 'web')}>
                    <DropdownMenuRadioItem value="data">The data's{grid ? ` (${grid.crs.code.length > 24 ? 'custom' : grid.crs.code})` : ''}</DropdownMenuRadioItem>
                    <DropdownMenuRadioItem value="web" disabled={!located}>
                      Web Mercator
                    </DropdownMenuRadioItem>
                  </DropdownMenuRadioGroup>
                </DropdownMenuGroup>
              </>
            )}
          </DropdownMenuContent>
        </DropdownMenu>
      )}
      {canInspect && (
        <Tip text="Show the grid" side="left">
          <Button
            variant="ghost"
            size="icon"
            className="rounded-none border-0 not-first:border-t aria-pressed:bg-primary aria-pressed:text-primary-foreground"
            aria-label="Show the grid"
            aria-pressed={inspect}
            onClick={() => explorer.setInspect(!inspect)}
          >
            <GridIcon />
          </Button>
        </Tip>
      )}
    </div>
  );
}
