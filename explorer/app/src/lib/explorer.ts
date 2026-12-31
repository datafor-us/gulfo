// What the page shows, and what changes it. Components read `view` and call methods.

import {
  chosenFiles, droppedFiles, GulfoError, localSource, normalizeUrl, open, type Choice, type GridDetail, type LocalFile, type NamedStyle, type Problem,
  type Scalar, type Selection, type Source, type State, type Style,
} from '@gulfo/client';
import { extentIn, needs, projection, related, Viewport, WEB_MERCATOR, type Drawing, type GulfoMap, type Hit, type PointerInfo, type Scale, type Subject } from '@gulfo/map';

import type { ExplorerApi } from './api';
import { loadExamples, type Example, type FeatureName, type Settings } from './options';
import { decode, encode, type Compare, type Shared } from './hash';
import { options, same } from './labels';
import { apply, chosen, type Look } from './look';

/** One map, and the choices behind it. */
export interface Pane {
  want: Selection;
  look: Look;
  state?: State;
  grid?: GridDetail;
  named: NamedStyle[];
  /** `state.style` with the look. */
  style?: Style;
  /** What is on the map: it may lag behind `state`. */
  drawn?: State;
  scale?: Scale;
  /** Waiting for `state` to answer. */
  asking: boolean;
  /** The map is loading. */
  loading: boolean;
  /** The data is too fine to draw at this scale. */
  far: boolean;
  error?: string;
}

export interface Opened {
  source: Source;
  /** Undefined for the reader's own files. */
  url?: string;
  title: string;
  grids: string[];
}

/** A place that was chosen. It stays when another grid is shown, whatever its CRS. */
export interface Pin {
  /** Its color and its number, less one. They stay its own when other pins go. */
  slot: number;
  /** Longitude and latitude, or `x` and `y` in a CRS that isn't known. */
  at: [number, number];
  /** The code of that CRS that isn't known. */
  crs?: string;
  /** In the view's CRS; undefined when it isn't there. */
  coordinate?: [number, number];
  /** The pixel or cell of each pane; undefined outside its grid. */
  hits: (Hit | undefined)[];
  /** The cells found so far, by the fingerprint of their grid: from afar, cells can't be told apart. */
  cells: Map<string, Hit>;
}

/** Each place has a color of its own, and more than these can't be told apart. */
export const MOST_PINS = 8;

export interface View {
  opened?: Opened;
  opening?: string;
  failure?: { message: string; problem?: Problem; url: string; grids: string[]; direct: boolean };
  panes: Pane[];
  active: number;
  compare: Compare;
  /** Where the swipe's line is, from 0 to 1. */
  split: number;
  mercator: boolean;
  basemap: string | null;
  /** The ids of the overlays that show. */
  overlays: string[];
  /** The id of the panel below the map; undefined for the first. */
  panel?: string;
  opacity: number;
  inspect: boolean;
  /** What the start page offers, once its list is here. */
  examples: Example[];
  /** Why there is no such list. */
  examplesFailure?: string;
  /** The dimension that is playing. */
  playing?: string;
  /** Milliseconds each step is shown. */
  pace: number;
  pins: Pin[];
}

/** Where the pointer is. Apart from `View`, as it changes with every move. */
export interface Hover {
  pane: number;
  info: PointerInfo;
  hits: (Hit | undefined)[];
}

export class Store<T> {
  private listeners = new Set<() => void>();
  constructor(public value: T) {}
  get = () => this.value;
  set(value: T) {
    if (value === this.value) return;
    this.value = value;
    for (const f of this.listeners) f();
  }
  subscribe = (f: () => void) => {
    this.listeners.add(f);
    return () => void this.listeners.delete(f);
  };
}

const EMPTY: Pane = { want: {}, look: {}, named: [], asking: false, loading: false, far: false };
const aborted = (e: unknown) => (e as Error)?.name === 'AbortError';
const message = (e: unknown) => (e instanceof Error ? e.message : String(e));
/** What makes two maps comparable: the same array, by the same steps. */
const kindOf = (s: State | undefined) => s?.array && JSON.stringify([s.selection.dataset, s.selection.array, s.selection.tool?.id, s.selection.tool?.dimension, s.selection.tool?.output]);
const styleOf = (s: State | undefined) => s?.array && JSON.stringify([s.style, s.display, s.selection.array, s.selection.tool?.id]);

