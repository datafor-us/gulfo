import type { Choice, Option, Scalar } from '@gulfo/client';
import { ChevronDownIcon, ChevronLeftIcon, ChevronRightIcon, InfoIcon, PauseIcon, PlayIcon } from 'lucide-react';
import { useEffect, useId, useMemo, useState } from 'react';

import { replaceable } from '@/components/custom';
import { Combobox } from '@/components/combobox';
import { Tip } from '@/components/tip';
import { Button } from '@/components/ui/button';
import { DropdownMenu, DropdownMenuContent, DropdownMenuRadioGroup, DropdownMenuRadioItem, DropdownMenuTrigger } from '@/components/ui/dropdown-menu';
import { Input } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { Slider } from '@/components/ui/slider';
import { Switch } from '@/components/ui/switch';
import { offered, same, titled, unitText } from '@/lib/labels';
import { useExplorer, useFeature, usePane, useView } from '@/lib/use';

/** The selectors: what there is to choose, in order, as the source tells it. */
export function DefaultChoices() {
  const { state } = usePane();
  if (!state) return null;
  const shown = state.choices.filter((c) => {
    if (c.stage !== 'dataset' && c.stage !== 'array') return true;
    // facets already say which dataset it is, when they leave one
    return offered(c).length > 1 || (c.stage === 'dataset' && !state.choices.some((x) => x.stage === 'facet'));
  });
  return (
    <div className="flex flex-col gap-4">
      {shown.map((c) => (
        <Row key={`${c.stage} ${c.key}`} choice={c} />
      ))}
    </div>
  );
}

export const Choices = replaceable('Choices', DefaultChoices);

function Row({ choice }: { choice: Choice }) {
  const explorer = useExplorer();
  const id = useId();
  const steps = choice.stage === 'dims' || (choice.stage === 'param' && choice.options);
  const opts = useMemo(() => offered(choice), [choice]);
  const name = titled(choice.long_name) + (choice.units ? ` (${unitText(choice.units)})` : '');
  const change = (v: Scalar | Scalar[]) => void explorer.choose(choice, v);
  return (
    <div className={choice.stage === 'param' || choice.stage === 'output' ? 'ml-1 border-l-2 pl-3' : undefined}>
      <div className="mb-1.5 flex min-h-5 items-center gap-1.5">
        <Label htmlFor={id} className="text-xs text-muted-foreground">
          {name}
        </Label>
        {choice.description && (
          <Tip text={choice.description}>
            <button type="button" aria-label={`About ${name}`} className="text-muted-foreground">
              <InfoIcon className="size-3.5" />
            </button>
          </Tip>
        )}
        {!!choice.tools?.length && (choice.tool || opts.length > 1) && <Tools choice={choice} />}
      </div>
      {choice.tool ? null : choice.multiple ? (
        <Combobox id={id} label={name} options={opts} value={choice.value} multiple onChange={change} className="w-full" />
      ) : steps && opts.length > 1 ? (
        <Steps id={id} name={name} choice={choice} opts={opts} onChange={change} />
      ) : choice.options ? (
        <Combobox id={id} label={name} options={opts} value={choice.value} onChange={change} className="w-full" />
      ) : (
        <Literal id={id} choice={choice} onChange={change} />
      )}
    </div>
  );
}

function Tools({ choice }: { choice: Choice }) {
  const explorer = useExplorer();
  const current = choice.tools!.find((t) => t.id === choice.tool);
  return (
    <DropdownMenu>
      <DropdownMenuTrigger
        render={
          <Button variant="ghost" size="sm" className="ml-auto h-5 max-w-44 gap-0.5 px-1.5 text-xs font-normal text-muted-foreground">
            <span className="truncate">{current ? (current.label ?? current.title) : 'Value'}</span>
            <ChevronDownIcon className="size-3 shrink-0" />
          </Button>
        }
      />
      <DropdownMenuContent align="end" className="w-auto min-w-44">
        <DropdownMenuRadioGroup value={choice.tool ?? ''} onValueChange={(v: string) => void explorer.useTool(choice, v || undefined)}>
          <DropdownMenuRadioItem value="">Value</DropdownMenuRadioItem>
          {choice.tools!.map((t) => (
            <DropdownMenuRadioItem key={t.id} value={t.id} title={t.description}>
              {t.label ?? t.title}
            </DropdownMenuRadioItem>
          ))}
        </DropdownMenuRadioGroup>
      </DropdownMenuContent>
    </DropdownMenu>
  );
}

const DAY = /^\d{4}-\d\d-\d\d$/;

