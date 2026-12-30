import { useMemo, useState } from 'react';

import { lineText } from '@/components/chart';
import { readable, titleText } from '@/lib/labels';
import type { PlaceLine as Line } from '@/lib/places';

/** The height of a table's row, and how many are made beyond those in sight. */
const ROW = 29;
const BEYOND = 10;

/** The values as a table, of which only the rows in sight exist: daily data has tens of thousands. */
export function Values({ lines, title }: { lines: Line[]; title: string }) {
  const raw = lines[0]!.series.labels;
  const labels = useMemo(() => readable(raw), [raw]);
  const [first, setFirst] = useState(0);
  const from = Math.max(0, Math.min(first, labels.length - 1) - BEYOND);
  const to = Math.min(labels.length, first + 8 + BEYOND);
  const space = (rows: number) => rows > 0 && <tr aria-hidden style={{ height: rows * ROW }} />;
  return (
    <div className="max-h-56 overflow-auto rounded-md border" tabIndex={0} role="group" aria-label={`Table along ${title}`} onScroll={(e) => setFirst(Math.floor(e.currentTarget.scrollTop / ROW))}>
      <table className="w-full table-fixed text-sm tabular-nums" style={{ minWidth: `${(lines.length + 1) * 7}rem` }} aria-rowcount={labels.length + 1}>
        <thead className="sticky top-0 bg-muted text-left text-xs">
          <tr aria-rowindex={1}>
            <th className="px-2 py-1 font-medium">{title}</th>
            {lines.map((l) => (
              <th key={l.id} className="px-2 py-1 font-medium">
                {lines.length > 1 ? `${l.name}: ` : ''}
                {titleText(l.state.array!.title)}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {space(from)}
          {labels.slice(from, to).map((label, i) => (
            <tr key={from + i} aria-rowindex={from + i + 2} style={{ height: ROW }}>
              <td className="truncate border-t px-2" title={label}>
                {label}
              </td>
              {lines.map((l) => {
                const at = l.at[from + i]!;
                const t = at < 0 ? '–' : lineText(l, at);
                return (
                  <td key={l.id} className="truncate border-t px-2" title={t}>
                    {t}
                  </td>
                );
              })}
            </tr>
          ))}
          {space(labels.length - to)}
        </tbody>
      </table>
    </div>
  );
}
