// Finish lib/, the npm package: declarations that find each other without this project's `@/`,
// theme.css, and the licenses of the styles and fonts that were built in.
import { readdirSync, readFileSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { dirname, join, relative } from 'node:path';
import { fileURLToPath } from 'node:url';

const app = join(dirname(fileURLToPath(import.meta.url)), '..');
const types = join(app, 'lib/types');
const require = createRequire(join(app, 'package.json'));
const read = (path) => readFileSync(path, 'utf8');

for (const name of readdirSync(types, { recursive: true }).filter((f) => f.endsWith('.d.ts'))) {
  const file = join(types, name);
  const text = read(file)
    .replaceAll(/^import '.*\.css';\n/gm, '')
    .replaceAll(/(from |import\()(['"])(@\/|\.\.?\/)([^'"]+)\2/g, (_, before, quote, base, path) => {
      const to = join(base === '@/' ? types : join(dirname(file), base), path);
      const short = relative(dirname(file), to).replaceAll('\\', '/');
      return `${before}${quote}${short.startsWith('.') ? '' : './'}${short}.js${quote}`;
    });
  if (text.includes('@/')) throw new Error(`${name} still has an import from @/`);
  writeFileSync(file, text);
}

// For a page that uses Tailwind CSS itself. The two packages that this one builds its styles
// with are copied in: shadcn is a command with many packages of its own.
const packageOf = (name) => {
  for (const dir of require.resolve.paths(name)) {
    try {
      return [join(dir, name), JSON.parse(read(join(dir, name, 'package.json')))];
    } catch {
      // the next directory up may have it
    }
  }
  throw new Error(`${name} isn't installed`);
};
const copies = { 'tw-animate-css': 'dist/tw-animate.css', 'shadcn/tailwind.css': 'dist/tailwind.css' };
let theme = read(join(app, 'src/index.css'));
const rest = [];
for (const [name, path] of Object.entries(copies)) {
  const line = `@import "${name}";\n`;
  if (!theme.includes(line)) throw new Error(`index.css doesn't import ${name}`);
  theme = theme.replace(line, '');
  rest.push(read(join(packageOf(name.split('/')[0])[0], path)));
}
// what an @import can't follow
const imports = theme.lastIndexOf('@import');
const after = theme.indexOf('\n', imports) + 1;
writeFileSync(join(app, 'lib/theme.css'), [theme.slice(0, after), '@source "./index.js";', ...rest, theme.slice(after)].join('\n'));

const licenses = ['tailwindcss', 'tw-animate-css', 'shadcn', '@fontsource-variable/geist'].map((name) => {
  const [dir, { version }] = packageOf(name);
  const file = readdirSync(dir).find((f) => /^licen[cs]e/i.test(f));
  if (!file) throw new Error(`${name} has no license file`);
  return `${name} ${version}\n${'-'.repeat(80)}\n${read(join(dir, file)).replaceAll('\r\n', '\n').trim()}`;
});
writeFileSync(join(app, 'lib/THIRD_PARTY_LICENSES.txt'), ['The styles and fonts in this package contain code from the packages below.', ...licenses, ''].join('\n\n'));
