// What's drawn beneath the data, and over it: tiles of pictures, or shapes that are drawn in the view's CRS.

import GeoJSON from 'ol/format/GeoJSON.js';
import type BaseLayer from 'ol/layer/Base.js';
import type Layer from 'ol/layer/Layer.js';
import TileLayer from 'ol/layer/Tile.js';
import VectorLayer from 'ol/layer/Vector.js';
import VectorTileLayer from 'ol/layer/VectorTile.js';
import type Projection from 'ol/proj/Projection.js';
import TileWMS from 'ol/source/TileWMS.js';
import VectorSource from 'ol/source/Vector.js';
import XYZ from 'ol/source/XYZ.js';
import type { FlatStyleLike } from 'ol/style/flat.js';

import { reproject } from './reproject.js';

/** Where a layer's pictures or shapes come from: give one of `url`, `wms`, `wmts` and `createLayer`. */
export interface LayerSource {
  /** A template of pictures in Web Mercator tiles, with `{z}`, `{x}` and `{y}`. */
  url?: string;
  /** A Web Map Service: its URL, and what to ask it for. Other parameters, such as `time`, are passed on. */
  wms?: { url: string; layers: string; styles?: string; format?: string; transparent?: boolean; [parameter: string]: string | number | boolean | undefined };
  /** A Web Map Tile Service: the URL of its capabilities, and the layer. */
  wmts?: { url: string; layer: string; style?: string; matrixSet?: string; format?: string };
  /** Makes an OpenLayers layer. It is called for each map, and again when the map's CRS changes. */
  createLayer?(options: { projection: Projection }): BaseLayer;
  /** HTML. */
  attribution?: string;
  /** The last zoom level of `url`. */
  maxZoom?: number;
  opacity?: number;
}

export interface Basemap extends LayerSource {
  /**
   * The URL of a MapLibre style. The layers of its first source of vector tiles are drawn, over
   * its background. Text is in the page's fonts, not the style's own. A style names its own
   * attribution unless one is given.
   */
  style?: string;
}

/** A layer over the data. */
export interface Overlay extends LayerSource {
  /** As for any layer, or the URL of a GeoJSON file. */
  url?: string;
  /** How shapes are drawn: https://openlayers.org/en/latest/apidoc/module-ol_style_flat.html */
  style?: FlatStyleLike;
  /** Properties of its shapes to tell at the pointer. */
  hover?: string[];
}

/** Metres to a pixel at a style's zoom level 0. */
const ZOOM_0 = 78271.51696402048;
const BASEMAP = 'ol-layer gulfo-basemap';
const OVERLAY = 'ol-layer gulfo-overlay';

/** Lines that show on light and dark maps alike. */
const SHAPES: FlatStyleLike = [
  { 'stroke-color': 'rgba(255, 255, 255, 0.7)', 'stroke-width': 4 },
  { 'stroke-color': '#334155', 'stroke-width': 1.75, 'circle-radius': 5, 'circle-fill-color': '#334155', 'circle-stroke-color': '#fff', 'circle-stroke-width': 1.5 },
];

export function basemapLayer(b: Basemap, view: Projection, failed: (e: unknown) => void): BaseLayer {
  let layer: BaseLayer;
  if (b.style && !b.createLayer) {
    const tiles = new VectorTileLayer({ className: BASEMAP, opacity: b.opacity ?? 1, declutter: true });
    void draw(tiles, b, b.style, view).catch(failed);
    layer = tiles;
  } else {
    layer = from(b, view, BASEMAP, failed);
  }
  layer.setZIndex(0);
  return layer;
}

export function overlayLayer(o: Overlay, view: Projection, failed: (e: unknown) => void): BaseLayer {
  if (!o.url || o.createLayer || /\{-?[xyz]\}/.test(o.url)) return from(o, view, OVERLAY, failed);
  const source = new VectorSource({ url: o.url, format: new GeoJSON(), attributions: o.attribution });
  source.on('featuresloaderror', () => failed(new Error(`${o.url} didn't load`)));
  return new VectorLayer({ className: OVERLAY, opacity: o.opacity ?? 1, source, style: o.style ?? SHAPES });
}

/** Hide a layer of a page's own once it fails to draw: the frame it's part of would never complete, and the map would stop. */
function guard(layer: BaseLayer, failed: (e: unknown) => void) {
  for (const l of layer.getLayersArray()) {
    const render = l.render.bind(l);
    l.render = (...args) => {
      try {
        return render(...args);
      } catch (e) {
        l.setVisible(false);
        failed(e);
        return null;
      }
    };
  }
}

function from(s: LayerSource, view: Projection, className: string, failed: (e: unknown) => void): BaseLayer {
  if (s.createLayer) {
    const layer = s.createLayer({ projection: view });
    if (s.opacity !== undefined) layer.setOpacity(s.opacity);
    guard(layer, failed);
    return layer;
  }
  const look = { className, opacity: s.opacity ?? 1 };
  const shared = { attributions: s.attribution, crossOrigin: 'anonymous' };
  if (s.wms) {
    const { url, layers, styles = '', format = 'image/png', transparent = true, ...more } = s.wms;
    const params: Record<string, unknown> = { LAYERS: layers, STYLES: styles, FORMAT: format, TRANSPARENT: transparent };
    for (const [k, v] of Object.entries(more)) if (v !== undefined) params[k.toUpperCase()] = v;
    // servers know Web Mercator, and may not know the data's CRS
    return new TileLayer({ ...look, source: new TileWMS({ ...shared, url, params, projection: 'EPSG:3857' }) });
  }
  if (s.wmts) {
    const layer = new TileLayer({ ...look });
    void tiled(layer, s.wmts, shared).catch(failed);
    return layer;
  }
  return new TileLayer({ ...look, source: new XYZ({ ...shared, url: s.url, maxZoom: s.maxZoom ?? 19 }) });
}

/** Read what a WMTS offers and set the source on the layer. */
async function tiled(layer: Layer, { url, ...o }: NonNullable<LayerSource['wmts']>, shared: { attributions?: string; crossOrigin: string }) {
  const [{ default: WMTSCapabilities }, { default: WMTS, optionsFromCapabilities }] = await Promise.all([import('ol/format/WMTSCapabilities.js'), import('ol/source/WMTS.js')]);
  const r = await fetch(url);
  if (!r.ok) throw new Error(`${url}: ${r.status}`);
  const options = optionsFromCapabilities(new WMTSCapabilities().read(await r.text()), { ...o, projection: 'EPSG:3857' });
  if (!options) throw new Error(`${url} has no layer ${o.layer}`);
  layer.setSource(new WMTS({ ...options, ...shared }));
}

/** Fetch the style and set it, with its tiles, on the layer. */
async function draw(layer: VectorTileLayer, b: Basemap, url: string, view: Projection) {
  // most of its size is for reading styles, which a page without such a basemap needn't load
  const { applyBackground, applyStyle } = await import('ol-mapbox-style');
  const r = await fetch(url);
  if (!r.ok) throw new Error(`${url}: ${r.status}`);
  const style = await r.json();
  const units = view.getMetersPerUnit() ?? 1;
  await applyStyle(layer, style, {
    styleUrl: url,
    // zoom levels are of metres to a pixel, and the view may be in degrees or feet
    resolutions: Array.from({ length: 25 }, (_, z) => ZOOM_0 / 2 ** z / units),
    webfonts: false,
  });
  applyBackground(layer, style);
  const source = layer.getSource();
  if (source) reproject(source, view);
  if (b.attribution) source?.setAttributions(b.attribution);
}
