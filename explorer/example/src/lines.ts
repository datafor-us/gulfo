import Feature from 'ol/Feature.js';
import LineString from 'ol/geom/LineString.js';
import VectorLayer from 'ol/layer/Vector.js';
import type Projection from 'ol/proj/Projection.js';
import VectorSource from 'ol/source/Vector.js';

const [WEST, SOUTH, EAST, NORTH] = [7.8, 53.9, 8.7, 54.3];
const STEP = 0.1;

const steps = (from: number, to: number, step: number) => Array.from({ length: Math.round((to - from) / step) + 1 }, (_, k) => from + k * step);

/** Lines of longitude and latitude. They bend in the data's CRS, so each has points along the way. */
export function lines({ projection }: { projection: Projection }) {
  const line = (points: number[][], name: string) => new Feature({ name, geometry: new LineString(points).transform('EPSG:4326', projection) });
  const features = [
    ...steps(WEST, EAST, STEP).map((x) => line(steps(SOUTH, NORTH, STEP / 5).map((y) => [x, y]), `${x.toFixed(1)}° E`)),
    ...steps(SOUTH, NORTH, STEP).map((y) => line(steps(WEST, EAST, STEP / 5).map((x) => [x, y]), `${y.toFixed(1)}° N`)),
  ];
  return new VectorLayer({
    className: 'lines',
    source: new VectorSource({ features }),
    style: {
      'stroke-color': 'rgba(100, 116, 139, 0.7)',
      'stroke-width': 1,
      'text-value': ['get', 'name'],
      'text-placement': 'line',
      'text-font': '11px sans-serif',
      'text-fill-color': '#334155',
      'text-stroke-color': '#fffc',
      'text-stroke-width': 3,
    },
  });
}
