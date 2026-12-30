// What a page gives createExplorer(), and what holds where it gives nothing.

import { normalizeUrl, type State } from '@gulfo/client';
import type { Basemap, Hit, Overlay, PointerInfo } from '@gulfo/map';
import type { ComponentType } from 'react';

import type { ChartProps } from '@/components/chart';
import type { HeaderProps } from '@/components/header';
import type { ExplorerApi } from './api';

export interface BasemapChoice extends Basemap {
  id: string;
  title: string;
  /** What a light map becomes in the dark theme: itself with its colors turned, another, or no other. */
  dark?: 'invert' | 'none' | Basemap;
}

export interface OverlayChoice extends Overlay {
  id: string;
  title: string;
  /** Whether it shows at first. */
  visible?: boolean;
}

export interface ColorRamp {
  id: string;
  title: string;
  /** Hex colors, from low to high. */
  colors: string[];
}

export interface Example {
  title: string;
  url: string;
  description?: string;
}

/** The components a page can replace, and what each is given. */
export interface ComponentProps {
  Header: HeaderProps;
  Choices: object;
  Legend: object;
  StatusBar: object;
  /** Below the map, once a place is chosen. */
  PointPanel: object;
  /** The start page; `over` data that are shown, when others can't be opened. */
  Welcome: { over?: boolean };
  Details: { close(): void };
  /** What the note at the pointer says of one map: its position is the Explorer's. */
  HoverContent: { state: State; hit?: Hit; info: PointerInfo; pane: number };
  Chart: ChartProps;
}
export type Components = { [K in keyof ComponentProps]?: ComponentType<ComponentProps[K]> | null };
const COMPONENTS = ['Header', 'Choices', 'Legend', 'StatusBar', 'PointPanel', 'Welcome', 'Details', 'HoverContent', 'Chart'] as const satisfies (keyof ComponentProps)[];

export interface Panel {
  id: string;
  title: string;
  component: ComponentType;
  /** `below` the map, as a tab beside the chart that shows once a place is chosen, or in the `sidebar`, always. */
  position?: 'below' | 'sidebar';
}

export interface HoverOptions {
  /** Attributes of the grid's cells to tell besides the value and the name; `id` is the cell's id. */
  cell?: string[];
}

export interface HeaderItem {
  id: string;
  component: ComponentType;
}

/** What can be turned off, with all its controls. */
export const FEATURES = [
  'open', 'compare', 'details', 'requests', 'use', 'colors', 'play', 'inspect', 'chart', 'table', 'theme',
  'legend', 'basemaps', 'projection', 'zoom', 'scaleBar', 'statusBar',
] as const;
export type FeatureName = (typeof FEATURES)[number];

export interface ExplorerOptions {
  title?: string;
  /** URL of an image shown before the title. */
  logo?: string;
  /** What to open when the page's address doesn't say: relative to the page, or absolute. */
  source?: string;
  /** Grid files for a `source` that names its grids by fingerprint only. */
  grids?: string[];
  /** Offered on the start page: a list, or the URL of one. */
  examples?: Example[] | string;
  /** Maps to show beneath the data; the first is the default. */
  basemaps?: BasemapChoice[];
  /** The id of the basemap shown at first; null for none. */
  defaultBasemap?: string | null;
  /** Layers over the data, to turn on and off in the same menu; the last is on top. */
  overlays?: OverlayChoice[];
  /** What the note at the pointer says besides the value. */
  hover?: HoverOptions;
  /** Color ramps offered besides the data's own styles. */
  colorRamps?: ColorRamp[];
  /** The most places that can be chosen at once: 8 for a Gulfo server and local files and 1 otherwise, unless given. */
  maxPlaces?: number;
  defaultTheme?: 'system' | 'light' | 'dark';
  /** CSS variables of the theme (`primary`, `radius`, …), for light and dark. */
  cssVars?: { light?: Record<string, string>; dark?: Record<string, string> };
  /** `false` turns a feature off, with all its controls. */
  features?: Partial<Record<FeatureName, boolean>>;
  /** Components in place of the Explorer's own; null for none. */
  components?: Components;
  /** Sections of the page's own, below the map or in the sidebar. */
  panels?: Panel[];
  /** Small additions to the header. */
  headerItems?: HeaderItem[];
  /** Called once, when what the page opens first is there. */
  onReady?(explorer: ExplorerApi): void;
}

/** Styles of OpenStreetMap's data, free for any use: https://openfreemap.org */
const OPENFREEMAP = 'https://tiles.openfreemap.org/styles';

