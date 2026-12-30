import { format, isMissing, shown, stored, type Color, type Display } from '@gulfo/client';
import { classOf, type Scale } from '@gulfo/map';
import { PaletteIcon } from 'lucide-react';
import { useEffect, useRef, useState } from 'react';

import { replaceable } from '@/components/custom';
import { Combobox } from '@/components/combobox';
import { Tip } from '@/components/tip';
import { Button } from '@/components/ui/button';
import { Input } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { Popover, PopoverContent, PopoverTrigger } from '@/components/ui/popover';
import { Slider } from '@/components/ui/slider';
import { Switch } from '@/components/ui/switch';
import { brief, titleText, unitText } from '@/lib/labels';
import { continuous, css, hex } from '@/lib/look';
import { ticks } from '@/lib/plot';
import { useExplorer, useFeature, useHover, usePane, useView } from '@/lib/use';

const CHECKS = 'repeating-conic-gradient(#8884 0 25%, transparent 0 50%) 0 0 / 8px 8px';

export function DefaultLegend() {
  const { drawn, scale, style } = usePane();
  const colors = useFeature('colors');
  if (!drawn?.array || !scale) return null;
  const { display = { scale: 1 } } = drawn;
  return (
    <section aria-label="Legend">
      <div className="mb-2 flex items-start gap-2">
        <h2 className="min-w-0 flex-1 text-sm font-medium break-words">{titleText(drawn.array.title)}</h2>
        {colors && <Colors />}
      </div>
      {scale.kind === 'ramp' ? <Bar scale={scale} display={display} /> : <Classes scale={scale} />}
      {style?.kind === 'stretch' && style.warning && <p className="mt-2 text-xs text-muted-foreground">{style.warning}</p>}
    </section>
  );
}

export const Legend = replaceable('Legend', DefaultLegend);

function Classes({ scale }: { scale: Extract<Scale, { kind: 'classes' }> }) {
  // classes that look alike are one to a reader
  const key = (e?: { label: string; color: Color }) => e && `${e.label} ${e.color.join()}`;
  const entries = [...new Map(scale.entries.map((e) => [key(e), e])).values()];
  const value = useHovered();
  const at = value === undefined ? undefined : key(scale.entries[classOf(scale, value)]);
  const list = useRef<HTMLUListElement>(null);
  // a long list scrolls to it, by itself: the rest of the page stays where it is
  useEffect(() => {
    const ul = list.current!;
    const li = ul.querySelector('[aria-current]')?.getBoundingClientRect();
    if (!li) return;
    const box = ul.getBoundingClientRect();
    if (li.top < box.top) ul.scrollTop -= box.top - li.top;
    else if (li.bottom > box.bottom) ul.scrollTop += li.bottom - box.bottom;
  }, [at]);
  return (
    <ul ref={list} className="-mx-1.5 flex max-h-72 flex-col overflow-y-auto text-sm">
      {entries.map((e) => (
        <li key={key(e)} aria-current={key(e) === at || undefined} className="group flex items-start gap-2 px-1.5 py-0.5">
          <span className="mt-0.5 size-4 shrink-0 rounded-sm border border-foreground/15 ring-foreground ring-offset-1 ring-offset-background group-aria-current:ring-2" style={{ background: `linear-gradient(${css(e.color)} 0 0), ${CHECKS}` }} />
          <span className="min-w-0 break-words">{e.label}</span>
        </li>
      ))}
    </ul>
  );
}

function Bar({ scale, display }: { scale: Extract<Scale, { kind: 'ramp' }>; display: Display }) {
  const { stops } = scale;
  if (stops.length < 1) return null;
  const [lo, hi] = [stops[0]![0], stops[stops.length - 1]![0]];
  const at = (v: number) => (hi > lo ? ((v - lo) / (hi - lo)) * 100 : 0);
  const [a, b] = [shown(display, lo), shown(display, hi)];
  const marks = ticks(Math.min(a, b), Math.max(a, b), 5).map((t) => ({ at: at(stored(display, t)), text: brief(t) }));
  const bar = `linear-gradient(to right, ${stops.map(([v, c]) => `${css(c)} ${at(v)}%`).join(', ')})`;
  return (
    <div className="px-1">
      <div className="relative">
        <div className="h-3.5 rounded-sm border border-foreground/15" style={{ background: `${bar}, ${CHECKS}` }} />
        <Marker at={at} />
      </div>
      <div className="relative mt-0.5 h-5 text-[11px] text-muted-foreground tabular-nums">
        {marks.map((m) => (
          <span key={m.text} className="absolute flex -translate-x-1/2 flex-col items-center" style={{ left: `${m.at}%` }}>
            <span className="h-1 w-px bg-foreground/40" />
            {m.text}
          </span>
        ))}
      </div>
    </div>
  );
}

/** The value under the pointer. */
function useHovered(): number | undefined {
  const hover = useHover();
  const active = useView((v) => v.active);
  const fill = usePane().drawn?.array?.fill_value;
  const v = hover?.hits[active]?.value;
  return v === undefined || v === null || isMissing(v, fill) ? undefined : Number(v);
}

/** Where the value under the pointer is. */
function Marker({ at }: { at(v: number): number }) {
  const v = useHovered();
  if (v === undefined) return null;
  const x = Math.min(100, Math.max(0, at(v)));
  return <div className="pointer-events-none absolute -inset-y-1 w-0.5 -translate-x-1/2 bg-foreground ring-1 ring-background" style={{ left: `${x}%` }} />;
}

function Swatch({ colors }: { colors: Color[] }) {
  return <span className="block h-4 w-full rounded-sm border border-foreground/15" style={{ background: `linear-gradient(to right, ${colors.map(css).join(', ')})` }} />;
}

