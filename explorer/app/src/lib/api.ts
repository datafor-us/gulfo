// What createExplorer() returns, and what components of a page's own get from useExplorer(). The
// rest of the Explorer class may change with any version.

import type { Choice, Scalar, Selection } from '@gulfo/client';
import type { Viewport } from '@gulfo/map';

import type { Hover, View } from './explorer';
import type { Compare } from './hash';
import type { Look } from './look';
import type { FeatureName, Settings } from './options';

/** A value that changes: read it, and hear of changes. In components, `useView()` and `useHover()` are easier. */
export interface Readable<T> {
  get(): T;
  /** Call `f` after each change. Returns a function that stops it. */
  subscribe(f: () => void): () => void;
}

export interface ExplorerApi {
  /** The options, with their defaults. */
  readonly options: Settings;
  /** What the page shows. */
  readonly view: Readable<View>;
  /** Where the pointer is, and what is there. */
  readonly hover: Readable<Hover | undefined>;
  /** What part of the world the maps show, which they share. */
  readonly viewport: Viewport;
  /** An address that shows the same as the page does now. */
  readonly link: string;
  /** Whether a feature is on. */
  can(feature: FeatureName): boolean;

  /** Open a server, a library, a collection, an analysis or a file. */
  openUrl(url: string, options?: { grids?: string[]; direct?: boolean }): Promise<void>;
  /** Choose data by the names of facets, datasets, arrays and dimensions. What isn't given stays. The map with the focus changes, unless `pane` says which. */
  select(selection: Selection, pane?: number): Promise<void>;
  /** Choose a value of one of the choices in a pane's `state`. */
  choose(choice: Choice, value: Scalar | Scalar[], pane?: number): void;

  /** Choose places by longitude and latitude, in place of those chosen. */
  setPlaces(places: [number, number][]): Promise<void>;
  setBasemap(id: string | null): void;
  setOverlay(id: string, visible: boolean): void;
  /** Show a panel below the map. */
  setPanel(id: string | undefined): void;
  /** Whether to draw in Web Mercator rather than the data's CRS. */
  setMercator(on: boolean): void;
  setOpacity(opacity: number): void;
  setLook(change: Partial<Look>, pane?: number): Promise<void>;
  setCompare(compare: Compare): void;
  /** Show all of the data. */
  fit(): void;

  /** Take the Explorer off the page. */
  destroy(): void;
}
