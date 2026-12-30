# My viewer

A web page that shows [Gulfo](https://github.com/datafor-us/gulfo) data, made with [`@gulfo/explorer`](https://www.npmjs.com/package/@gulfo/explorer).

```sh
npm install
npm run dev      # to work on it
npm run build    # the site, in dist/
```

Edit `src/main.tsx`: first the `title` and the `source`. The [guide](https://github.com/datafor-us/gulfo/blob/main/explorer/GUIDE.md) tells what can be changed and how, and [the example](https://github.com/datafor-us/gulfo/tree/main/explorer/example) has a chart, overlays and more.

## Putting it on the web

`dist/` is a static site that works at any path of any host. The host of the data must allow requests from it (CORS).

- **GitHub Pages:** in the repository's settings, under *Pages*, set the source to *GitHub Actions*. `.github/workflows/pages.yml` then builds and publishes each push to `main`.
- **`gulfo-server`:** `gulfo-server serve DATA --explorer dist` serves the page beside the data, which is then at `source: '../'`.