export class Explorer implements ExplorerApi {
  readonly view: Store<View>;
  readonly hover = new Store<Hover | undefined>(undefined);
  readonly viewport = new Viewport();
  readonly maps: (GulfoMap | undefined)[] = [];
  private stops: (() => void)[][] = [];
  private work: AbortController[] = [];
  private openWork?: AbortController;
  private playWork?: AbortController;
  private direct = false;
  private dark = false;
  /** Where the page's address says to look, until the first map is there. */
  private place: Shared['place'];
  /** The places that the address chooses, until then. */
  private wanted: Shared['pins'] | undefined;
  private locating = 0;
  private written = '';
  private timer: ReturnType<typeof setTimeout> | undefined;
  private pushNext = false;
  /** What `destroy` has to undo besides. */
  private undo: (() => void)[] = [];
  private destroyed = false;

  constructor(readonly options: Settings) {
    this.view = new Store<View>({
      panes: [EMPTY],
      active: 0,
      compare: 'off',
      split: 0.5,
      mercator: false,
      basemap: this.defaultBasemap,
      overlays: this.defaultOverlays,
      opacity: 1,
      inspect: false,
      examples: [],
      pace: 800,
      pins: [],
    });
    this.undo.push(this.viewport.onMove(() => this.write(300)));
  }

  /** Whether the page has a feature: all are on unless its options turn them off. */
  can(f: FeatureName): boolean {
    return this.options.features[f] !== false;
  }

  private get defaultBasemap(): string | null {
    return this.options.defaultBasemap !== undefined ? this.options.defaultBasemap : (this.options.basemaps[0]?.id ?? null);
  }

  private get defaultOverlays(): string[] {
    return this.options.overlays.filter((o) => o.visible).map((o) => o.id);
  }

  private set(change: Partial<View>) {
    this.view.set({ ...this.view.value, ...change });
  }

  private pane(i: number, change: Partial<Pane>) {
    const { panes } = this.view.value;
    if (panes[i]) this.set({ panes: panes.map((p, k) => (k === i ? { ...p, ...change } : p)) });
  }

  // --- the page's address

  /** Show what the page's address says, or else the configured source. */
  async start() {
    const turned = () => {
      if (location.hash.slice(1) !== this.written) void this.follow(location.hash);
    };
    addEventListener('popstate', turned);
    this.undo.push(() => removeEventListener('popstate', turned));
    const examples = this.listExamples();
    // the list says what may be opened when visitors can't choose
    if (!this.can('open')) await examples;
    if (!this.destroyed) await this.follow(location.hash);
    if (!this.destroyed) this.options.onReady?.(this);
  }

  /** Have `f` called when the Explorer goes. */
  onDestroy(f: () => void) {
    this.undo.push(f);
  }

  /** Take the Explorer off the page, with its workers and listeners. */
  destroy() {
    if (this.destroyed) return;
    this.destroyed = true;
    this.openWork?.abort();
    this.playWork?.abort();
    this.undo.forEach((f) => f());
    this.release();
    clearTimeout(this.timer);
  }

  private async listExamples() {
    try {
      this.set({ examples: await loadExamples(this.options.examples) });
    } catch (e) {
      this.set({ examplesFailure: message(e) });
    }
  }

