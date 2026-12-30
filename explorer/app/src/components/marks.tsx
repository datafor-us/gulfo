// What tells maps and places apart, on the map and beside values and lines.

import { cn } from 'cn';

import { LETTERS } from '@/lib/labels';

/** The letter of a map that is compared. */
export function Letter({ i, on }: { i: number; on: boolean }) {
  return <span className={cn('grid size-4.5 shrink-0 place-items-center rounded text-[11px] font-semibold', on ? 'bg-primary text-primary-foreground' : 'bg-muted text-muted-foreground')}>{LETTERS[i]}</span>;
}

/** The mark of a place, as it is on the map. */
export function Badge({ slot, title }: { slot: number; title?: string }) {
  return (
    <span className="grid size-5 shrink-0 place-items-center rounded-full border-3 bg-background text-[11px] leading-none font-semibold tabular-nums" style={{ borderColor: `var(--series-${slot + 1})` }} title={title}>
      {slot + 1}
    </span>
  );
}