/** What a viewer that adds to these can start from. */
export const defaultBasemaps: BasemapChoice[] = [
  { id: 'plain', title: 'Plain', style: `${OPENFREEMAP}/positron`, dark: { style: `${OPENFREEMAP}/dark` } },
  { id: 'streets', title: 'Streets', style: `${OPENFREEMAP}/bright`, dark: 'invert' },
];

export const defaultColorRamps: ColorRamp[] = [
  { id: 'viridis', title: 'Viridis', colors: ['#440154', '#3b528b', '#21918c', '#5ec962', '#fde725'] },
  { id: 'cividis', title: 'Cividis', colors: ['#00224e', '#414d6b', '#7c7b78', '#bcaf6f', '#fee838'] },
  { id: 'magma', title: 'Magma', colors: ['#000004', '#51127c', '#b73779', '#fc8961', '#fcfdbf'] },
  { id: 'blues', title: 'Blues', colors: ['#f7fbff', '#c6dbef', '#6baed6', '#2171b5', '#08306b'] },
  { id: 'greens', title: 'Greens', colors: ['#f7fcf5', '#c7e9c0', '#74c476', '#238b45', '#00441b'] },
  { id: 'oranges', title: 'Oranges', colors: ['#fff5eb', '#fdd0a2', '#fd8d3c', '#d94801', '#7f2704'] },
  { id: 'red-blue', title: 'Red to blue', colors: ['#b2182b', '#f4a582', '#f7f7f7', '#92c5de', '#2166ac'] },
  { id: 'brown-teal', title: 'Brown to teal', colors: ['#8c510a', '#dfc27d', '#f5f5f5', '#80cdc1', '#01665e'] },
];

const DEFAULTS = {
  title: 'Gulfo Explorer',
  grids: [] as string[],
  examples: [] as Example[] | string,
  basemaps: defaultBasemaps,
  colorRamps: defaultColorRamps,
  defaultTheme: 'system' as const,
  features: {} as Partial<Record<FeatureName, boolean>>,
  overlays: [] as OverlayChoice[],
  components: {} as Components,
  panels: [] as Panel[],
  headerItems: [] as HeaderItem[],
};

/** The options with their defaults. */
export type Settings = ExplorerOptions & Required<Pick<ExplorerOptions, keyof typeof DEFAULTS>>;

/** What is wrong with a value, or undefined. */
type Check = (v: unknown) => string | undefined;

const isObject = (v: unknown): v is Record<string, unknown> => typeof v === 'object' && v !== null && !Array.isArray(v);
const text: Check = (v) => (typeof v === 'string' ? undefined : 'should be text');
const list = (each: (e: unknown) => boolean, what: string): Check => (v) => {
  if (!Array.isArray(v) || !v.every(each)) return `should be a list of ${what}`;
  const ids = v.flatMap((e) => (isObject(e) && 'id' in e ? [e.id] : []));
  const twice = ids.find((id, k) => ids.indexOf(id) !== k);
  return twice === undefined ? undefined : `has two items with the id ${String(twice)}`;
};
const has = (...keys: string[]) => (e: unknown) => isObject(e) && keys.every((k) => typeof e[k] === 'string');
/** What React renders: a function or class, or what `memo` and `forwardRef` make. */
const isComponent = (v: unknown) => typeof v === 'function' || (isObject(v) && '$$typeof' in v);
const from = (...keys: string[]) => (e: unknown) => has('id', 'title')(e) && keys.filter((k) => (e as Record<string, unknown>)[k] !== undefined).length === 1;
const isNames = (v: unknown) => Array.isArray(v) && v.every((n) => typeof n === 'string');
const oneOf = (...values: string[]): Check => (v) => (values.includes(v as string) ? undefined : `should be ${values.slice(0, -1).join(', ')} or ${values.at(-1)}`);
/** What a name that isn't known may have been meant to be. */
function hint(name: string, known: readonly string[]): string {
  const near = known.map((k) => [distance(k.toLowerCase(), name.toLowerCase()), k] as const).sort((a, b) => a[0] - b[0])[0];
  return near && near[0] <= (name.length < 5 ? 1 : 2) ? ` (did you mean ${near[1]}?)` : '';
}

/** How many letters to add, take away or change to make one of the other. */
function distance(a: string, b: string): number {
  let row = Array.from({ length: b.length + 1 }, (_, j) => j);
  for (let i = 1; i <= a.length; i++) {
    const next = [i];
    for (let j = 1; j <= b.length; j++) next.push(Math.min(row[j]! + 1, next[j - 1]! + 1, row[j - 1]! + Number(a[i - 1] !== b[j - 1])));
    row = next;
  }
  return row[b.length]!;
}

