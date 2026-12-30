/** Draw Gulfo data on an OpenLayers map: pixels and polygons, in the data's own CRS or another. */

export type { Basemap, LayerSource, Overlay } from './basemap.js';
export { GulfoMap, type Drawing, type Hit, type MapEvents, type Mark, type PointerInfo, type Shape, type Subject } from './map.js';
export { classOf, FALLBACK, limits, needs, Painter, type Scale } from './painter.js';
export { extentIn, projection, related, Viewport, WEB_MERCATOR, type Place } from './projection.js';
