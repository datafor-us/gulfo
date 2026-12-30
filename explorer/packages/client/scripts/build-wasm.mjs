// Build crates/gulfo-wasm into src/wasm: cargo, wasm-bindgen, then wasm-opt.
import { execFileSync } from 'node:child_process';
import { createRequire } from 'node:module';
import { readFileSync, rmSync, statSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const here = dirname(fileURLToPath(import.meta.url));
const repo = join(here, '../../../..');
const out = join(here, '../src/wasm');
const run = (cmd, args) => execFileSync(cmd, args, { cwd: repo, stdio: 'inherit' });

const want = readFileSync(join(repo, 'crates/gulfo-wasm/Cargo.toml'), 'utf8').match(/^wasm-bindgen = "=(.+)"$/m)[1];
let have = '';
try {
  have = execFileSync('wasm-bindgen', ['--version'], { encoding: 'utf8' }).trim().split(' ')[1];
} catch {
  // not installed
}
if (have !== want) {
  console.error(`wasm-bindgen ${want} is needed${have ? `, not ${have}` : ''}: cargo install wasm-bindgen-cli --version ${want} --locked`);
  process.exit(1);
}

run('cargo', ['build', '--locked', '--profile', 'web', '-p', 'gulfo-wasm', '--target', 'wasm32-unknown-unknown']);
rmSync(out, { recursive: true, force: true });
const target = process.env.CARGO_TARGET_DIR ?? join(repo, 'target');
run('wasm-bindgen', ['--target', 'web', '--out-dir', out, join(target, 'wasm32-unknown-unknown/web/gulfo_wasm.wasm')]);
const wasm = join(out, 'gulfo_wasm_bg.wasm');
// the features that browsers have had for years; `--all-features` writes some they lack
const features = ['bulk-memory', 'bulk-memory-opt', 'nontrapping-float-to-int', 'sign-ext', 'mutable-globals', 'reference-types', 'multivalue'];
const opt = join(dirname(createRequire(import.meta.url).resolve('binaryen')), 'bin/wasm-opt');
run(process.execPath, [opt, '-Os', ...features.map((f) => `--enable-${f}`), wasm, '-o', wasm]);
console.log(`${(statSync(wasm).size / 1e6).toFixed(1)} MB`);
