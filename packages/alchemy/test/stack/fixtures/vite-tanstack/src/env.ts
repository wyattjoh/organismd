import * as cf from "cloudflare:workers";

// TanStack Start's dev server has no `env` at module scope, so it is read
// through a proxy, as Alchemy's example does.
export const env = new Proxy({} as Record<string, any>, {
  get(_, prop) {
    return (cf.env as Record<string, any>)[prop as string];
  },
});