/** A dimension's values: a list, buttons for the one before and after, and a slider when they have an order. */
function Steps({ id, name, choice, opts, onChange }: { id: string; name: string; choice: Choice; opts: Option[]; onChange(v: Scalar): void }) {
  const explorer = useExplorer();
  const playing = useView((v) => v.playing) === choice.key;
  const canPlay = useFeature('play') && choice.stage === 'dims';
  const at = opts.findIndex((o) => same(o.value, choice.value));
  const [dragged, setDragged] = useState<number>();
  useEffect(() => setDragged(undefined), [at]);
  const sorted = choice.sorted === true && opts.length > 2;
  const days = sorted && opts.length > 31 && DAY.test(opts[0]!.label);
  const step = (by: number) => {
    const o = opts[at + by];
    if (o) onChange(o.value);
  };
  const label = opts[dragged ?? at]?.label;

  const pickDay = (day: string) => {
    if (!day) return;
    // the day itself or the nearest after it
    const o = opts.find((x) => x.label >= day) ?? opts[opts.length - 1];
    if (o) onChange(o.value);
  };

  return (
    <div className="flex flex-col gap-2">
      <div className="flex items-center gap-1">
        {days ? (
          <Input
            id={id}
            type="date"
            aria-label={name}
            className="min-w-0 flex-1"
            value={label?.slice(0, 10) ?? ''}
            min={opts[0]?.label}
            max={opts[opts.length - 1]?.label}
            onChange={(e) => pickDay(e.target.value)}
          />
        ) : (
          <Combobox id={id} label={name} options={opts} value={dragged === undefined ? choice.value : opts[dragged]!.value} onChange={(v) => onChange(v as Scalar)} className="min-w-0 flex-1" />
        )}
        <Tip text="Previous">
          <Button variant="outline" size="icon" aria-label={`Previous ${name}`} disabled={at <= 0} onClick={() => step(-1)}>
            <ChevronLeftIcon />
          </Button>
        </Tip>
        <Tip text="Next">
          <Button variant="outline" size="icon" aria-label={`Next ${name}`} disabled={at < 0 || at >= opts.length - 1} onClick={() => step(1)}>
            <ChevronRightIcon />
          </Button>
        </Tip>
        {canPlay && sorted && (
          <Tip text={playing ? 'Pause' : 'Play'}>
            <Button
              variant={playing ? 'default' : 'outline'}
              size="icon"
              aria-label={playing ? 'Pause' : `Play ${name}`}
              onClick={() => (playing ? explorer.stop() : void explorer.play(choice.key))}
            >
              {playing ? <PauseIcon /> : <PlayIcon />}
            </Button>
          </Tip>
        )}
      </div>
      {sorted && (
        <div className="px-0.5 pt-1">
          <Slider
            aria-label={name}
            min={0}
            max={opts.length - 1}
            step={1}
            value={[dragged ?? Math.max(0, at)]}
            onValueChange={(v) => setDragged(Array.isArray(v) ? v[0] : (v as number))}
            onValueCommitted={(v) => {
              const i = Array.isArray(v) ? v[0] : (v as number);
              if (i !== at && opts[i]) onChange(opts[i].value);
              else setDragged(undefined);
            }}
          />
          <div className="mt-1.5 flex justify-between text-[11px] text-muted-foreground tabular-nums">
            <span>{opts[0]!.label}</span>
            {playing && <Pace />}
            <span>{opts[opts.length - 1]!.label}</span>
          </div>
        </div>
      )}
    </div>
  );
}

const PACES: [number, string][] = [
  [1600, '½×'],
  [800, '1×'],
  [400, '2×'],
  [200, '4×'],
];

function Pace() {
  const explorer = useExplorer();
  const pace = useView((v) => v.pace);
  const i = PACES.findIndex(([ms]) => ms === pace);
  const next = PACES[(i + 1) % PACES.length]!;
  return (
    <button type="button" className="underline-offset-2 hover:underline" onClick={() => explorer.setPace(next[0])} aria-label={`Speed ${PACES[i]?.[1]}; change to ${next[1]}`}>
      Speed {PACES[i]?.[1]}
    </button>
  );
}

/** A number, text or switch that a tool takes. */
function Literal({ id, choice, onChange }: { id: string; choice: Choice; onChange(v: Scalar): void }) {
  const [text, setText] = useState(String(choice.value ?? ''));
  useEffect(() => setText(String(choice.value ?? '')), [choice.value]);
  if (choice.kind === 'bool') return <Switch id={id} checked={choice.value === true} onCheckedChange={(v: boolean) => onChange(v)} />;
  const number = choice.kind === 'int' || choice.kind === 'float';
  const commit = () => {
    if (!number) return text !== choice.value && onChange(text);
    const [lo, hi] = [Number(choice.min ?? -Infinity), Number(choice.max ?? Infinity)];
    let x = Number(text);
    if (text.trim() === '' || !Number.isFinite(x)) return setText(String(choice.value));
    x = Math.min(hi, Math.max(lo, choice.kind === 'int' ? Math.round(x) : x));
    setText(String(x));
    if (x !== choice.value) onChange(x);
  };
  return (
    <Input
      id={id}
      inputMode={number ? 'decimal' : undefined}
      value={text}
      onChange={(e) => setText(e.target.value)}
      onBlur={commit}
      onKeyDown={(e) => e.key === 'Enter' && commit()}
    />
  );
}