  async follow(hash: string) {
    const s = decode(hash);
    this.written = hash.replace(/^#/, '');
    // an address can't make a page open what its owner doesn't let visitors open
    const allowed = this.can('open') || (!!s.url && this.view.value.examples.some((e) => e.url === this.absolute(s.url!)));
    const url = (allowed ? s.url : undefined) ?? this.options.source;
    const grids = s.grids.length && this.can('open') ? s.grids : url === this.options.source ? this.options.grids : [];
    this.place = s.place;
    this.wanted = s.pins;
    this.set({
      compare: s.compare,
      active: 0,
      mercator: s.mercator,
      basemap: s.basemap === undefined ? this.defaultBasemap : s.basemap,
      overlays: s.overlays ? this.known(s.overlays) : this.defaultOverlays,
      panel: s.panel,
      opacity: s.opacity,
      inspect: s.inspect,
    });
    const { opened } = this.view.value;
    if (!url) {
      if (opened?.url) this.close();
      return;
    }
    const panes = s.panes.map((p) => ({ ...EMPTY, ...p }));
    if (opened?.url === this.absolute(url) && s.direct === this.direct && same(grids, opened.grids)) {
      this.set({ panes: panes.map((p, i) => ({ ...(this.view.value.panes[i] ?? EMPTY), want: p.want, look: p.look })) });
      if (s.place) this.viewport.isPlaced && this.viewport.go(s.place);
      this.settle();
      await Promise.all(panes.map((p, i) => this.ask(i, p.want)));
      return;
    }
    await this.openUrl(url, { grids, direct: s.direct, panes });
  }

  private absolute(url: string) {
    try {
      return normalizeUrl(url);
    } catch {
      return url;
    }
  }

  private shared(): Shared {
    const v = this.view.value;
    const url = v.opened?.url;
    return {
      url: url && this.options.source && url === this.absolute(this.options.source) ? undefined : url,
      grids: same(v.opened?.grids, this.options.grids) ? [] : (v.opened?.grids ?? []),
      direct: this.direct,
      panes: v.panes,
      compare: v.compare,
      mercator: v.mercator,
      basemap: v.basemap === this.defaultBasemap ? undefined : v.basemap,
      overlays: same(v.overlays, this.defaultOverlays) ? undefined : v.overlays,
      panel: v.panel,
      opacity: v.opacity,
      inspect: v.inspect,
      place: this.viewport.place,
      // a CRS that isn't known is the only one its places are in
      pins: v.pins.filter((p) => !p.crs || p.crs === this.viewport.crs.code).map((p) => p.at),
    };
  }

  /** Put what is shown in the page's address, once it stays for `wait` milliseconds. */
  private write(wait = 0) {
    clearTimeout(this.timer);
    this.timer = setTimeout(() => {
      if (this.destroyed || !this.view.value.opened || this.view.value.panes.some((p) => p.asking) || this.place || this.wanted) return;
      const hash = encode(this.shared());
      const push = this.pushNext;
      this.pushNext = false;
      if (hash === this.written) return;
      this.written = hash;
      // another dataset is a step to go back from; another day or place isn't
      history[push ? 'pushState' : 'replaceState'](null, '', `#${hash}`);
    }, wait);
  }

  /** The address of the page as it is now. */
  get link(): string {
    return `${location.href.split('#')[0]}#${encode(this.shared())}`;
  }

  // --- opening

  async openUrl(text: string, o: { grids?: string[]; direct?: boolean; panes?: Pane[] } = {}) {
    let url = text;
    const grids = (o.grids ?? []).filter((g) => g.trim());
    try {
      url = normalizeUrl(text);
      await this.load(url, url, { grids: grids.map((g) => normalizeUrl(g)), direct: o.direct ?? false }, o.panes);
    } catch (e) {
      if (aborted(e)) return;
      const problem = e instanceof GulfoError ? e.problem : undefined;
      this.set({ opening: undefined, failure: { message: message(e), problem, url: text, grids, direct: o.direct ?? false } });
    }
  }

  openDropped(data: DataTransfer) {
    return this.openLocal(droppedFiles(data));
  }

  openChosen(files: FileList) {
    return this.openLocal(Promise.resolve(chosenFiles(files)));
  }

  private async openLocal(files: Promise<LocalFile[]>) {
    let title = 'your files';
    try {
      const s = localSource(await files);
      if (!s) throw new Error('None of these files is a Gulfo file, collection, analysis or library.');
      title = s.title;
      await this.load(undefined, s.url, s.options, undefined, s.title);
    } catch (e) {
      if (!aborted(e)) this.set({ opening: undefined, failure: { message: message(e), url: title, grids: [], direct: false } });
    }
  }

  private async load(url: string | undefined, address: string, o: { grids?: string[]; direct?: boolean; files?: LocalFile[] }, panes?: Pane[], title?: string) {
    this.openWork?.abort();
    const work = (this.openWork = new AbortController());
    this.set({ opening: title ?? address, failure: undefined });
    const source = await open(address, { ...o, signal: work.signal });
    if (work.signal.aborted) return source.close();
    const had = this.view.value.opened;
    if (!panes) {
      this.place = undefined;
      this.wanted = undefined;
      this.set({ compare: 'off', active: 0 });
    }
    this.stop();
    this.release();
    this.direct = url !== undefined && (o.direct ?? false);
    this.maps.forEach((m) => m?.setSource(source));
    this.pushNext = had !== undefined;
    this.set({
      opening: undefined,
      opened: { source, url, title: title && source.info.title === title ? title : source.info.title, grids: url ? (o.grids ?? []) : [] },
      panes: (panes ?? [EMPTY]).map((p) => ({ ...p, asking: true })),
      pins: [],
    });
    await Promise.all(this.view.value.panes.map((p, i) => this.ask(i, p.want)));
  }

  private release() {
    this.work.forEach((w) => w.abort());
    this.hover.set(undefined);
    this.maps.forEach((m) => m?.setSource(undefined));
    this.view.value.opened?.source.close();
  }

  close() {
    this.openWork?.abort();
    this.stop();
    this.release();
    this.set({ opened: undefined, opening: undefined, failure: undefined, panes: [EMPTY], active: 0, compare: 'off', pins: [] });
    this.written = '';
    history.pushState(null, '', location.pathname + location.search);
  }

  dismiss() {
    this.openWork?.abort();
    this.set({ failure: undefined, opening: undefined });
  }

  // --- choosing

  /** Choose a value of `choice`; what depends on it follows. */
  choose(choice: Choice, value: Scalar | Scalar[], i = this.view.value.active) {
    this.stop();
    const p = this.view.value.panes[i];
    if (!p) return;
    const want: Selection = structuredClone(p.want);
    const v = value as Scalar;
    if (choice.stage === 'facet') {
      want.facets = { ...want.facets, [choice.key]: v };
      delete want.dataset;
    } else if (choice.stage === 'dataset') {
      want.dataset = String(v);
    } else if (choice.stage === 'array') {
      want.array = String(v);
    } else if (choice.stage === 'dims') {
      want.dims = { ...want.dims, [choice.key]: v };
    } else if (want.tool) {
      if (choice.stage === 'output') want.tool = { ...want.tool, output: String(v) };
      else want.tool = { ...want.tool, params: { ...want.tool.params, [choice.key]: value } };
    }
    // show the choice at once: what follows from it takes a request
    if (p.state) {
      const choices = p.state.choices.map((c) => (c.stage === choice.stage && c.key === choice.key ? { ...c, value } : c));
      this.pane(i, { state: { ...p.state, choices } });
    }
    return this.ask(i, want);
  }

  /** Choose several things at once, by name: what isn't given stays, where there are data for it. */
  async select({ facets, dims, ...rest }: Selection, i = this.view.value.active) {
    this.stop();
    const p = this.view.value.panes[i];
    if (!p) return;
    const want: Selection = { ...structuredClone(p.want), ...rest, facets: { ...p.want.facets, ...facets }, dims: { ...p.want.dims, ...dims } };
    if (facets && rest.dataset === undefined) delete want.dataset;
    await this.ask(i, want);
  }

  /** Use a tool along a dimension, or none. */
  useTool(choice: Choice, tool: string | undefined, i = this.view.value.active) {
    this.stop();
    const p = this.view.value.panes[i];
    if (!p) return;
    const want = structuredClone(p.want);
    if (tool) {
      want.tool = { id: tool, dimension: choice.key };
    } else {
      // back to the first value that was compared
      const a = p.state?.choices.find((c) => c.stage === 'param' && c.dimension && !Array.isArray(c.value));
      if (a) want.dims = { ...want.dims, [choice.key]: a.value as Scalar };
      want.tool = null;
    }
    return this.ask(i, want);
  }

  /** Ask what `want` comes to, and draw it. */
  private async ask(i: number, want: Selection) {
    const { opened } = this.view.value;
    if (!opened) return;
    this.work[i]?.abort();
    const work = (this.work[i] = new AbortController());
    this.pane(i, { want, asking: true, error: undefined });
    try {
      const state = await opened.source.state(want, work.signal);
      await this.show(i, state, work.signal);
    } catch (e) {
      if (work.signal.aborted || aborted(e)) return;
      this.maps[i]?.clear();
      this.pane(i, { asking: false, error: message(e), drawn: undefined, scale: undefined });
    }
    // there is nothing to place the others by, which waited for it
    if (i === this.view.value.active && !this.viewport.isPlaced) this.view.value.panes.forEach((p, k) => k !== i && p.state && void this.draw(k));
  }

  private async show(i: number, state: State, signal: AbortSignal) {
    const { source } = this.view.value.opened!;
    const before = this.view.value.panes[i]!;
    const was = before.drawn;
    if (was && kindOf(was) !== kindOf(state)) this.pushNext = true;
    if (!state.read || !state.array) {
      this.maps[i]?.clear();
      this.pane(i, { state, want: state.selection, asking: false, grid: undefined, style: undefined, drawn: undefined, scale: undefined });
      return this.write();
    }
    const [grid, named] = await Promise.all([source.grid(state.read.dataset, state.read.array, signal), source.styles(state.array.attrs)]);
    signal.throwIfAborted();
    const look = this.lookFor(before, state, named);
    const style = apply(state.style!, look, named, this.options.colorRamps);
    this.pane(i, { state, want: state.selection, asking: false, grid, named, look, style });
    await this.draw(i, signal);
  }

  /** The look to keep for a new state: colors stay while the style does, a held range while the array does. */
  private lookFor(p: Pane, next: State, named: NamedStyle[]): Look {
    if (!p.drawn) return p.look;
    const { hold, ...look } = p.look;
    if (styleOf(p.drawn) !== styleOf(next)) return {};
    if (kindOf(p.drawn) !== kindOf(next) || p.drawn.selection.tool) return look;
    if (look.range || !needs(chosen(next.style!, look, named))) return look;
    return { ...look, hold: hold ?? ends(p.scale) };
  }

  // --- drawing

  /** Give the page's maps. The function it returns takes one back. */
  attach(i: number, map: GulfoMap): () => void {
    this.maps[i] = map;
    const v = this.view.value;
    map.setSource(v.opened?.source);
    map.setOpacity(v.opacity);
    map.inspect(v.inspect);
    this.around(map);
    let last = 0;
    const stops = [
      map.on('busy', (loading) => this.pane(i, { loading })),
      map.on('far', (far) => this.pane(i, { far })),
      map.on('error', (e) => aborted(e) || this.pane(i, { error: message(e) })),
      map.on('hover', async (info) => {
        const n = ++last;
        if (!info) return this.hover.set(undefined);
        const hits = await this.hitsAt(info.coordinate, i, info.hit);
        if (n === last) this.hover.set({ pane: i, info, hits });
      }),
      map.on('click', async (info) => {
        this.set({ active: i });
        await this.pick(i, info);
      }),
      map.on('shown', () => void this.locate()),
    ];
    this.stops[i] = stops;
    if (v.panes[i]?.state) void this.draw(i);
    return () => {
      stops.forEach((f) => f());
      if (this.maps[i] === map) this.maps[i] = undefined;
    };
  }

  private hitsAt(at: [number, number], i: number, hit: Hit | undefined): Promise<(Hit | undefined)[]> {
    return Promise.all(this.view.value.panes.map((_, k) => (k === i ? hit : this.maps[k]?.hit(at))));
  }

  // --- places

  /** How many places can be chosen at once. Each takes reads of its own, which cost the most where no server answers them. */
  get mostPins(): number {
    const { opened } = this.view.value;
    const most = this.options.maxPlaces ?? (!opened || opened.source.info.served || !opened.url ? MOST_PINS : 1);
    return Math.min(MOST_PINS, Math.max(1, most));
  }

  /** Add the place that was clicked to those chosen, or give it up if it was one of them. */
  private async pick(i: number, info: PointerInfo) {
    // as exact as the address has it, so that a link finds the same cell
    const round = (x: number) => (info.lonlat ? Number(x.toFixed(7)) : Number(x.toPrecision(12)));
    const [x, y] = info.lonlat ?? info.coordinate;
    const at: Pin['at'] = [round(x), round(y)];
    const pin = await this.found({ slot: 0, at, crs: info.lonlat ? undefined : this.viewport.crs.code, hits: [], cells: new Map() }, info.coordinate);
    const { pins } = this.view.value;
    const there = this.markedAt(pins, info.coordinate) ?? pins.find((p) => sameCell(p.hits[i], pin.hits[i]));
    if (there) return this.unpin(there.slot);
    if (!pin.hits.some(Boolean)) return;
    // where only one can be chosen, it moves
    const others = this.mostPins === 1 ? [] : pins;
    if (others.length >= this.mostPins) return;
    pin.slot = free(others);
    this.reveal(pin);
    this.setPins([...others, pin]);
  }

  /** The place whose mark is at a coordinate of the view: the nearest, if several are. */
  private markedAt(pins: Pin[], [x, y]: [number, number]): Pin | undefined {
    const radius = pins.length > 1 ? 12 : 6;
    const far = (p: Pin) => (p.coordinate ? Math.hypot(p.coordinate[0] - x, p.coordinate[1] - y) : Infinity);
    const [nearest] = [...pins].sort((a, b) => far(a) - far(b));
    return nearest && far(nearest) <= radius * (this.viewport.view.getResolution() ?? 0) ? nearest : undefined;
  }

  /** Choose places by their longitudes and latitudes, or `x` and `y` in a CRS that isn't known, in place of those chosen. */
  async setPlaces(places: [number, number][]) {
    if (!this.viewport.isPlaced) return;
    this.put(places);
    await this.locate();
  }

  private put(places: [number, number][]) {
    const { crs } = this.viewport;
    const unknown = related(crs, WEB_MERCATOR) ? undefined : crs.code;
    const pins = places.slice(0, this.mostPins).map((at, slot): Pin => ({ slot, at, crs: unknown, hits: [], cells: new Map() }));
    if (pins.length) this.set({ pins });
    else this.setPins([]);
  }

  /** Give up a place, or all of them. */
  unpin(slot?: number) {
    this.setPins(slot === undefined ? [] : this.view.value.pins.filter((p) => p.slot !== slot));
  }

  private setPins(pins: Pin[]) {
    this.set({ pins });
    this.mark();
    this.write();
  }

  /** The panel about a place takes a part of the map, maybe the one with the place. */
  private reveal(pin: Pin) {
    setTimeout(() => pin.coordinate && this.viewport.reveal(pin.coordinate), 100);
  }

  private mark() {
    const { pins, panes } = this.view.value;
    const css = getComputedStyle(document.documentElement);
    const several = pins.length > 1;
    this.maps.forEach((m, i) =>
      m?.select(
        pins.flatMap((p) => {
          if (!p.coordinate) return [];
          // of one place, the colors are those of the maps compared
          const color = several || panes.length === 1 ? css.getPropertyValue(`--series-${p.slot + 1}`).trim() : undefined;
          return [{ at: p.coordinate, hit: p.hits[i], color, text: several ? String(p.slot + 1) : undefined }];
        }),
      ),
    );
  }

  /** `pin` in the view's CRS, with what is there on the maps. */
  private async found(pin: Pin, coordinate = this.coordinateOf(pin)): Promise<Pin> {
    const hits = await Promise.all(
      this.view.value.panes.map(async (_, k) => {
        const map = this.maps[k];
        const grid = map?.drawing?.subject.state.array?.grid.fingerprint;
        const hit = coordinate && (await map?.hit(coordinate));
        if (!hit || !grid || hit.at.length === 2) return hit;
        if (hit.level === 0) pin.cells.set(grid, { at: hit.at, level: 0, id: hit.id });
        return hit.level === 0 ? hit : (pin.cells.get(grid) ?? hit);
      }),
    );
    return { ...pin, coordinate, hits };
  }

  private coordinateOf(pin: Pin): [number, number] | undefined {
    if (pin.crs) return pin.crs === this.viewport.crs.code ? pin.at : undefined;
    const v = this.view.value;
    const g = v.panes[v.active]?.grid;
    return this.viewport.locate(pin.at, g?.extent ? extentIn(g.extent, projection(g.crs), this.viewport.projection) : undefined);
  }

  /** Find the places again: another grid has other cells there, and another CRS other coordinates. */
  private async locate() {
    const n = ++this.locating;
    if (!this.view.value.pins.length) return;
    const found = await Promise.all(this.view.value.pins.map((p) => this.found(p)));
    if (n !== this.locating) return;
    // some may have been added or given up meanwhile
    this.setPins(this.view.value.pins.map((p) => found.find((f) => f.slot === p.slot && f.at === p.at) ?? p));
  }

  /** The basemap and overlays of a map. */
  private around(map: GulfoMap) {
    // the CRS to draw it in comes with the first data
    if (!this.viewport.isPlaced) return;
    const b = this.options.basemaps.find((x) => x.id === this.view.value.basemap);
    map.setBasemap(this.dark && typeof b?.dark === 'object' ? b.dark : b);
    map.setOverlays(this.options.overlays.filter((o) => this.view.value.overlays.includes(o.id)));
  }

  /** Whether the page is in its dark theme, which a basemap may have a map of its own for. */
  setDark(dark: boolean) {
    this.dark = dark;
    this.maps.forEach((m) => m && this.around(m));
    this.mark();
  }

  /** Show the view's CRS. What is drawn in the one before goes. */
  private turn() {
    const v = this.view.value;
    const p = v.panes[v.active]?.grid ? v.panes[v.active] : v.panes.find((x) => x.grid);
    if (!p?.grid) return;
    const crs = v.mercator && related(p.grid.crs, WEB_MERCATOR) ? WEB_MERCATOR : p.grid.crs;
    const changed = crs.code !== this.viewport.crs.code;
    const first = !this.viewport.isPlaced;
    if (changed) this.maps.forEach((m) => m?.clear());
    this.viewport.setCrs(crs, p.grid.extent, p.grid.crs);
    if (this.place) {
      const place = this.place;
      this.place = undefined;
      this.viewport.go(place);
    }
    if (this.wanted) {
      const { wanted } = this;
      this.wanted = undefined;
      this.put(wanted);
      // the maps may show what they should already
      void this.locate();
    }
    this.maps.forEach((m) => m && this.around(m));
    // others may have waited for the view to have a place
    if (changed || (first && this.viewport.isPlaced)) {
      v.panes.forEach((x, k) => x !== p && x.state && void this.draw(k));
    }
  }

  private async draw(i: number, signal?: AbortSignal) {
    const map = this.maps[i];
    const p = this.view.value.panes[i];
    if (!map || !p?.state?.read || !p.grid || !p.style) return;
    const { state } = p;
    const { active, panes } = this.view.value;
    // the active map is what places the view, whichever comes first
    if (i !== active && !this.viewport.isPlaced && panes[active]?.asking) return;
    if (i === active || !this.viewport.isPlaced) this.turn();
    try {
      const d = await map.show(this.subject(i)!, signal);
      if (d) this.landed(i, state, d);
    } catch (e) {
      if (aborted(e) || signal?.aborted || this.view.value.panes[i]?.state !== state) return;
      map.clear();
      this.pane(i, { error: message(e), drawn: undefined, scale: undefined });
    }
    this.write();
  }

  private subject(i: number): Subject | undefined {
    const p = this.view.value.panes[i];
    return p?.state?.read && p.grid ? { state: p.state, grid: p.grid, style: p.style } : undefined;
  }

  private landed(i: number, state: State, d: Drawing) {
    this.pane(i, { drawn: state, scale: d.painter.scale });
    this.write();
  }

  // --- looks

  /** Change colors. Maps compared in the same style change together. */
  async setLook(change: Partial<Look>, i = this.view.value.active) {
    const { panes } = this.view.value;
    const mine = styleOf(panes[i]?.state);
    await Promise.all(
      panes.map(async (p, k) => {
        if (!p.state?.style || (k !== i && styleOf(p.state) !== mine)) return;
        const look = { ...(k === i ? p.look : panes[i]!.look), ...change };
        this.pane(k, { look, style: apply(p.state.style, look, p.named, this.options.colorRamps) });
        const map = this.maps[k];
        if (!map?.drawing) return;
        await map.restyle(this.view.value.panes[k]!.style!);
        if (map.drawing) this.pane(k, { scale: map.drawing.painter.scale });
      }),
    );
    this.write();
  }

  setOpacity(opacity: number) {
    this.set({ opacity });
    this.maps.forEach((m) => m?.setOpacity(opacity));
    this.write(300);
  }

  setBasemap(basemap: string | null) {
    this.set({ basemap });
    this.maps.forEach((m) => m && this.around(m));
    this.write();
  }

  /** Show an overlay, or hide it. */
  setOverlay(id: string, on: boolean) {
    const { overlays } = this.view.value;
    this.set({ overlays: this.known(on ? [...overlays, id] : overlays.filter((o) => o !== id)) });
    this.maps.forEach((m) => m && this.around(m));
    this.write();
  }

  /** Of the ids of overlays, those there are, in their order. */
  private known(ids: string[]): string[] {
    return this.options.overlays.map((o) => o.id).filter((id) => ids.includes(id));
  }

  /** Show a panel below the map, by its id; the first without one. */
  setPanel(panel: string | undefined) {
    this.set({ panel });
    this.write();
  }

  setMercator(mercator: boolean) {
    this.set({ mercator });
    this.redraw();
  }

  setInspect(inspect: boolean) {
    this.set({ inspect });
    this.maps.forEach((m) => m?.inspect(inspect));
    this.write();
  }

  /** Apply settings that were changed all at once. */
  private settle() {
    const v = this.view.value;
    this.maps.forEach((m) => {
      if (!m) return;
      m.setOpacity(v.opacity);
      m.inspect(v.inspect);
      this.around(m);
    });
  }

  private redraw() {
    this.view.value.panes.forEach((_, i) => void this.draw(i));
  }

  fit() {
    const v = this.view.value;
    const g = v.panes[v.active]?.grid;
    if (g?.extent) this.viewport.fit(g.extent, g.crs);
  }

  zoom(by: number) {
    this.viewport.view.animate({ zoom: (this.viewport.view.getZoom() ?? 0) + by, duration: 150 });
  }

  // --- comparing

  setCompare(compare: Compare) {
    this.stop();
    const { panes, active, pins } = this.view.value;
    if (compare === 'off') {
      // keep the one that was being worked on
      this.work[1]?.abort();
      const kept = panes[active] ?? panes[0]!;
      const moved = active === 1;
      this.set({ compare, active: 0, panes: [kept], pins: pins.map((p) => ({ ...p, hits: [p.hits[active]] })) });
      if (moved) void this.draw(0);
    } else if (panes.length === 1) {
      const p = panes[0]!;
      const hold = p.style && p.state?.style && needs(p.style) ? { hold: p.look.hold ?? ends(p.scale) } : {};
      const look = { ...p.look, ...hold };
      const style = p.state?.style ? apply(p.state.style, look, p.named, this.options.colorRamps) : undefined;
      // the second map is there to change
      this.set({ compare, active: 1, panes: [{ ...p, look, style }, { ...p, look, style, drawn: undefined, loading: false }] });
    } else {
      this.set({ compare });
    }
    this.mark();
    this.write();
  }

  setActive(active: number) {
    if (active === this.view.value.active) return;
    this.set({ active });
    this.turn();
  }

  setSplit(split: number) {
    this.set({ split: Math.min(1, Math.max(0, split)) });
  }

  // --- playing

  stop() {
    this.playWork?.abort();
    this.playWork = undefined;
    if (this.view.value.playing) this.set({ playing: undefined });
    this.write();
  }

  setPace(pace: number) {
    this.set({ pace });
  }

  /** Step through a dimension's values. Each step is loaded, out of sight, while the one before is shown. */
  async play(key: string) {
    this.stop();
    const work = (this.playWork = new AbortController());
    const { signal } = work;
    this.set({ playing: key });
    const choice = (i: number) => this.view.value.panes[i]?.state?.choices.find((c) => c.stage === 'dims' && c.key === key);
    let shown = performance.now();
    try {
      for (;;) {
        const { panes, active, opened } = this.view.value;
        const lead = choice(active);
        if (!lead || !opened) break;
        const steps = options(lead).filter((o) => o.available);
        const at = steps.findIndex((o) => same(o.value, lead.value));
        const next = steps[(at + 1) % steps.length];
        if (!next || steps.length < 2) break;
        const { value } = next;
        // a second map that shows the same step goes along
        const going = panes.map((_, i) => i).filter((i) => i === active || same(choice(i)?.value, lead.value));
        const ready = await Promise.all(
          going.map(async (i) => {
            const p = panes[i]!;
            const state = await opened.source.state({ ...p.want, dims: { ...p.want.dims, [key]: value } }, signal);
            const look = this.lookFor(p, state, p.named);
            const style = apply(state.style!, look, p.named, this.options.colorRamps);
            const map = this.maps[i]!;
            const drawing = state.read && p.grid ? await map.prepare({ state, grid: p.grid, style }, signal) : undefined;
            return { i, state, look, style, map, drawing };
          }),
        );
        const discard = () => ready.forEach((r) => r.drawing && r.map.discard(r.drawing));
        // the last step stays a little longer
        const wait = this.view.value.pace * (at === steps.length - 1 ? 2 : 1) - (performance.now() - shown);
        if (wait > 0) await new Promise((r) => setTimeout(r, wait));
        if (signal.aborted) return discard();
        shown = performance.now();
        for (const { i, state, look, style, map, drawing } of ready) {
          if (!drawing) continue;
          map.swap(drawing);
          this.pane(i, { state, want: state.selection, look, style });
          this.landed(i, state, drawing);
        }
      }
    } catch (e) {
      if (!signal.aborted) this.pane(this.view.value.active, { error: message(e) });
    } finally {
      if (this.playWork === work) this.stop();
    }
  }

  dismissError(i: number) {
    this.pane(i, { error: undefined });
  }
}

/** Whether both are the same pixel, or the same cell rather than the same few of an overview. */
const sameCell = (a?: Hit, b?: Hit) => !!a && !!b && same(a.at, b.at) && (a.at.length === 2 || a.level + b.level === 0);

/** The first color that no pin has. */
function free(pins: Pin[]): number {
  let slot = 0;
  while (pins.some((p) => p.slot === slot)) slot++;
  return slot;
}

function ends(s: Scale | undefined): [number, number] | undefined {
  return s?.kind === 'ramp' && s.stops.length ? [s.stops[0]![0], s.stops[s.stops.length - 1]![0]] : undefined;
}
