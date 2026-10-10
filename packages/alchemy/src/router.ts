// The router an App with more than one Worker gets as its last Worker, so
// celld's selector, which decides the one script a Node serves over HTTP,
// ends on it. Like the Entry wrapper (ADR 0005), it is organism's own code
// around the stack's Workers, configured through reserved vars, and it
// imports nothing. It binds each Worker it routes to and sends a request
// whose Host names one of the App's Worker Services, by its first label, to
// that Service's Worker, and every other request to the Primary Worker.
// Tailscale Serve keeps the client's Host, and an external ingress is
// expected to, too; the scheme of `request.url` says nothing, since Serve
// proxies over plain HTTP.
import { createHash } from "node:crypto";
import type { Artifact } from "./client.ts";
import { RESERVED_PREFIX } from "./runtime.ts";

/**
 * The script the router deploys under, which no Worker of a routed App may
 * take; organismd reserves it too.
 */
export const ROUTER_SCRIPT = "organism-router";

/**
 * The var holding the router's routes, as JSON.
 */
export const ROUTES_VAR = `${RESERVED_PREFIX}ROUTES`;

/**
 * Where an App's router sends requests: each Worker Service's name to the
 * `workerName` of its Worker, and anything else to the Primary Worker's.
 */
export type Routes = { primary: string; workerServices: Record<string, string> };

/**
 * The date the router is deployed with. It uses nothing a later date
 * changes, and keeping it fixed keeps its Artifact stable.
 */
const COMPATIBILITY_DATE = "2026-09-01";

/**
 * The router's module. `routes` maps each Worker Service's name, and
 * `primary` the Primary Worker, to the binding reaching its Worker.
 */
export const ROUTER_MODULE = `let routes;
const labelOf = (request) => {
  const host = request.headers.get("Host") ?? new URL(request.url).host;
  return host.split(".")[0].split(":")[0].toLowerCase();
};
export default {
  fetch(request, env) {
    routes ??= JSON.parse(env[${JSON.stringify(ROUTES_VAR)}]);
    const label = labelOf(request);
    const binding = Object.hasOwn(routes.services, label) ? routes.services[label] : routes.primary;
    return env[binding].fetch(request);
  },
};
`;

/**
 * The router's Artifact for `routes`: one service binding per Worker it
 * reaches, named by its position, and the routes over those bindings, with
 * a digest that changes whenever the Artifact does.
 *
 * @param routes - Where the router sends requests.
 * @returns The Artifact to stage, and its digest.
 */
export const routerArtifact = (routes: Routes) => {
  const scripts = [...new Set([routes.primary, ...Object.values(routes.workerServices)])];
  const binding = (script: string) => `${RESERVED_PREFIX}WORKER_${scripts.indexOf(script)}`;
  const artifact: Artifact = {
    module: { name: "router.js", content: ROUTER_MODULE },
    wasm: [],
    config: {
      compatibility_date: COMPATIBILITY_DATE,
      services: scripts.map((script) => ({ binding: binding(script), service: script })),
      vars: {
        [ROUTES_VAR]: JSON.stringify({
          primary: binding(routes.primary),
          services: Object.fromEntries(
            Object.entries(routes.workerServices).map(([name, script]) => [name, binding(script)]),
          ),
        }),
      },
    },
  };
  const digest = createHash("sha256").update(JSON.stringify(artifact)).digest("hex");
  return { artifact, digest };
};
