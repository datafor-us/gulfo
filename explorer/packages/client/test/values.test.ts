import { expect, test } from 'vitest';

import { format, isMissing, normalizeUrl, stored, toFloat32 } from '../src/index.js';

test('format', () => {
  const cm = { scale: 0.01, decimals: 2 };
  expect(format(cm, 123)).toBe('1.23');
  expect(format(cm, -0.1)).toBe('0.00');
  expect(format({ scale: 0.001 }, 1234)).toBe('1.234');
  expect(format({ scale: 1 }, Math.fround(0.1), 'float32')).toBe('0.1');
  expect(format({ scale: 1 }, 0.1 + 0.2, 'float64')).toBe('0.30000000000000004');
  expect(format({ scale: 1 }, 9007199254740993n)).toBe('9007199254740993');
  expect(format({ scale: 1 }, -0)).toBe('0');
  expect(stored(cm, 1.23)).toBe(123);
});

test('missing', () => {
  expect(isMissing(NaN, null)).toBe(true);
  expect(isMissing(-1, -1)).toBe(true);
  expect(isMissing(5n, 5)).toBe(true);
  expect([...toFloat32(Int16Array.of(1, -1), -1, -9)]).toEqual([1, -9]);
});

test('normalizeUrl', () => {
  const at = (t: string) => normalizeUrl(t, 'https://maps.example/explorer/?a#b');
  expect(at('localhost:8080')).toBe('http://localhost:8080/');
  expect(at('127.0.0.1:8080/x')).toBe('http://127.0.0.1:8080/x/');
  expect(at('data.example/lib')).toBe('https://data.example/lib/');
  expect(at('https://data.example/a.gulfo#x')).toBe('https://data.example/a.gulfo');
  expect(at('../')).toBe('https://maps.example/');
  expect(at('b.gulfoc')).toBe('https://maps.example/explorer/b.gulfoc');
  expect(() => at('file:///a.gulfo')).toThrow('http');
});
