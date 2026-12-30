import { isMissing, type Scalar } from '@gulfo/client';
import { useLayoutEffect, useMemo, useRef, useState } from 'react';

import { Badge, Letter } from '@/components/marks';
import { replaceable } from '@/components/custom';
import { brief, options, readable, same, titleText, unitText, valueText } from '@/lib/labels';
import type { PlaceLine as Line } from '@/lib/places';
import { has, path, ticks } from '@/lib/plot';
import { useExplorer } from '@/lib/use';

const missing = (l: Line, k: number) => isMissing(l.series.data[k]!, l.state.array!.fill_value);
export const lineText = (l: Line, k: number) => valueText(l.state, { at: [], level: 0, value: missing(l, k) ? null : (l.series.data[k] as number) });

const H = 168;
const TOP = 10;
const BOTTOM = 22;
const RIGHT = 14;

export interface ChartProps {
  /** A line for each place, on each map. */
  lines: Line[];
  /** The dimension they go along: its key, its name, and whether its values have an order. */
  dim: string;
  title: string;
  sorted: boolean;
  /** The value of the dimension that the map shows. */
  current?: Scalar;
}

/** Values in the units shown, by the place in the first line; NaN where there are none. */
interface Track {
  line: Line;
  y: Float64Array;
}

export function DefaultChart(props: ChartProps) {
  const { lines, title } = props;
  const lead = lines[0]!;
  const { tracks, lo, hi } = useMemo(() => {
    let [lo, hi] = [Infinity, -Infinity];
    const tracks = lines.map((line): Track => {
      const y = Float64Array.from(line.at, (j) => line.numbers[j] ?? NaN);
      for (const v of y) {
        if (v < lo) lo = v;
        if (v > hi) hi = v;
      }
      return { line, y };
    });
    return { tracks, lo, hi };
  }, [lines]);
  if (lead.state.style?.kind === 'categories') {
    // the numbers of classes have no height
    const strips = lines.filter((l) => l.state.style?.kind === 'categories');
    return strips.length > 1 ? <Strips lines={strips} title={title} current={props.current} /> : <Strip line={lead} title={title} current={props.current} />;
  }
  if (lo > hi) return <p className="text-sm text-muted-foreground">There is no data here along {title.toLowerCase()}.</p>;
  return <Plot {...props} tracks={tracks} least={lo} most={hi} />;
}

export const Chart = replaceable('Chart', DefaultChart);

