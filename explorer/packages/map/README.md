# @gulfo/map

Draw Gulfo data on an [OpenLayers](https://openlayers.org) map: rasters and polygons, in the data's own CRS or in Web Mercator. It needs WebGL 2 and no framework. Pages import `ol/ol.css`.

`GulfoMap` shows one array at a time ([an example](https://github.com/datafor-us/gulfo/blob/main/explorer/README.md#the-packages-without-the-explorer)):

- `show({ state, grid })` draws a state of a [`@gulfo/client`](https://www.npmjs.com/package/@gulfo/client) source. What was there stays until the new one is complete. `prepare` and `swap` are its two halves, for playing through time without gaps.
- `restyle(style)` changes the colors without reading again.
- `on('hover' | 'click' | 'busy' | 'error' | 'far', f)` tells of the pixel or cell under the pointer, of loading, and of data too fine to draw at this scale. A hovered cell comes with its `attributes`, and with the `shapes` of the overlays that have `hover`.
- `select`, `inspect`, `setBasemap`, `setOpacity` and `image` mark a cell, show the grid, and so on.
- `setBasemap` takes tile pictures (`url`) or a MapLibre style of vector tiles (`style`), and draws either in the data's own CRS.
- `setOverlays` puts layers over the data: GeoJSON, tiles, WMS, WMTS or an OpenLayers layer.
- The data's [`attribution`](https://github.com/datafor-us/gulfo/blob/main/SPEC.md#27-attributes) is in the map's corner with that of the basemap, and in the picture `image` makes. `setAttribution` adds others.
- `map.ol` is the OpenLayers map, for layers and controls of your own.

Maps made with the same `Viewport` move together.
