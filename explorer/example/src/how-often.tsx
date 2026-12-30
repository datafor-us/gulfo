// A duration curve: for how much of the year the water is at least so high, at each place.

import { Badge, unitText, usePlaceSeries, useView, type PlaceLine } from '@gulfo/explorer';
import { useLayoutEffect, useMemo, useRef, useState, type PointerEvent } from 'react';

const H = 170;
const M = { top: 8, right: 16, bottom: 34, left: 44 };
/** With fewer values along a dimension, a share of them says little. */
const FEW = 30;

/** A place's values from high to low: the k-th is reached k times out of all. */
interface Curve {
  line: PlaceLine;
  sorted: Float64Array;
}

const share = ({ sorted }: Curve, level: number) => sorted.filter((v) => v >= level).length / sorted.length;
const percent = (x: number) => `${Math.round(x * 100)}%`;

export function HowOften() {
  const { lines, loading, error } = usePlaceSeries('day');
  const several = useView((v) => v.pins.length > 1);
  const curves = useMemo(
    () => lines.map((line): Curve => ({ line, sorted: line.numbers.filter((v) => !Number.isNaN(v)).sort().reverse() })).filter((c) => c.sorted.length >= FEW),
    [lines],
  );
  const [chosen, choose] = useState<number>();
  if (error) return <p className="note">{error}</p>;
  if (!curves.length) return <p className="note">{loading ? 'Loading…' : 'This needs data for each day, such as the water level, at a place that has some.'}</p>;

  const low = Math.min(...curves.map((c) => c.sorted.at(-1)!));
  const high = Math.max(...curves.map((c) => c.sorted[0]!));
  const level = Math.min(high, Math.max(low, chosen ?? Math.round(((low + high) / 2) * 10) / 10));
  const units = unitText(curves[0]!.line.state.display?.units ?? '');
  return (
    <div className="how-often" style={{ opacity: loading ? 0.6 : 1 }}>
      <label>
        At least <input type="range" min={low} max={high} step={0.01} value={level} onChange={(e) => choose(e.target.valueAsNumber)} />{' '}
        <output>
          {level.toFixed(2)} {units}
        </output>
      </label>
      <ul aria-label="Share of the days">
        {curves.map((c) => (
          <li key={c.line.id}>
            {several ? <Badge slot={c.line.slot!} /> : <i className={c.line.second ? 'key second' : 'key'} style={{ background: c.line.color }} />}
            <b>{percent(share(c, level))}</b> of the days{curves.length > 1 && !several ? `, map ${c.line.name}` : ''}
          </li>
        ))}
      </ul>
      <Plot curves={curves} low={low} high={high} level={level} units={units} />
    </div>
  );
}

function Plot({ curves, low, high, level, units }: { curves: Curve[]; low: number; high: number; level: number; units: string }) {
  const box = useRef<HTMLDivElement>(null);
  const [width, setWidth] = useState(600);
  const [over, setOver] = useState<number>();
  useLayoutEffect(() => {
    const o = new ResizeObserver(([e]) => setWidth(e!.contentRect.width));
    o.observe(box.current!);
    return () => o.disconnect();
  }, []);

  const [w, h] = [Math.max(1, width - M.left - M.right), H - M.top - M.bottom];
  const X = (part: number) => M.left + part * w;
  const Y = (v: number) => M.top + (1 - (v - low) / (high - low || 1)) * h;
  const at = (c: Curve, part: number) => c.sorted[Math.min(c.sorted.length - 1, Math.floor(part * c.sorted.length))]!;
  const path = (c: Curve) => Array.from(c.sorted, (v, k) => `${k ? 'L' : 'M'}${X((k + 0.5) / c.sorted.length).toFixed(1)},${Y(v).toFixed(1)}`).join('');
  const move = (e: PointerEvent) => {
    const part = (e.clientX - box.current!.getBoundingClientRect().left - M.left) / w;
    setOver(part >= 0 && part <= 1 ? part : undefined);
  };
  return (
    <div ref={box} className="plot" onPointerMove={move} onPointerLeave={() => setOver(undefined)}>
      <svg width={width} height={H} role="img" aria-label="How much of the year the water is at least so high">
        {[low, (low + high) / 2, high].map((v) => (
          <g key={v}>
            <line className="grid" x1={M.left} x2={width - M.right} y1={Y(v)} y2={Y(v)} />
            <text x={M.left - 6} y={Y(v) + 4} textAnchor="end">
              {v.toFixed(1)}
            </text>
          </g>
        ))}
        {[0, 0.25, 0.5, 0.75, 1].map((p) => (
          <text key={p} x={X(p)} y={H - M.bottom + 15} textAnchor="middle">
            {percent(p)}
          </text>
        ))}
        <text x={M.left + w / 2} y={H - 3} textAnchor="middle">
          Share of the days with at least this level
        </text>
        <line className="level" x1={M.left} x2={width - M.right} y1={Y(level)} y2={Y(level)} />
        {curves.map((c) => (
          <path key={c.line.id} d={path(c)} fill="none" strokeWidth={2} strokeDasharray={c.line.second ? '5 4' : undefined} style={{ stroke: c.line.color }} />
        ))}
        {over !== undefined && <line className="cross" x1={X(over)} x2={X(over)} y1={M.top} y2={H - M.bottom} />}
      </svg>
      {over !== undefined && (
        <div className="tip" style={over > 0.6 ? { right: width - X(over) + 10 } : { left: X(over) + 10 }}>
          {percent(over)} of the days
          {curves.map((c) => (
            <div key={c.line.id}>
              <i className={c.line.second ? 'key second' : 'key'} style={{ background: c.line.color }} />
              <b>
                {at(c, over).toFixed(2)} {units}
              </b>{' '}
              or more{curves.length > 1 ? ` at ${c.line.name}` : ''}
            </div>
          ))}
        </div>
      )}
    </div>
  );
}
