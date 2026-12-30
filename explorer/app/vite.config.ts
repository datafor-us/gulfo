import { readFileSync } from 'node:fs';

import tailwindcss from '@tailwindcss/vite';
import react from '@vitejs/plugin-react';
import { defineConfig, type Plugin } from 'vite';

const ENTRY = 'src/standalone.ts';

/**
 * Builds gulfo-explorer.js and .css under those names, for index.html and main.js to use as they are:
 * a viewer has a main.js of its own. While developing, the same names lead to the source.
 */
function standalone(): Plugin {
  return {
    name: 'gulfo-standalone',
    configureServer(server) {
      server.middlewares.use((req, res, next) => {
        const [path] = (req.url ?? '').split('?');
        if (path === '/gulfo-explorer.js') req.url = `/${ENTRY}`;
        // the source brings its styles along
        if (path !== '/gulfo-explorer.css') return next();
        res.setHeader('Content-Type', 'text/css');
        res.end();
      });
    },
    generateBundle() {
      this.emitFile({ type: 'asset', fileName: 'index.html', source: readFileSync(new URL('./index.html', import.meta.url), 'utf8') });
    },
  };
}

const { dependencies, peerDependencies } = JSON.parse(readFileSync(new URL('./package.json', import.meta.url), 'utf8')) as Record<string, Record<string, string>>;
const packages = Object.keys({ ...dependencies, ...peerDependencies });

/** `vite build` makes the page, in dist/; `vite build --mode lib` the npm package, in lib/, which leaves other packages to the page that uses it. */
export default defineConfig(({ mode }) => {
  const lib = mode === 'lib';
  const name = lib ? 'index' : 'gulfo-explorer';
  const css = lib ? 'style.css' : 'gulfo-explorer.css';
  return {
    // the same build works at any path
    base: './',
    publicDir: lib ? false : 'public',
    plugins: [react(), tailwindcss(), !lib && standalone()],
    resolve: {
      alias: { '@': new URL('./src', import.meta.url).pathname },
      conditions: lib ? undefined : ['gulfo-source', 'module', 'browser', 'development|production'],
    },
    worker: { format: 'es' },
    build: {
      target: 'es2023',
      outDir: lib ? 'lib' : 'dist',
      minify: lib ? false : undefined,
      cssMinify: true,
      chunkSizeWarningLimit: 1500,
      cssCodeSplit: false,
      rolldownOptions: {
        input: lib ? 'src/index.ts' : ENTRY,
        external: (id: string) => lib && !id.endsWith('.css') && packages.some((p) => id === p || id.startsWith(`${p}/`)),
        preserveEntrySignatures: 'strict',
        output: {
          entryFileNames: `${name}.js`,
          assetFileNames: (a) => (a.names.some((n) => n.endsWith('.css')) ? css : 'assets/[name]-[hash][extname]'),
        },
      },
    },
    server: { host: '127.0.0.1' },
  };
});
