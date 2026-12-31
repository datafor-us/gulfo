import { getTransform } from 'ol/proj.js';
import { createXYZ } from 'ol/tilegrid.js';
import { expect, test } from 'vitest';

import { projection, WEB_MERCATOR } from '../src/projection.js';
import { interpolated } from '../src/reproject.js';

const crs = (code: string, proj4: string) => projection({ code, proj4, known: true, epsg: null, geographic: false, metres_per_unit: 1 });
const utm = crs('TEST:utm', '+proj=utm +zone=18 +datum=NAD83 +units=m +no_defs');
const albers = crs('TEST:albers', '+proj=aea +lat_1=29.5 +lat_2=45.5 +lat_0=23 +lon_0=-96 +datum=NAD83 +units=m +no_defs');
const polar = crs('TEST:polar', '+proj=stere +lat_0=90 +lat_ts=70 +lon_0=-45 +datum=WGS84 +units=m +no_defs');

test.each([
  ['utm', utm],
  ['albers', albers],
  ['polar', polar],
])('places of vector tiles in %s', (_, to) => {
  let calls = 0;
  const f = getTransform(projection(WEB_MERCATOR), to)!;
  const counted: typeof f = (input, ...rest) => {
    calls += input.length / 2;
    return f(input, ...rest);
  };
  const grid = createXYZ({ tileSize: 512 });
  // -76.3, 38.3
  for (const [z, x, y] of [[0, 0, 0], [3, 2, 3], [6, 18, 24], [10, 294, 394], [14, 4719, 6306]] as const) {
    const extent = grid.getTileCoordExtent([z, x, y]);
    const [w, h] = [extent[2]! - extent[0]!, extent[3]! - extent[1]!];
    // tiles have shapes a little past their edges, and now and then far past them
    const input = Array.from({ length: 20_000 }, (_, i) => {
      const at = ((i * 0.618033988749895 * (i % 2 ? 1 : 1.7)) % 1) * (i % 50 < 2 ? 3 : 1.1) - 0.05;
      return i % 2 ? extent[1]! + at * h : extent[0]! + at * w;
    });
    calls = 0;
    const got = interpolated(counted, extent)(input.slice(), undefined, 2);
    const want = f(input.slice(), undefined, 2);
    let worst = 0;
    for (let i = 0; i < input.length; i += 2) {
      if (!Number.isFinite(want[i]!)) {
        expect(got[i]).toBe(want[i]);
        continue;
      }
      // in pixels there, from how far a pixel to the right is
      const p = f([input[i]!, input[i + 1]!, input[i]! + w / 512, input[i + 1]!], undefined, 2);
      const pixel = Math.hypot(p[2]! - p[0]!, p[3]! - p[1]!);
      if (pixel > 0) worst = Math.max(worst, Math.hypot(got[i]! - want[i]!, got[i + 1]! - want[i + 1]!) / pixel);
    }
    expect(worst).toBeLessThan(0.25);
    if (z >= 6) expect(calls).toBeLessThan(2500);
  }
});
