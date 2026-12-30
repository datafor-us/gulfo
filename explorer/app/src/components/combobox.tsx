import type { Option, Scalar } from '@gulfo/client';
import { cn } from 'cn';
import { CheckIcon, ChevronsUpDownIcon } from 'lucide-react';
import { useMemo, useRef, useState } from 'react';

import { Button } from '@/components/ui/button';
import { Command, CommandEmpty, CommandInput, CommandItem, CommandList } from '@/components/ui/command';
import { Popover, PopoverContent, PopoverTrigger } from '@/components/ui/popover';
import { count, same } from '@/lib/labels';

/** Rows made at once: a list of thousands of days is searched, not scrolled. */
const MOST = 200;

interface Props {
  id?: string;
  label: string;
  options: Option[];
  value: Scalar | Scalar[];
  /** Whether several may be chosen; `value` is a list then. */
  multiple?: boolean;
  onChange(value: Scalar | Scalar[]): void;
  className?: string;
}

/** A list to choose from, with a search field when it's long. It is off when there is one thing to choose. */
export function Combobox({ id, label, options, value, multiple, onChange, className }: Props) {
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState('');
  const chosen = (v: Scalar) => (Array.isArray(value) ? value.some((x) => same(x, v)) : same(v, value));
  const current = options.filter((o) => chosen(o.value));
  const text = Array.isArray(value)
    ? current.length === options.length
      ? 'All'
      : current.length > 2
        ? `${count(current.length)} of ${count(options.length)}`
        : current.map((o) => o.label).join(', ')
    : (current[0]?.label ?? (value === null || value === undefined ? 'Choose…' : String(value)));

  const { rows, more } = useMemo(() => {
    const words = query.toLowerCase().split(/\s+/).filter(Boolean);
    const found = options
      .map((o, i) => ({ o, i }))
      .filter(({ o }) => words.every((w) => `${o.label} ${o.group ?? ''} ${o.description ?? ''}`.toLowerCase().includes(w)));
    if (found.length <= MOST) return { rows: found, more: 0 };
    // those about the current one, when nothing is searched for
    const at = words.length ? 0 : Math.max(0, options.findIndex((o) => chosen(o.value)) - 20);
    return { rows: found.slice(at, at + MOST), more: found.length - MOST };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [options, query, value]);

  const list = useRef<HTMLDivElement>(null);
  const pick = (v: Scalar) => {
    if (Array.isArray(value)) {
      const next = options.map((o) => o.value).filter((x) => (same(x, v) ? !chosen(v) : chosen(x)));
      if (next.length) onChange(next);
    } else {
      setOpen(false);
      if (!same(v, value)) onChange(v);
    }
  };
  let group: string | undefined;

  return (
    <Popover
      open={open}
      onOpenChange={(o) => {
        setOpen(o);
        setQuery('');
        if (o) requestAnimationFrame(() => list.current?.querySelector('[data-checked=true]')?.scrollIntoView({ block: 'center' }));
      }}
    >
      <PopoverTrigger
        render={
          <Button
            id={id}
            variant="outline"
            // what can't be changed is still there to be read
            className={cn('min-w-0 justify-between gap-1 font-normal disabled:bg-muted disabled:text-muted-foreground disabled:opacity-100', className)}
            disabled={options.length < 2}
            aria-label={`${label}: ${text}`}
          >
            <span className="truncate">{text}</span>
            {options.length > 1 && <ChevronsUpDownIcon className="shrink-0 opacity-50" />}
          </Button>
        }
      />
      <PopoverContent align="start" className="w-(--anchor-width) max-w-[90vw] min-w-56 p-0">
        <Command shouldFilter={false} loop defaultValue={String(options.findIndex((o) => chosen(o.value)))}>
          {options.length > 7 && <CommandInput placeholder="Search…" value={query} onValueChange={setQuery} />}
          <CommandList ref={list} aria-label={label}>
            <CommandEmpty>Nothing matches.</CommandEmpty>
            {rows.flatMap(({ o, i }) => {
              const head = o.group !== undefined && o.group !== group ? o.group : undefined;
              group = o.group;
              return [
                head !== undefined && (
                  <div key={`g${i}`} role="presentation" className="px-2 pt-2 pb-1 text-xs font-medium text-muted-foreground">
                    {head}
                  </div>
                ),
                <CommandItem
                  key={i}
                  value={String(i)}
                  data-checked={!multiple && chosen(o.value)}
                  onSelect={() => pick(o.value)}
                >
                  {multiple && (
                    <span className={cn('grid size-4 place-items-center rounded border', chosen(o.value) && 'border-primary bg-primary')}>
                      {chosen(o.value) && <CheckIcon className="size-3! text-primary-foreground!" />}
                    </span>
                  )}
                  <span className="min-w-0">
                    <span className="block break-words">{o.label}</span>
                    {o.description && <span className="block text-xs break-words text-muted-foreground">{o.description}</span>}
                  </span>
                </CommandItem>,
              ];
            })}
            {more > 0 && <p className="px-2 py-1.5 text-xs text-muted-foreground">{count(more)} more: search to find them</p>}
          </CommandList>
        </Command>
      </PopoverContent>
    </Popover>
  );
}
