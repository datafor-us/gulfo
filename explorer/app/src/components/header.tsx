import type { Theme } from '@/lib/use';
import { CodeIcon, Columns2Icon, FolderOpenIcon, InfoIcon, MonitorIcon, MoonIcon, SquareSplitHorizontalIcon, SquareIcon, SunIcon } from 'lucide-react';
import { useState } from 'react';

import { HeaderItems, replaceable } from '@/components/custom';
import { Tip } from '@/components/tip';
import { UseThis } from '@/components/use-this';
import { Examples, OpenForm } from '@/components/welcome';
import { Button } from '@/components/ui/button';
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from '@/components/ui/dialog';
import { DropdownMenu, DropdownMenuContent, DropdownMenuRadioGroup, DropdownMenuRadioItem, DropdownMenuTrigger } from '@/components/ui/dropdown-menu';
import type { Compare } from '@/lib/hash';
import { useExplorer, useFeature, usePane, useView } from '@/lib/use';

export interface HeaderProps {
  theme: Theme;
  setTheme(t: Theme): void;
  details: boolean;
  setDetails(on: boolean): void;
}

const THEMES = { system: ["The system's", MonitorIcon], light: ['Light', SunIcon], dark: ['Dark', MoonIcon] } as const;
const COMPARE = { off: ['One map', SquareIcon], side: ['Side by side', Columns2Icon], swipe: ['Swipe', SquareSplitHorizontalIcon] } as const;

export function DefaultHeader({ theme, setTheme, details, setDetails }: HeaderProps) {
  const explorer = useExplorer();
  const { options } = explorer;
  const opened = useView((v) => v.opened);
  const examples = useView((v) => v.examples);
  const compare = useView((v) => v.compare);
  const ready = usePane().state?.read;
  const [open, setOpen] = useState(false);
  const [using, setUsing] = useState(false);
  const can = { open: useFeature('open'), compare: useFeature('compare'), details: useFeature('details'), use: useFeature('use'), theme: useFeature('theme') };
  const ThemeIcon = THEMES[theme][1];
  const CompareIcon = compare === 'off' ? Columns2Icon : COMPARE[compare][1];
  return (
    <header className="flex h-12 shrink-0 items-center gap-1 border-b px-3">
      <div className="mr-auto flex min-w-0 items-center gap-2">
        {options.logo && <img src={options.logo} alt="" className="h-7 max-w-32" />}
        <h1 className="shrink-0 text-sm font-semibold max-md:data-opened:hidden" data-opened={opened && ''}>
          {options.title}
        </h1>
        {opened && (
          <>
            <span className="text-muted-foreground/50 max-md:hidden">/</span>
            <span className="truncate text-sm" title={opened.url ?? 'Files on this computer'}>
              {opened.title}
            </span>
          </>
        )}
      </div>
      {opened && (can.open || examples.length > 1) && (
        <Tool label="Open other data" text="Open" icon={<FolderOpenIcon />} onClick={() => setOpen(true)} />
      )}
      {opened && can.compare && (
        <DropdownMenu>
          <DropdownMenuTrigger
            render={
              <Button variant={compare === 'off' ? 'ghost' : 'secondary'} size="sm" aria-label="Compare" disabled={!ready}>
                <CompareIcon /> <span className="max-lg:hidden">Compare</span>
              </Button>
            }
          />
          <DropdownMenuContent align="end" className="w-auto min-w-40">
            <DropdownMenuRadioGroup value={compare} onValueChange={(v: Compare) => explorer.setCompare(v)}>
              {(Object.keys(COMPARE) as Compare[]).map((k) => (
                <DropdownMenuRadioItem key={k} value={k}>
                  {COMPARE[k][0]}
                </DropdownMenuRadioItem>
              ))}
            </DropdownMenuRadioGroup>
          </DropdownMenuContent>
        </DropdownMenu>
      )}
      {opened && can.use && <Tool label="Use this data" text="Use this data" icon={<CodeIcon />} disabled={!ready} onClick={() => setUsing(true)} />}
      {opened && can.details && <Tool label="Details" text="Details" icon={<InfoIcon />} pressed={details} onClick={() => setDetails(!details)} />}
      <HeaderItems />
      {can.theme && (
        <DropdownMenu>
          <Tip text="Theme">
            <DropdownMenuTrigger
              render={
                <Button variant="ghost" size="icon-sm" aria-label="Theme">
                  <ThemeIcon />
                </Button>
              }
            />
          </Tip>
          <DropdownMenuContent align="end" className="w-auto min-w-36">
            <DropdownMenuRadioGroup value={theme} onValueChange={(v: Theme) => setTheme(v)}>
              {(Object.keys(THEMES) as Theme[]).map((k) => (
                <DropdownMenuRadioItem key={k} value={k}>
                  {THEMES[k][0]}
                </DropdownMenuRadioItem>
              ))}
            </DropdownMenuRadioGroup>
          </DropdownMenuContent>
        </DropdownMenu>
      )}
      <Dialog open={open} onOpenChange={(o: boolean) => setOpen(o)}>
        <DialogContent className="max-h-[calc(100dvh-2rem)] overflow-y-auto sm:max-w-xl">
          <DialogHeader>
            <DialogTitle>Open data</DialogTitle>
            <DialogDescription>{can.open ? 'A Gulfo server, library, collection, analysis or file.' : 'Choose what to see.'}</DialogDescription>
          </DialogHeader>
          {can.open && <OpenForm onOpen={() => setOpen(false)} />}
          <Examples title={can.open ? 'Or see an example' : 'Data'} onOpen={() => setOpen(false)} />
        </DialogContent>
      </Dialog>
      {using && <UseThis close={() => setUsing(false)} />}
    </header>
  );
}

export const Header = replaceable('Header', DefaultHeader);

function Tool({ label, text, icon, pressed, disabled, onClick }: { label: string; text: string; icon: React.ReactNode; pressed?: boolean; disabled?: boolean; onClick(): void }) {
  return (
    <Button variant={pressed ? 'secondary' : 'ghost'} size="sm" aria-label={label} aria-pressed={pressed} disabled={disabled} onClick={onClick}>
      {icon} <span className="max-lg:hidden">{text}</span>
    </Button>
  );
}
