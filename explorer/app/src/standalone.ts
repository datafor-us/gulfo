// gulfo-explorer.js: all of the Explorer in files that a page can use as they are. What a page
// adds has to use the same React and OpenLayers, so they're here too.

export * from '@/index';

// for values that a component reads from a source itself
export { format, isMissing, shown } from '@gulfo/client';

export { default as React, createElement, Fragment, useCallback, useEffect, useId, useMemo, useRef, useState } from 'react';

export { default as Feature } from 'ol/Feature.js';
export { default as GeoJSON } from 'ol/format/GeoJSON.js';
export { default as Point } from 'ol/geom/Point.js';
export { default as ImageLayer } from 'ol/layer/Image.js';
export { default as TileLayer } from 'ol/layer/Tile.js';
export { default as VectorLayer } from 'ol/layer/Vector.js';
export { bbox } from 'ol/loadingstrategy.js';
export { fromLonLat, transform, transformExtent } from 'ol/proj.js';
export { default as ImageWMS } from 'ol/source/ImageWMS.js';
export { default as TileWMS } from 'ol/source/TileWMS.js';
export { default as VectorSource } from 'ol/source/Vector.js';
export { default as XYZ } from 'ol/source/XYZ.js';
export { default as CircleStyle } from 'ol/style/Circle.js';
export { default as Fill } from 'ol/style/Fill.js';
export { default as Stroke } from 'ol/style/Stroke.js';
export { default as Style } from 'ol/style/Style.js';
export { default as TextStyle } from 'ol/style/Text.js';
