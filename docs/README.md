# Documentation site

The site at <https://datafor-us.github.io/gulfo/>, made with [Astro Starlight](https://starlight.astro.build).

There are two kinds of page:

- **For everyone:** written here, in `src/content/docs`. Keep them short and in plain words.
- **Details:** the API reference and specification, and a few pages elsewhere (`.gitignore` names them), made by `scripts/pages.mjs` from the documents and comments that live with the code (`SPEC.md`, `ANALYSIS.md`, `SERVER.md`, the READMEs, the Python docstrings, `gulfo.h`, `gulfo.f90`). Change those, not the pages, which git ignores. A link or a section number (`SPEC §2.4`) that goes nowhere stops the build.

```sh
npm ci
npm run dev      # http://localhost:4321/gulfo/
npm run build    # checks types and links too
```

It also needs `python3`, to read the docstrings.

The Explorer is built apart (`explorer/`) and copied to `dist/explorer` when the site is published (`.github/workflows/pages.yml`). To have it here, build it, run `npm run build`, then `cp -r ../explorer/app/dist dist/explorer` and `npm run preview`.

- **Sections:** the outer groups of `sidebar` in `astro.config.mjs`. Each is a link at the top, with a sidebar of its own (`src/sections.ts`).
- **Look:** Datafor's visual identity, in `src/styles/theme.css`. The logo is `src/assets/logo.svg` and `public/favicon.svg`. The font is Raleway, in `src/fonts` with its license.
- **Comparison charts:** `benchmarks/format_figures.py` measures the figures and writes `src/data/formats.json`. Check the text of `comparison.mdx` after running it.
