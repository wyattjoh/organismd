# Static assets and websites

An app can serve static files beside its worker, or files alone with no worker code. They are served from the host's disk, with no content delivery network in front unless you add one.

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

`assets: "./public"` is enough when the defaults suit you. Leave out `main` to deploy files alone. Such an app can't have bindings or `runWorkerFirst`.

By default a request that matches a file doesn't run your worker, and everything else does. `runWorkerFirst` sends requests to the worker first, for every path with `true` or for the listed routes. A route starts with `/`, or with `!/` to exclude a path. The worker can fetch files through the `ASSETS` binding.

These options follow Cloudflare:

| Option | Purpose |
| --- | --- |
| `htmlHandling` | How `/about` maps to `about.html`, and trailing slashes |
| `notFoundHandling` | `none`, `404-page` or `single-page-application` |
| `headers`, `redirects` | Rules given in code instead of `_headers` and `_redirects` files |
| `base` | Serve the files under a path such as `/docs` |

`_headers`, `_redirects` and `.assetsignore` files are honored. An [access policy](/docs/tailscale#limit-who-can-reach-a-worker) on the worker also covers its files.

## Deploy a framework

The matching `Cloudflare.Website` helper builds the project and deploys its files and server code.

| Helper | Use it for |
| --- | --- |
| `Website.Vite` | Single-page apps, and Vite frameworks that target Workers, such as TanStack Start and React Router |
| `Website.Astro` | Astro, including server rendering and sessions |
| `Website.Foldkit` | Foldkit |
| `Website.EffectUI` | Effect UI, with prerendered and server-rendered pages |
| `Website.StaticSite` | Any tool that writes files to a directory |

```ts
yield* Cloudflare.Website.StaticSite("Docs", {
  command: "npm run build",
  outdir: "dist",
  assets: { notFoundHandling: "404-page" },
});
```

Astro needs `astro` and `@alchemy.run/frontend-frameworks` in your project, the latter at the same version as Alchemy.

The Next.js, Nuxt, SvelteKit, Octane, Vinext, Vocs and Waku helpers are refused. If one of these can export a fully static site, deploy that output with `StaticSite`.

### Build rules

The server code must reduce to one JavaScript module, plus any WebAssembly. Organism merges a framework's chunks, and the plan fails if it can't.

Anything the build sees may end up in browser code. Secrets never reach it, but plain `env` values do. The Vite, Foldkit and Effect UI helpers pass only names that start with `VITE_`. Read [secrets](/docs/secrets) in the running worker instead.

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

Symbolic links and special files are refused.

## Differences from Cloudflare

- **Range requests return the whole file**, with a `200` and not a `206`. This affects video seeking and resumable downloads. Put large media in [R2](/docs/r2) and serve it from a worker, which can support ranges.
- Caching headers work in browsers and in any proxy or CDN you add, but Organism has no edge cache.
- Changing only a file still [replaces the app's process](/docs/deploys), but the app's reported version stays the same.
- `serveDirectly` is refused.
