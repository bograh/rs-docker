# tug website

The landing page, docs and benchmarks for tug. It's a static [Astro](https://astro.build) site.

## Work on it

You need Node 22.23.4 or newer.

```sh
npm install
npm run dev      # http://localhost:4321
npm run check    # type check, build, and test the built site
```

## Refresh the data

`src/data/` is generated from the rest of the repo and committed, so that the site builds from this folder alone. Don't edit it by hand.

```sh
npm run data     # latest full run in ../bench/runs, later partial re-runs, and the help text of ../target/release/tug
npm run check
```

- **After changing a command or flag:** rebuild `tug` in release mode, then refresh.
- **After a new benchmark run:** refresh. If a sentence on the benchmarks page is no longer true, a test fails and names it.

## Deploy to Vercel

From this folder:

```sh
vercel --prod
```

To deploy from Git instead, import the repo and set **Root Directory** to `web`. Vercel detects Astro, and no other settings are needed.

Page addresses in the sitemap and metadata use the project's production domain. Set `SITE_URL`, for example `https://example.com`, to override it.
