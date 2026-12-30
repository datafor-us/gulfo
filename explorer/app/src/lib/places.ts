// The values of the places that were chosen: what the panel below the map shows, and what charts
// that a page adds can draw.

import { isMissing, shown, type Scalar, type Series, type State } from '@gulfo/client';
import { useEffect, useRef, useState } from 'react';

import type { Hit } from '@gulfo/map';
import type { Pin } from './explorer';
import { Kept } from './kept';
import { LETTERS, options, placeText, titled, valueText } from './labels';
import { places, sameData } from './plot';
import { useLoaded, useView } from './use';

/** The value at a place, on one of the maps. */
export interface PlaceValue {
  /** The place's number, from 1. */
  place: number;
  pin: Pin;
  /** The map's: 0, or 1 for the second of two. */
  pane: number;
  /** What the map shows. */
  state: State;
  /** The pixel or cell; undefined outside the data. */
  hit?: Hit;
  /** As stored, at full resolution. Null when it's missing, and undefined outside the data or until it is known. */
  value?: Scalar | bigint | null;
  /** In the units shown; undefined where there is no value. */
  number?: number;
  /** Whether another value is on its way: this one is the one from before, if there is one. */
  loading: boolean;
  /** The value as people read it, and the name of the pixel or cell. */
  text: string;
  placeText?: string;
  /** A CSS color: the place's, or the map's when one place is compared. */
  color: string;
}

/** The values along a dimension, at a place on one of the maps. */
export interface PlaceLine {
  id: string;
  /** What tells it apart from the others: the place's number, the map's letter, or both. */
  name: string;
  /** Of the place, when there are several. */
  slot?: number;
  pane: number;
  color: string;
  /** Of the second map, where the color tells the place. */
  second: boolean;
  state: State;
  series: Series;
  /** The values of `series` in the units shown, and NaN where there are none. */
  numbers: Float64Array;
  /** Where the values of the first line are in this one, -1 where they aren't. */
  at: Int32Array;
}

/** A stored value in the units shown; NaN when it's missing. */
const numberOf = (state: State, v: number | bigint) => (isMissing(v, state.array!.fill_value) ? NaN : shown(state.display ?? { scale: 1 }, Number(v)));

/** Whether a hit is a pixel or a cell itself, rather than one that stands for several. */
const exact = (h: Hit) => h.at.length === 2 || h.level === 0;

