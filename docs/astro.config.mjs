import { createHash } from 'node:crypto';
import { readFileSync, statSync } from 'node:fs';
import starlight from '@astrojs/starlight';
import { defineConfig } from 'astro/config';
import starlightLinksValidator from 'starlight-links-validator';

// `astro dev` reads this file again when something changes, but Node keeps what it imports: the time makes it new
const script = new URL('./scripts/pages.mjs', import.meta.url);
const { sources, writePages } = await import(`${script.href}?${statSync(script).mtimeMs}`);

const base = '/gulfo';
const made = writePages(base);

export default defineConfig({
  site: 'https://datafor-us.github.io',
  base,
  trailingSlash: 'always',
  // `astro dev` keeps rendered pages until its own settings change, and doesn't count the integrations'.
  // Without this, pages from before a change in expressiveCode ask for a style sheet that is gone.
  server: { headers: { 'X-Config': createHash('md5').update(readFileSync(new URL(import.meta.url))).digest('hex') } },
  integrations: [
    {
      name: 'pages-from-documents',
      // while writing, a change in a document changes its pages
      hooks: { 'astro:config:setup': ({ addWatchFile }) => [script, ...sources].forEach((file) => addWatchFile(file)) },
    },
    starlight({
      title: 'Gulfo',
      description: 'One file for many maps of the same place: model runs, scenarios and years, quick to read from anywhere.',
      logo: { src: './src/assets/logo.svg', alt: '', replacesTitle: true },
      favicon: '/favicon.svg',
      social: [{ icon: 'github', label: 'GitHub', href: 'https://github.com/datafor-us/gulfo' }],
      editLink: { baseUrl: 'https://github.com/datafor-us/gulfo/edit/main/docs/' },
      customCss: ['./src/styles/theme.css'],
      components: {
        Banner: './src/components/Banner.astro',
        Footer: './src/components/Footer.astro',
        Header: './src/components/Header.astro',
        MobileMenuFooter: './src/components/MobileMenuFooter.astro',
        Sidebar: './src/components/Sidebar.astro',
      },
      // code is on black in both themes
      expressiveCode: {
        themes: ['github-dark-default'],
        shiki: { langAlias: { fortran: 'fortran-free-form', ebnf: 'txt' } },
        defaultProps: { frame: 'none' },
        useStarlightUiThemeColors: false,
        styleOverrides: {
          borderRadius: '0',
          borderColor: 'var(--sl-color-gray-5)',
          codeBackground: '#000',
          frames: { shadowColor: 'transparent' },
        },
      },
      head: [
        {
          // The Explorer used to be at this address, and its links hold what they show after the #
          tag: 'script',
          content: `if (/[#&]url=/.test(location.hash)) location.replace('${base}/explorer/' + location.hash);`,
        },
      ],
      // Each group here is a section: a link at the top of every page, and a sidebar of its own (src/sections.ts)
      routeMiddleware: './src/sections.ts',
      sidebar: [
        {
          label: 'Guide',
          items: [
            { label: 'Getting started', items: ['why', 'first-file', 'see-on-a-map', 'concepts', 'comparison'] },
            { label: 'How-to guides', items: ['polygons', 'growing', 'sharing', 'analyses', 'qgis', 'server', 'viewer'] },
            { label: 'Python', items: ['python', 'python-module'] },
            'release-notes',
          ],
        },
        {
          label: 'API reference',
          items: [
            'reference',
            { label: 'Python', items: ['reference/python', 'reference/python-browse', 'reference/python-stream'] },
            {
              label: 'Other languages',
              items: [
                { label: 'Rust (docs.rs)', link: 'https://docs.rs/gulfo' },
                'reference/c',
                'reference/fortran',
                { label: 'JavaScript', slug: 'reference/explorer' },
              ],
            },
            made.spec('SERVER'),
          ],
        },
        {
          label: 'Specification',
          items: [
            'specification',
            made.spec('SPEC'),
            made.spec('ANALYSIS'),
            { label: 'Writing a reader', items: ['specification/conformance', 'specification/reference-reader'] },
          ],
        },
        { label: 'Contributing', items: ['contributing', 'contributing/building', 'contributing/qgis-plugin', 'contributing/releasing'] },
      ],
      // the Explorer is built apart, and joins the site when it's published
      plugins: [starlightLinksValidator({ exclude: [`${base}/explorer/`, `${base}/explorer/#*`, `${base}/explorer/**`] })],
    }),
  ],
});
