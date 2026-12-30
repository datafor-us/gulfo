// Pack what is published to npm, after `npm run build`, into packed/.
import { execFileSync } from 'node:child_process';
import { mkdirSync, rmSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

const root = fileURLToPath(new URL('..', import.meta.url));
rmSync(`${root}packed`, { recursive: true, force: true });
mkdirSync(`${root}packed`);
const packages = ['client', 'map', 'explorer'].flatMap((name) => ['-w', `@gulfo/${name}`]);
execFileSync('npm', ['pack', ...packages, '--pack-destination', 'packed'], { cwd: root, stdio: 'inherit', shell: process.platform === 'win32' });