const ofObject = (known: readonly string[], good: (v: unknown) => boolean, what: string): Check => (v) => {
  if (!isObject(v)) return `should be an object such as {${known[0]}: …}`;
  const strange = Object.keys(v).filter((k) => !known.includes(k));
  if (strange.length) return `has nothing named ${strange.join(', ')}${hint(strange[0]!, known) || `, only ${known.join(', ')}`}`;
  const bad = Object.keys(v).find((k) => v[k] !== undefined && !good(v[k]));
  return bad && `: ${bad} should be ${what}`;
};

const CHECKS: Record<keyof ExplorerOptions, Check> = {
  title: text,
  logo: text,
  source: text,
  grids: list((e) => typeof e === 'string', 'URLs'),
  examples: (v) => (typeof v === 'string' ? undefined : list(has('title', 'url'), 'objects with a title and a url, or the URL of one')(v)),
  basemaps: list(from('style', 'url', 'wms', 'wmts', 'createLayer'), 'objects with an id, a title and one of style, url, wms, wmts and createLayer'),
  overlays: list(
    (e) => from('url', 'wms', 'wmts', 'createLayer')(e) && ((e as OverlayChoice).hover === undefined || isNames((e as OverlayChoice).hover)),
    'objects with an id, a title, one of url, wms, wmts and createLayer, and maybe hover, a list of names',
  ),
  defaultBasemap: (v) => (v === null || typeof v === 'string' ? undefined : 'should be the id of a basemap, or null'),
  hover: ofObject(['cell'], isNames, 'a list of names'),
  colorRamps: list((e) => has('id', 'title')(e) && Array.isArray((e as ColorRamp).colors), 'objects with an id, a title and colors'),
  maxPlaces: (v) => (Number.isInteger(v) && (v as number) >= 1 ? undefined : 'should be a whole number from 1 to 8'),
  defaultTheme: oneOf('system', 'light', 'dark'),
  cssVars: ofObject(['light', 'dark'], isObject, 'an object of CSS variables'),
  features: ofObject(FEATURES, (v) => typeof v === 'boolean', 'true or false'),
  components: ofObject(COMPONENTS, (v) => v === null || isComponent(v), 'a component or null'),
  panels: list(
    (e) => has('id', 'title')(e) && isComponent((e as Panel).component) && [undefined, 'below', 'sidebar'].includes((e as Panel).position) && (e as Panel).id !== 'chart',
    "objects with an id other than chart, a title, a component and maybe a position, 'below' or 'sidebar'",
  ),
  headerItems: list((e) => has('id')(e) && isComponent((e as HeaderItem).component), 'objects with an id and a component'),
  onReady: (v) => (typeof v === 'function' ? undefined : 'should be a function'),
};

/** The options over the defaults, and what is wrong with those that can't be used, which are left out. */
export function settle(given: ExplorerOptions = {}): { settings: Settings; problems: string[] } {
  if (!isObject(given)) return { settings: DEFAULTS, problems: ['The options should be an object.'] };
  const problems: string[] = [];
  const good: Record<string, unknown> = {};
  for (const [k, v] of Object.entries(given)) {
    // a condition may leave an option out this way
    if (v === undefined) continue;
    const check = Object.hasOwn(CHECKS, k) ? CHECKS[k as keyof ExplorerOptions] : undefined;
    const wrong = check ? check(v) : `is not an option${hint(k, Object.keys(CHECKS))}`;
    if (!wrong) good[k] = v;
    else problems.push(`${k}${wrong.startsWith(':') ? '' : ' '}${wrong}.`);
  }
  return { settings: { ...DEFAULTS, ...good }, problems };
}

/** The examples with absolute URLs. A list at a URL of its own has URLs relative to itself. */
export async function loadExamples(from: Settings['examples'], page = location.href): Promise<Example[]> {
  let base = page;
  let found: unknown = from;
  if (typeof from === 'string') {
    base = new URL(from, page).href;
    const r = await fetch(base, { signal: AbortSignal.timeout(15_000) });
    if (!r.ok) throw new Error(`${base} answered ${r.status}`);
    found = await r.json();
  }
  const wrong = CHECKS.examples(found);
  if (wrong || typeof found === 'string') throw new Error(`the examples ${wrong ?? 'should be a list'}`);
  return (found as Example[]).map((e) => ({ title: e.title, url: normalizeUrl(e.url, base), description: e.description }));
}