function Plot({ lines, tracks, least, most, dim, title, sorted, current }: ChartProps & { tracks: Track[]; least: number; most: number }) {
  const explorer = useExplorer();
  const box = useRef<HTMLDivElement>(null);
  const [width, setWidth] = useState(600);
  const [over, setOver] = useState<number>();
  useLayoutEffect(() => {
    const o = new ResizeObserver(([e]) => setWidth(e!.contentRect.width));
    o.observe(box.current!);
    return () => o.disconnect();
  }, []);

  const lead = lines[0]!;
  const { labels: raw, values } = lead.series;
  const labels = useMemo(() => readable(raw), [raw]);
  const n = values.length;
  const now = useMemo(() => values.findIndex((v) => same(v, current)), [values, current]);

  // everything but what follows the pointer
  const { X, Y, bar, frame, drawing } = useMemo(() => {
    let [lo, hi] = [least, most];
    // bars start from zero
    if (!sorted) [lo, hi] = [Math.min(0, lo), Math.max(0, hi)];
    if (lo === hi) [lo, hi] = [lo - (Math.abs(lo) * 0.05 || 1), hi + (Math.abs(hi) * 0.05 || 1)];
    const marks = ticks(lo, hi, 4);
    const step = marks.length > 1 ? marks[1]! - marks[0]! : hi - lo;
    if (marks.length) {
      if (marks[0]! > lo + step * 1e-6) marks.unshift(Number((marks[0]! - step).toPrecision(12)));
      if (marks[marks.length - 1]! < hi - step * 1e-6) marks.push(Number((marks[marks.length - 1]! + step).toPrecision(12)));
      [lo, hi] = [marks[0]!, marks[marks.length - 1]!];
    }
    const left = Math.max(0, ...marks.map((m) => brief(m).length)) * 7 + 10;
    const inner = Math.max(1, width - left - RIGHT);
    // years and numbers are as far apart as they are; the rest one step each
    const numeric = sorted && values.every((v) => typeof v === 'number');
    const [a, b] = numeric ? [values[0] as number, values[n - 1] as number] : [0, 0];
    const X = Float64Array.from(values, (v, k) => {
      const p = n < 2 ? 0.5 : numeric ? ((v as number) - a) / (b - a || 1) : sorted ? k / (n - 1) : (k + 0.5) / n;
      return left + p * inner;
    });
    const Y = (v: number) => TOP + (1 - (v - lo) / (hi - lo)) * (H - TOP - BOTTOM);
    const bar = Math.min(24 * tracks.length, (inner / n) * (tracks.length > 2 ? 0.8 : 0.6));
    // as many labels as fit, the first and last among them
    const wide = labels.reduce((m, l) => Math.max(m, l.length), 0) * 6.5 + 14;
    const every = Math.ceil((n - 1) / Math.max(1, Math.floor(inner / wide))) || 1;
    const named: { k: number; anchor: 'start' | 'middle' | 'end' }[] = [];
    let end = -Infinity;
    for (let k = 0; k < n; k += every) {
      const size = labels[k]!.length * 6.5;
      const anchor = !sorted ? 'middle' : k === 0 ? 'start' : X[k]! > width - RIGHT - size / 2 ? 'end' : 'middle';
      const start = X[k]! - { start: 0, middle: size / 2, end: size }[anchor];
      if (start < end) continue;
      named.push({ k, anchor });
      end = start + size + 7;
    }

    const frame = (
      <>
        {marks.map((m) => (
          <g key={m}>
            <line x1={left} x2={width - RIGHT} y1={Y(m)} y2={Y(m)} className="stroke-foreground/10" />
            <text x={left - 6} y={Y(m)} dy="0.32em" textAnchor="end" className="fill-muted-foreground">
              {brief(m)}
            </text>
          </g>
        ))}
        {named.map(({ k, anchor }) => (
          <text key={k} x={X[k]} y={H - 6} textAnchor={anchor} className="fill-muted-foreground">
            {labels[k]}
          </text>
        ))}
      </>
    );
    const dense = n > inner;
    const drawing = tracks.map(({ line, y }, s) => {
      const { color, id } = line;
      const all = Array.from(y.keys());
      if (sorted) {
        // points with no line to them, or all when there are few
        const dots = dense ? [] : all.filter((k) => has(y, k) && (n <= 24 || (!has(y, k - 1) && !has(y, k + 1))));
        return (
          <g key={id}>
            <path d={path(y, X, Y, dense)} fill="none" strokeWidth={2} strokeDasharray={line.second ? '2 5' : undefined} strokeLinejoin="round" strokeLinecap="round" style={{ stroke: color }} />
            {dots.map((k) => (
              <circle key={k} cx={X[k]} cy={Y(y[k]!)} r={4} strokeWidth={2} className="stroke-background" style={{ fill: color }} />
            ))}
          </g>
        );
      }
      const w = bar / tracks.length - (tracks.length > 1 ? 1 : 0);
      return (
        <g key={id} opacity={line.second ? 0.55 : undefined}>
          {all.map((k) => {
            if (!has(y, k)) return null;
            const [t, b] = [Y(Math.max(0, y[k]!)), Y(Math.min(0, y[k]!))];
            return <rect key={k} x={X[k]! - bar / 2 + s * (w + 1)} width={Math.max(1, w)} y={t} height={Math.max(1, b - t)} rx={2} style={{ fill: color }} />;
          })}
        </g>
      );
    });
    return { X, Y, bar, frame, drawing };
  }, [least, most, sorted, width, values, labels, n, tracks]);

  const units = lead.state.display?.units;
  const near = (clientX: number) => {
    const x = clientX - box.current!.getBoundingClientRect().left;
    let best = 0;
    for (let k = 1; k < n; k++) if (Math.abs(X[k]! - x) < Math.abs(X[best]! - x)) best = k;
    return best;
  };
  const choose = (k: number) => {
    const c = explorer.view.value.panes[explorer.view.value.active]?.state?.choices.find((x) => x.stage === 'dims' && x.key === dim);
    if (c && options(c).some((o) => o.available && same(o.value, values[k]))) void explorer.choose(c, values[k]!);
  };
  const dot = (k: number, r: number) =>
    tracks.map(({ line, y }) =>
      has(y, k) ? <circle key={`${line.id} ${r}`} cx={X[k]} cy={Y(y[k]!)} r={r} strokeWidth={2} className="stroke-background" style={{ fill: line.color }} /> : null,
    );

  return (
    <div>
      <div className="mb-1 flex flex-wrap items-center gap-4 text-xs text-muted-foreground">
        <span>
          {titleText(lead.state.array!.title)}
          {units && !lead.state.array!.title.includes(`(${units})`) ? ` (${unitText(units)})` : ''}
        </span>
        {/* the colors of places are in the list of places */}
        {(lines.length > 1 && lead.slot === undefined ? lines : lines.some((l) => l.second) ? KEY : []).map((l) => (
          <span key={l.name} className="flex items-center gap-1.5">
            <Stroke {...l} /> {l.name}
          </span>
        ))}
      </div>
      <div
        ref={box}
        className="relative cursor-pointer outline-none focus-visible:ring-2"
        tabIndex={0}
        role="group"
        aria-label={`Chart along ${title}. Arrow keys read values.`}
        onPointerMove={(e) => setOver(near(e.clientX))}
        onPointerLeave={() => setOver(undefined)}
        onBlur={() => setOver(undefined)}
        onClick={(e) => choose(near(e.clientX))}
        onKeyDown={(e) => {
          const by = { ArrowLeft: -1, ArrowRight: 1 }[e.key];
          if (by) setOver((k) => Math.min(n - 1, Math.max(0, (k ?? Math.max(0, now)) + by)));
          if (e.key === 'Enter' && over !== undefined) choose(over);
        }}
      >
        <svg width={width} height={H} className="block text-[11px] tabular-nums">
          {frame}
          {sorted && now >= 0 && <line x1={X[now]} x2={X[now]} y1={TOP} y2={H - BOTTOM} className="stroke-foreground/35" />}
          {over !== undefined &&
            (sorted ? (
              <line x1={X[over]} x2={X[over]} y1={TOP} y2={H - BOTTOM} className="stroke-foreground/60" />
            ) : (
              <rect x={X[over]! - bar / 2 - 4} width={bar + 8} y={TOP} height={H - TOP - BOTTOM} rx={2} className="fill-foreground/10" />
            ))}
          {drawing}
          {sorted && now >= 0 && dot(now, 5)}
          {sorted && over !== undefined && dot(over, 5.5)}
        </svg>
        {over !== undefined && (
          <div
            role="status"
            className="pointer-events-none absolute top-1 z-10 rounded-md border bg-popover px-2 py-1 text-xs whitespace-nowrap shadow-md"
            style={X[over]! > width / 2 ? { right: width - X[over]! + 10 } : { left: X[over]! + 10 }}
          >
            <div className={lines.some((l) => l.second) ? 'grid grid-cols-2 gap-x-4' : undefined}>
              {lines.map((l) => {
                const j = l.at[over]!;
                return (
                  <div key={l.id} className="flex items-center gap-1.5" style={l.slot === undefined ? undefined : { gridColumn: l.pane + 1 }}>
                    {lines.length > 1 && <Stroke {...l} />}
                    <span className="text-sm leading-tight font-medium tabular-nums">{j < 0 ? '–' : lineText(l, j)}</span>
                    {lines.length > 1 && <span className="text-muted-foreground">{l.name}</span>}
                  </div>
                );
              })}
            </div>
            <div className="text-muted-foreground">{labels[over]}</div>
          </div>
        )}
      </div>
    </div>
  );
}

