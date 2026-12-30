// Whether a new project gets a page from what `npm run pack` made: installs the template with these
// packages, outside of the workspace, and builds it. Give a directory to keep the project there.
import { execFileSync } from 'node:child_process';
import { cpSync, existsSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = fileURLToPath(new URL('..', import.meta.url));
const packed = join(root, 'packed');
const keep = process.argv[2] && resolve(process.argv[2]);
if (keep && existsSync(keep)) throw new Error(`${keep} is there already`);
const project = keep ?? mkdtempSync(join(tmpdir(), 'gulfo-template-'));

const run = (...args) => execFileSync('npm', args, { cwd: project, stdio: 'inherit', shell: process.platform === 'win32' });
try {
  const skip = new Set(['node_modules', 'dist'].map((d) => join(root, 'template', d)));
  cpSync(join(root, 'template'), project, { recursive: true, filter: (p) => !skip.has(p) });
  const file = join(project, 'package.json');
  const manifest = JSON.parse(readFileSync(file, 'utf8'));
  for (const name of ['client', 'map', 'explorer']) {
    const tarball = readdirSync(packed).filter((f) => f.startsWith(`gulfo-${name}-`));
    if (tarball.length !== 1) throw new Error(`packed/ should have one gulfo-${name}-VERSION.tgz: run npm run pack`);
    manifest.dependencies[`@gulfo/${name}`] = `file:${join(packed, tarball[0])}`;
  }
  writeFileSync(file, JSON.stringify(manifest, null, 2));
  run('install', '--no-audit', '--no-fund');
  run('run', 'build');
  const assets = readdirSync(join(project, 'dist/assets'));
  for (const kind of ['.wasm', '.css', '.woff2']) if (!assets.some((f) => f.endsWith(kind))) throw new Error(`The build has no ${kind} file`);
  console.log(`The template builds${keep ? `, in ${project}` : ''}.`);
} finally {
  if (!keep) rmSync(project, { recursive: true, force: true });
}
