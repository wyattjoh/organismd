# Static assets and websites

An app can serve static files beside its worker, or serve files with no worker code at all. Organism stores the files in your bucket, copies them to the host, and has workerd's built-in assets service answer requests for them. There is no content delivery network in front unless you add one.

## Serve a directory

```ts
yield* Cloudflare.Worker("Site", {
  main: "./worker.ts",
  compatibility: { date: "2026-09-01" },
  assets: {
    directory: "./public",
    notFoundHandling: "404-page",
    runWorkerFirst: ["/api/*"],
  },
});
```

`assets: "./public"` is enough when the defaults suit you. Leave out `main` to deploy files alone.

By default a request that matches a file is answered without running your worker, and everything else goes to the worker. `runWorkerFirst` reverses that, for every path with `true` or for the listed routes. A route starts with `/`, or with `!/` to exclude a path. The worker can fetch files itself through the `ASSETS` binding.

These options follow Cloudflare:

| Option | Purpose |
| --- | --- |
| `htmlHandling` | How `/about` maps to `about.html`, and trailing slashes |
| `notFoundHandling` | `none`, `404-page` or `single-page-application` |
| `headers`, `redirects` | Rules given in code instead of `_headers` and `_redirects` files |
| `base` | Serve the files under a path such as `/docs` |

`_headers`, `_redirects` and `.assetsignore` files in the directory are honored. The older `serveDirectly` option is refused. If the worker has an [access policy](/docs/tailscale#limit-who-can-reach-a-worker), it is checked before any file is served.

## Deploy a framework

Use the matching `Cloudflare.Website` helper. It builds the project, uploads the client files as assets, and deploys the server code as the worker.

| Helper | Use it for |
| --- | --- |
| `Website.Vite` | Single-page apps, and Vite frameworks that target Workers, such as TanStack Start and React Router |
| `Website.Astro` | Astro, including server rendering and sessions |
| `Website.Foldkit` | Foldkit |
| `Website.EffectUI` | Effect UI, with prerendered and server-rendered pages |
| `Website.StaticSite` | Any tool that writes files to a directory |

`StaticSite` covers every generator that produces plain files:

```ts
yield* Cloudflare.Website.StaticSite("Docs", {
  command: "npm run build",
  outdir: "dist",
  assets: { notFoundHandling: "404-page" },
});
```

Astro needs `@alchemy.run/frontend-frameworks`, at the same version as Alchemy, and `astro` in your project. Its session storage becomes a KV namespace in the app.

The Next.js, Nuxt, SvelteKit, Octane, Vinext, Vocs and Waku helpers are refused when you plan. If one of these can export a fully static site, you can deploy that output with `StaticSite`.

### Build rules

The server code must reduce to one JavaScript module, plus any WebAssembly. Organism merges the chunks a framework produces, and the plan fails if it can't.

Secrets never reach a website build. Only plain values from `env` do, and for the Vite, Foldkit and Effect UI helpers only names that start with `VITE_`. Anything the build sees may end up in browser code. Read secrets in the running worker instead; see [secrets](/docs/secrets).

## Where the files live

Each file is stored once in the bucket, named by the SHA-256 hash of its content. A deploy uploads only files the bucket doesn't already have, then checks each one and writes it to the host's disk. Requests are served from that disk, so serving a file doesn't call the bucket.

Assets are deployment data, not app data. They are kept with the deployed code, outside the app's own prefix.

Changing only a file still deploys a new process and moves traffic to it, as described in [deploys](/docs/deploys). The app's reported version doesn't change, because that version covers code and configuration but not file contents.

## Limits

| Item | Limit |
| --- | --- |
| Files | 20,000 |
| Size of one file | 25 MiB |
| Total size | 1 GiB |
| `_headers` or `_redirects` | 100 KiB each |
| Header rules | 100 |
| Redirects | 2,000 static and 100 dynamic |
| `runWorkerFirst` routes | 100, each up to 100 characters |

Symbolic links and special files are refused. Put large media in [R2](/docs/r2) and serve it from a worker.

## Differences from Cloudflare

- **Range requests return the whole file.** A request for part of an asset gets a `200` with the full body, not a `206`. Video seeking and resumable downloads are affected. A worker that reads from R2 can support ranges.
- Files come from your host. Caching headers work in browsers, and in any proxy or CDN you put in front, but Organism has no edge cache.
- An app with only files can't have bindings or `runWorkerFirst`, because it runs no code. Plain `env` values are available to its build and not at run time.
- Preview deployments and gradual rollouts aren't available.