/** What the second map's lines look like beside the first's, whatever their color. */
const KEY = [
  { name: 'A', color: 'currentColor', second: false },
  { name: 'B', color: 'currentColor', second: true },
];

function Stroke({ color, second }: { color: string; second: boolean }) {
  return (
    <svg width={16} height={4} aria-hidden className="shrink-0">
      <line x1={1} x2={15} y1={2} y2={2} strokeWidth={2} strokeLinecap="round" strokeDasharray={second ? '1 4' : undefined} style={{ stroke: color }} />
    </svg>
  );
}

interface Run {
  from: number;
  to: number;
  value: string;
  color?: string;
}

/** More changes than this aren't told apart: a strip then has as many samples, and the list ends. */
const RUNS = 200;

/** Stretches of the same class: at most `RUNS` samples of them when there are more, and then `many`. */
function useRuns(line: Line) {
  const raw = line.series.labels;
  return useMemo(() => {
    const { style } = line.state;
    const classes = new Map(style?.kind === 'categories' ? style.classes.map((c) => [Number(c.value), c]) : []);
    const collect = (places: number[]) => {
      const runs: Run[] = [];
      for (const k of places) {
        const c = missing(line, k) ? undefined : classes.get(Number(line.series.data[k]));
        const value = lineText(line, k);
        const last = runs[runs.length - 1];
        if (last?.value === value) last.to = k;
        else runs.push({ from: k, to: k, value, color: c && `rgb(${c.color.slice(0, 3).join(' ')})` });
      }
      return runs;
    };
    const n = raw.length;
    const runs = collect(Array.from({ length: n }, (_, k) => k));
    const many = runs.length > RUNS;
    const bands = many ? collect(Array.from({ length: RUNS }, (_, k) => Math.floor((k * n) / RUNS))) : runs;
    return { labels: readable(raw), runs, bands, many };
  }, [line, raw]);
}

