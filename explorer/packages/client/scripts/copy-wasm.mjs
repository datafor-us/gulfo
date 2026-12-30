// tsc leaves the generated WebAssembly out of dist
import { cpSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = join(dirname(fileURLToPath(import.meta.url)), '..');
cpSync(join(root, 'src/wasm'), join(root, 'dist/wasm'), { recursive: true, filter: (p) => !p.endsWith('.gitignore') && !p.endsWith('package.json') });