/** The value at each place that was chosen, on each map. */
export function usePlaceValues(): PlaceValue[] {
  const source = useView((v) => v.opened)?.source;
  const pins = useView((v) => v.pins);
  const panes = useView((v) => v.panes);
  const wanted = pins.flatMap((pin) =>
    panes.flatMap(({ drawn: state }, pane) => {
      if (!state?.read) return [];
      const hit = pin.hits[pane];
      const s = state.selection;
      // what another value of a dimension leaves the same: the one before may stand in for the next
      const spot = JSON.stringify([pin.slot, pane, s.dataset, s.array, s.tool?.id, hit?.at]);
      return [{ pin, pane, state, hit, spot, key: hit && exact(hit) ? JSON.stringify([state.read, hit.at]) : undefined }];
    }),
  );
  const kept = useRef(new Kept<Scalar | bigint | null>());
  const [values, set] = useState<ReadonlyMap<string, Scalar | bigint | null>>(new Map());
  const before = useRef(new Map<string, Scalar | bigint | null>());
  const keys = wanted.flatMap((w) => w.key ?? []);
  useEffect(() => {
    const k = kept.current;
    return () => {
      k.keep();
      set(new Map());
    };
  }, [source]);
  useEffect(() => {
    kept.current.keep(keys);
    set((had) => new Map([...had].filter(([k]) => keys.includes(k))));
    for (const { key, state, hit } of wanted) {
      if (!key || !hit) continue;
      const load = async (signal: AbortSignal) => {
        const v = await source!.read(state.read!, { level: 0, ranges: hit.at.flatMap((x) => [x, x + 1]), exact: true, signal });
        return isMissing(v[0]!, state.array!.fill_value) ? null : v[0]!;
      };
      kept.current.get(key, load).then(
        (v) => set((had) => (had.has(key) ? had : new Map(had).set(key, v))),
        () => {}, // the map says when the source can't be read
      );
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [source, keys.join()]);
  useEffect(() => {
    before.current = new Map(wanted.flatMap(({ spot, key }) => {
      const v = key && values.has(key) ? values.get(key) : before.current.get(spot);
      return v === undefined ? [] : [[spot, v]];
    }));
  });
  return wanted.map(({ pin, pane, state, hit, spot, key }) => {
    const known = !key || values.has(key);
    const value = !key ? (hit?.value as Scalar | bigint | null | undefined) : known ? values.get(key) : before.current.get(spot);
    return {
      place: pin.slot + 1,
      pin,
      pane,
      state,
      hit,
      value,
      number: typeof value === 'number' || typeof value === 'bigint' ? numberOf(state, value) : undefined,
      loading: !known,
      text: pin.hits.length ? valueText(state, hit && (key ? { ...hit, level: 0, value: value as Hit['value'] } : hit)) : '…',
      placeText: placeText(state, hit),
      color: `var(--series-${(pins.length > 1 ? pin.slot : pane) + 1})`,
    };
  });
}

/** A dimension with more than one value, that values can go along. */
export interface PlaceDim {
  key: string;
  title: string;
  /** Whether its values have an order. */
  sorted: boolean;
}

export interface PlaceSeries {
  /** The dimensions there are, and the one these values go along. */
  dims: PlaceDim[];
  dim?: PlaceDim;
  /** A line for each place, on each map. */
  lines: PlaceLine[];
  /** The dimension's value that the map shows. */
  current?: Scalar;
  /** Whether other values are on their way: the lines are those from before. */
  loading: boolean;
  error?: string;
}

/**
 * The values along a dimension at each place that was chosen. Without `dim`, or when the data has
 * no such dimension, it is the longest one with an order, such as time.
 */
export function usePlaceSeries(dim?: string): PlaceSeries {
  const source = useView((v) => v.opened)?.source;
  const pins = useView((v) => v.pins);
  const panes = useView((v) => v.panes);
  const active = useView((v) => v.active);
  const several = pins.length > 1;

  const lead = panes[active]?.drawn ?? panes.find((p) => p.drawn)?.drawn;
  const choices = (lead?.choices ?? []).filter((c) => c.stage === 'dims' && !c.tool && options(c).length > 1);
  const longest = [...choices].sort((a, b) => Number(b.sorted === true) - Number(a.sorted === true) || options(b).length - options(a).length)[0];
  const key = (choices.find((c) => c.key === dim) ?? longest)?.key;
  const dims = choices.map((c): PlaceDim => ({ key: c.key, title: titled(c.long_name), sorted: c.sorted === true }));

  const wanted = pins.flatMap((pin) =>
    panes.flatMap(({ drawn }, i) => {
      const hit = pin.hits[i];
      const has = key !== undefined && drawn?.choices.some((c) => c.stage === 'dims' && c.key === key && !c.tool);
      if (!has || !hit || !exact(hit)) return [];
      const s = drawn!.selection;
      // a step along the dimension itself doesn't change its series
      const id = JSON.stringify([s.dataset, s.array, s.tool, { ...s.dims, [key]: null }, hit.at]);
      return [{ pin, i, state: drawn!, at: hit.at, id }];
    }),
  );
  const kept = useRef(new Kept<Series>());
  useEffect(() => {
    const k = kept.current;
    return () => k.keep();
  }, [source]);
  const { value, error, loading } = useLoaded(async () => {
    kept.current.keep(wanted.map((w) => w.id));
    const all = await Promise.all(wanted.map((w) => kept.current.get(w.id, (signal) => source!.series(w.state.read!, key!, w.at, signal))));
    const lines = wanted.map(({ pin, i, state }, k): PlaceLine => {
      const series = all[k]!;
      const at = places(all[0]!.values, series.values);
      const numbers = Float64Array.from(series.data as ArrayLike<number | bigint>, (v) => numberOf(state, v));
      const place = String(pin.slot + 1);
      return several
        ? { id: `${place}${LETTERS[i]}`, slot: pin.slot, pane: i, name: panes.length > 1 ? `${place}${LETTERS[i]}` : place, color: `var(--series-${place})`, second: i > 0, state, series, numbers, at }
        : { id: LETTERS[i]!, pane: i, name: LETTERS[i]!, color: `var(--series-${i + 1})`, second: false, state, series, numbers, at };
    });
    return { lines, key };
  }, [source, key, several, panes.length, JSON.stringify(wanted.map((w) => [w.pin.slot, w.i, w.id]))]);
  // lines along another dimension, or of places given up, aren't these
  const lines = value && value.key === key && wanted.length ? value.lines : [];
  return {
    dims,
    dim: dims.find((d) => d.key === key),
    lines,
    current: key === undefined ? undefined : panes[lines[0]?.pane ?? active]?.drawn?.selection.dims?.[key],
    loading,
    error,
  };
}

/** Of lines that are the same, the first: two maps of the same place and choices are one line. */
export const distinct = (lines: PlaceLine[]) => lines.filter((l, k) => !lines.slice(0, k).some((m) => m.slot === l.slot && sameData(m.series, l.series)));
