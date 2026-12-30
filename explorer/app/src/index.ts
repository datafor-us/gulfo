/** Gulfo Explorer, for a page to start and to change. */

import type { ExplorerApi } from '@/lib/api';
import * as use from '@/lib/use';

export { createExplorer } from '@/create';
export type { ExplorerApi as Explorer, Readable } from '@/lib/api';
export {
  defaultBasemaps, defaultColorRamps, type BasemapChoice, type ColorRamp, type ComponentProps, type Components, type Example, type ExplorerOptions, type FeatureName,
  type HeaderItem, type HoverOptions, type OverlayChoice, type Panel, type Settings,
} from '@/lib/options';

// What components of a page's own can use. Hooks render them again when what they return changes.
export const useExplorer: () => ExplorerApi = use.useExplorer;
export { useFeature, useHover, usePane, useView } from '@/lib/use';
export { usePlaceSeries, usePlaceValues, type PlaceDim, type PlaceLine, type PlaceSeries, type PlaceValue } from '@/lib/places';
export type { Hover, Opened, Pane, Pin, View } from '@/lib/explorer';
export type { Compare } from '@/lib/hash';
export type { Look } from '@/lib/look';
export { facts, idText, labelOf, placeText, unitText, valueText } from '@/lib/labels';

// The Explorer's own components, to put something around.
export { DefaultChart, type ChartProps } from '@/components/chart';
export { DefaultChoices } from '@/components/choices';
export { DefaultDetails } from '@/components/details';
export { DefaultHeader, type HeaderProps } from '@/components/header';
export { DefaultLegend } from '@/components/legend';
export { DefaultHoverContent, DefaultStatusBar } from '@/components/map-area';
export { DefaultPointPanel } from '@/components/point';
export { DefaultWelcome } from '@/components/welcome';

// Pieces that look like the rest of it.
export { Badge, Letter } from '@/components/marks';
export { Tip } from '@/components/tip';
export { Button } from '@/components/ui/button';
export { Input } from '@/components/ui/input';
export { Label } from '@/components/ui/label';
export { Switch } from '@/components/ui/switch';
