// Write dist/THIRD_PARTY_LICENSES.txt: the licenses of the npm packages and Rust crates in the build.
import { existsSync, readdirSync, readFileSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const app = join(dirname(fileURLToPath(import.meta.url)), '..');
const root = join(app, '..');
// development packages whose CSS is in the build
const CSS = ['tailwindcss', 'tw-animate-css', 'shadcn'];

const lock = JSON.parse(readFileSync(join(root, 'package-lock.json'), 'utf8')).packages;
/** Where Node finds `name` from the package at `from`. */
function find(name, from) {
  for (let at = from; ; at = at.slice(0, Math.max(0, at.lastIndexOf('/node_modules/')))) {
    const path = `${at && `${at}/`}node_modules/${name}`;
    if (lock[path]) return path;
    if (!at) return undefined;
  }
}

const seen = new Map();
function add(path) {
  const p = lock[path];
  if (seen.has(path)) return;
  seen.set(path, p);
  if (p.link) return add(p.resolved);
  // peers are bundled only where a package of the build asks for them itself
  for (const name of Object.keys({ ...p.dependencies, ...p.optionalDependencies })) {
    const at = find(name, path);
    if (at) add(at);
    else if (!p.optionalDependencies?.[name]) throw new Error(`${name} isn't in package-lock.json`);
  }
}
add('app');
// what the npm package leaves to the page that uses it, this page brings
for (const name of Object.keys(lock.app.peerDependencies)) add(find(name, 'app'));
for (const name of CSS) seen.set(find(name, 'app'), lock[find(name, 'app')]);

const sections = new Map();
const missing = [];
for (const [path, p] of seen) {
  if (!path.includes('node_modules/') || p.link) continue;
  const name = `${path.slice(path.lastIndexOf('node_modules/') + 13)} ${p.version}`;
  const dir = join(root, path);
  if (!existsSync(dir)) continue; // for another platform
  const files = readdirSync(dir).filter((f) => /^(licen[cs]e|copying|notice)/i.test(f)).sort();
  const own = JSON.parse(readFileSync(join(dir, 'package.json'), 'utf8'));
  let text = files.map((f) => readFileSync(join(dir, f), 'utf8').replaceAll('\r\n', '\n').trim()).join('\n\n');
  if (!text) {
    const author = typeof own.author === 'object' ? own.author?.name : own.author?.replace(/ *[<(].*/, '');
    if (!p.license) missing.push(name);
    text = `${p.license}${author ? `\nCopyright (c) ${author}` : ''}\n(the package has no license file)`;
  }
  const key = `${p.license ?? 'see below'}\0${text}`;
  sections.set(key, [...(sections.get(key) ?? []), name]);
}
if (missing.length) throw new Error(`no license is known for ${missing.join(', ')}`);

const rule = '-'.repeat(80);
const out = ['Third-party licenses', '====================', '', 'Gulfo Explorer contains code from the packages below. It is itself licensed under', 'MIT OR Apache-2.0.'];
for (const [key, names] of [...sections].sort(([, a], [, b]) => (a[0] < b[0] ? -1 : 1))) {
  const [license, text] = key.split('\0');
  out.push('', rule, license, `Used by: ${names.sort().join(', ')}`, rule, '', text);
}
out.push('', '', readFileSync(join(root, 'packages/client/THIRD_PARTY_LICENSES'), 'utf8'));
writeFileSync(join(app, 'dist/THIRD_PARTY_LICENSES.txt'), out.join('\n'));