function Colors() {
  const explorer = useExplorer();
  const opacity = useView((v) => v.opacity);
  const { named, look, style, scale, drawn } = usePane();
  const ramps = explorer.options.colorRamps;
  const changed = look.style || look.ramp || look.reverse || look.range;
  return (
    <Popover>
      <Tip text="Colors and opacity">
        <PopoverTrigger
          render={
            <Button variant="ghost" size="icon-sm" aria-label="Colors and opacity">
              <PaletteIcon />
            </Button>
          }
        />
      </Tip>
      <PopoverContent align="start" side="right" className="max-h-(--available-height) w-72 gap-4 overflow-y-auto p-3">
        {named.length > 0 && (
          <div className="flex flex-col gap-1.5">
            <Label className="text-xs text-muted-foreground">Style</Label>
            <Combobox
              label="Style"
              className="w-full"
              value={look.style ?? null}
              options={[{ value: null, label: 'Default', available: true }, ...named.map((n) => ({ value: n.name, label: n.title, available: true }))]}
              onChange={(v) => void explorer.setLook({ style: (v as string | null) ?? undefined, ramp: undefined, reverse: undefined, range: undefined, hold: undefined })}
            />
          </div>
        )}
        {continuous(style) && scale?.kind === 'ramp' && drawn && (
          <>
            <Range
              display={drawn.display ?? { scale: 1 }}
              ends={[scale.stops[0]![0], scale.stops[scale.stops.length - 1]![0]]}
              held={!!(look.range || look.hold)}
              onChange={(range) => void explorer.setLook({ range, hold: undefined })}
            />
            <div className="flex flex-col gap-1.5">
              <Label className="text-xs text-muted-foreground">Colors</Label>
              <div role="radiogroup" aria-label="Colors" className="grid grid-cols-2 gap-1">
                {[undefined, ...ramps].map((r) => (
                  <button
                    key={r?.id ?? ''}
                    type="button"
                    role="radio"
                    aria-checked={look.ramp === r?.id}
                    className="rounded-md p-1 text-left text-xs hover:bg-muted aria-checked:bg-muted aria-checked:ring-1 aria-checked:ring-foreground/40"
                    onClick={() => void explorer.setLook({ ramp: r?.id })}
                  >
                    {r ? <Swatch colors={r.colors.map(hex)} /> : <span className="grid h-4 place-items-center rounded-sm border border-dashed border-foreground/30" />}
                    {r?.title ?? "The data's own"}
                  </button>
                ))}
              </div>
            </div>
            <Label className="flex items-center justify-between text-sm font-normal">
              Reverse the colors
              <Switch checked={look.reverse ?? false} onCheckedChange={(v: boolean) => void explorer.setLook({ reverse: v || undefined })} />
            </Label>
          </>
        )}
        <div className="flex flex-col gap-3">
          <Label className="flex justify-between text-xs text-muted-foreground">
            Opacity <span className="tabular-nums">{Math.round(opacity * 100)}%</span>
          </Label>
          <Slider aria-label="Opacity" min={0} max={100} step={5} value={[Math.round(opacity * 100)]} onValueChange={(v) => explorer.setOpacity((Array.isArray(v) ? v[0] : (v as number)) / 100)} />
        </div>
        {changed && (
          <Button variant="outline" size="sm" onClick={() => void explorer.setLook({ style: undefined, ramp: undefined, reverse: undefined, range: undefined, hold: undefined })}>
            Back to the data's own colors
          </Button>
        )}
      </PopoverContent>
    </Popover>
  );
}

function Range({ ends, display, held, onChange }: { ends: [number, number]; display: Display; held: boolean; onChange(r: [number, number] | undefined): void }) {
  const texts = ends.map((e) => brief(Number(format({ ...display, decimals: undefined }, e)))) as [string, string];
  const [lo, setLo] = useState(texts[0]);
  const [hi, setHi] = useState(texts[1]);
  useEffect(() => {
    setLo(texts[0]);
    setHi(texts[1]);
  }, [texts[0], texts[1]]);
  const [a, b] = [Number(lo), Number(hi)];
  const good = lo.trim() !== '' && hi.trim() !== '' && Number.isFinite(a) && Number.isFinite(b) && a !== b;
  const commit = () => {
    if (!good || (lo === texts[0] && hi === texts[1])) return;
    // what wasn't changed stays as exact as it was
    const p = lo === texts[0] ? ends[0] : stored(display, a);
    const q = hi === texts[1] ? ends[1] : stored(display, b);
    if (p !== q) onChange(p < q ? [p, q] : [q, p]);
  };
  const field = (value: string, set: (t: string) => void, label: string) => (
    <Input
      aria-label={label}
      aria-invalid={!good}
      inputMode="decimal"
      className="tabular-nums"
      value={value}
      onChange={(e) => set(e.target.value)}
      onBlur={commit}
      onKeyDown={(e) => e.key === 'Enter' && commit()}
    />
  );
  return (
    <div className="flex flex-col gap-1.5">
      <Label className="text-xs text-muted-foreground">Range{display.units ? ` (${unitText(display.units)})` : ''}</Label>
      <div className="flex items-center gap-2">
        {field(lo, setLo, 'Lowest')}
        <span className="text-muted-foreground">to</span>
        {field(hi, setHi, 'Highest')}
      </div>
      {held && (
        <Button variant="link" size="sm" className="h-auto justify-start p-0 text-xs" onClick={() => onChange(undefined)}>
          Fit to this map
        </Button>
      )}
    </div>
  );
}