function Bands({ line, current }: { line: Line; current?: Scalar }) {
  const { values } = line.series;
  const { bands, many } = useRuns(line);
  const now = useMemo(() => values.findIndex((v) => same(v, current)), [values, current]);
  return (
    <div className={many ? 'relative flex flex-1' : 'relative flex flex-1 gap-0.5'}>
      {bands.map((r) => (
        <span key={r.from} className={many ? 'h-5' : 'h-5 rounded-xs border border-foreground/15'} style={{ flexGrow: r.to - r.from + 1, flexBasis: 0, background: r.color }} title={r.value} />
      ))}
      {now >= 0 && <span className="absolute -inset-y-1 w-0.5 -translate-x-1/2 bg-foreground ring-1 ring-background" style={{ left: `${((now + 0.5) / values.length) * 100}%` }} />}
    </div>
  );
}

const Swatch = ({ color }: { color?: string }) => <span className="size-3 rounded-xs border border-foreground/15" style={{ background: color }} />;

/** Categories have no height to draw: a strip of their colors, with the labels in place. */
function Strip({ line, title, current }: { line: Line; title: string; current?: Scalar }) {
  const { labels, runs, many } = useRuns(line);
  return (
    <div className="flex flex-col gap-1.5" aria-label={`Categories along ${title}`}>
      <Bands line={line} current={current} />
      <ul className="flex max-h-28 flex-wrap gap-x-5 gap-y-1 overflow-y-auto text-xs">
        {runs.slice(0, RUNS).map((r) => (
          <li key={r.from} className="flex items-center gap-1.5">
            <Swatch color={r.color} />
            <span className="text-muted-foreground">{r.from === r.to ? labels[r.from] : `${labels[r.from]} to ${labels[r.to]}`}</span>
            <span className="font-medium">{r.value}</span>
          </li>
        ))}
        {many && <li className="text-muted-foreground">More are in the table</li>}
      </ul>
    </div>
  );
}

/** A strip for each place, below each other; the classes are named once. When they were is in the table. */
function Strips({ lines, title, current }: { lines: Line[]; title: string; current?: Scalar }) {
  const labels = useMemo(() => readable(lines[0]!.series.labels), [lines]);
  const classes = useMemo(() => {
    const seen = new Map<string, string>();
    for (const l of lines) {
      const { style } = l.state;
      if (style?.kind !== 'categories') continue;
      const there = new Set(Array.from(l.series.data as ArrayLike<number | bigint>, Number));
      for (const c of style.classes) if (there.has(Number(c.value))) seen.set(c.label, `rgb(${c.color.slice(0, 3).join(' ')})`);
    }
    return [...seen];
  }, [lines]);
  return (
    <div className="flex flex-col gap-2" aria-label={`Categories along ${title}`}>
      {lines.map((l) => (
        <div key={l.id} className="flex items-center gap-2" data-testid={`strip-${l.name}`}>
          {l.slot === undefined ? <Letter i={l.pane} on={false} /> : <Badge slot={l.slot} />}
          {l.slot !== undefined && l.name.length > 1 && <Letter i={l.pane} on={false} />}
          <Bands line={l} current={current} />
        </div>
      ))}
      <div className="flex justify-between pl-7 text-[11px] text-muted-foreground tabular-nums">
        <span>{labels[0]}</span>
        <span>{labels[labels.length - 1]}</span>
      </div>
      <ul className="flex max-h-28 flex-wrap gap-x-5 gap-y-1 overflow-y-auto text-xs">
        {classes.map(([label, color]) => (
          <li key={label} className="flex items-center gap-1.5">
            <Swatch color={color} /> {label}
          </li>
        ))}
      </ul>
    </div>
  );
}
