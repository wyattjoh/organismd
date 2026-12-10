// The router an App with more than one Worker gets as its last Worker, so
// celld's selector, which decides the one script a Node serves over HTTP,
// ends on it. Like the Entry wrapper (ADR 0005), it is organism's own code
// around the stack's Workers, configured through reserved vars, and it
// imports nothing. It binds each Worker it routes to and sends a request
// whose Host is one of a Worker's public hostnames to that Worker, one whose
// Host names one of the App's Worker Services, by its first label, to that
// Service's Worker, and every other request to the App's default script,
// its anchor's.
// Tailscale Serve and Pingap keep the client's Host, and an external
// ingress is expected to, too; the scheme of `request.url` says nothing, since Serve
// proxies over plain HTTP.
//
// celld fires only the crons of the script it serves, the router, so the
// router declares every Worker's crons and, on each, calls the reserved
// scheduled entrypoint (`SCHEDULED_ENTRYPOINT`) of every Worker declaring
// that cron, over a service binding to that entrypoint: a service binding's
// own `scheduled()` reaches only its own script in celld.
import { createHash } from "node:crypto";
import type { Artifact } from "./client.ts";
import { RESERVED_PREFIX, SCHEDULED_ENTRYPOINT } from "./runtime.ts";
import {
  type WorkerAccess,
  WORKER_ACCESS_RUNTIME,
  WORKER_ACCESS_VERSION,
} from "./worker-access.ts";

/**
 * The script the router deploys under, which no Worker of a routed App may
 * take; organismd reserves it too.
 */
export const ROUTER_SCRIPT = "organism-router";

export const needsRouter = (members: number, gated: boolean) => members > 1 || gated;

/**
 * The var holding the router's routes, as JSON.
 */
export const ROUTES_VAR = `${RESERVED_PREFIX}ROUTES`;
export const ACCESS_VAR = `${RESERVED_PREFIX}ACCESS`;

/**
 * Where an App's router sends requests: each public hostname, and then each
 * Worker Service's name, to the script of its Worker, and anything else to
 * the default script; and which crons it fires on which Worker: each script
 * declaring any, with its crons.
 */
export type Routes = {
  defaultScript: string;
  services: Record<string, string>;
  hostnames?: Record<string, string> | undefined;
  crons?: Record<string, string[]>;
  access?: { app: string; policies: Record<string, WorkerAccess | null> } | undefined;
};

/**
 * The date the router is deployed with. It uses nothing a later date
 * changes, and keeping it fixed keeps its Artifact stable.
 */
const COMPATIBILITY_DATE = "2026-09-01";

/**
 * The router's module. `routes` maps each public hostname, each Worker
 * Service's name, and `defaultScript` the default script, to the binding reaching
 * its Worker;
 * `crons` maps each cron to the Workers declaring it, and `scheduled` each
 * of those Workers to the binding reaching its scheduled entrypoint.
 *
 * A cron runs on every Worker declaring it at once. One failing without
 * calling `noRetry()` fails the router's own run, so celld retries it, and
 * the retry, which carries the same `scheduledTime`, skips the Workers that
 * already ran that occurrence, as long as this isolate remembers them (for
 * a day at most): an evicted isolate retries every Worker.
 */
const routerModule = (
  gated: boolean,
) => `${gated ? `${WORKER_ACCESS_RUNTIME}\nlet accessTable;\n` : ""}let routes;
const DAY_MS = 86400000;
const ran = new Map();
const hostOf = (request) =>
  (request.headers.get("Host") ?? new URL(request.url).host)
    .toLowerCase()
    .replace(/:[0-9]*$/, "")
    .replace(/\\.$/, "");
const denied = () => new Response(null, { status: 403, headers: { "Cache-Control": "no-store" } });
const forward = (request, login) => {
  const email = "Cf-Access-Authenticated-User-Email";
  const jwt = "Cf-Access-Jwt-Assertion";
  if (login == null && !request.headers.has(email) && !request.headers.has(jwt)) return request;
  const forwarded = new Request(request);
  forwarded.headers.delete(email);
  forwarded.headers.delete(jwt);
  if (login != null) forwarded.headers.set(email, login);
  return forwarded;
};
export default {
  fetch(request, env) {
    let target, forwarded;
    try {
      routes ??= ${gated ? "strictJSON" : "JSON.parse"}(env[${JSON.stringify(ROUTES_VAR)}]);
      const host = hostOf(request);
      const hostnames = routes.hostnames ?? {};
      const label = host.split(".")[0];
      const binding = Object.hasOwn(hostnames, host)
        ? hostnames[host]
        : Object.hasOwn(routes.services, label)
          ? routes.services[label]
          : routes.defaultScript;
      if (typeof binding !== "string") return denied();
      target = env[binding];
      if (typeof target?.fetch !== "function") return denied();
      ${
        gated
          ? `accessTable ??= readAccessTable(env[${JSON.stringify(ACCESS_VAR)}], routes);
      const entry = accessTable.bindings.get(binding);
      if (entry === undefined) return denied();
      let login;
      if (entry.policy !== null) {
        const principal = principalOf(request.headers, accessTable.app, entry.script);
        if (principal === undefined || !entry.policy.policies.some((clause) => matches(clause, principal))) return denied();
        login = principal.login;
      }
      forwarded = forward(request, login);`
          : `forwarded = forward(request);`
      }
    } catch {
      return denied();
    }
    return target.fetch(forwarded);
  },
  async scheduled(controller, env) {
    routes ??= ${gated ? "strictJSON" : "JSON.parse"}(env[${JSON.stringify(ROUTES_VAR)}]);
    const { cron, scheduledTime } = controller;
    const crons = routes.crons ?? {};
    const scripts = Object.hasOwn(crons, cron) ? crons[cron] : [];
    for (const [key, occurrence] of ran) {
      if (occurrence.at < scheduledTime - DAY_MS) ran.delete(key);
    }
    const key = scheduledTime + " " + cron;
    const occurrence = ran.get(key) ?? { at: scheduledTime, done: new Set() };
    ran.set(key, occurrence);
    const failures = [];
    let retry = false;
    await Promise.all(
      scripts
        .filter((script) => !occurrence.done.has(script))
        .map(async (script) => {
          let outcome;
          try {
            outcome = await env[routes.scheduled[script]].run({ cron, scheduledTime });
          } catch (error) {
            outcome = { error: String(error?.stack ?? error), noRetry: false };
          }
          if (outcome.error === undefined || outcome.noRetry) occurrence.done.add(script);
          if (outcome.error !== undefined) {
            failures.push("Worker " + script + ": " + outcome.error);
            retry ||= !outcome.noRetry;
          }
        }),
    );
    if (!retry) ran.delete(key);
    if (failures.length > 0) {
      if (!retry) controller.noRetry();
      throw new Error("cron " + JSON.stringify(cron) + " failed on " + failures.join("; "));
    }
  },
};
`;

export const ROUTER_MODULE = routerModule(false);

/**
 * The router's Artifact for `routes`: one service binding per Worker it
 * reaches, named by its position, one to the scheduled entrypoint of each
 * Worker declaring crons, the routes over those bindings, and every
 * Worker's crons as its own, with a digest that changes whenever the
 * Artifact does.
 *
 * @param routes - Where the router sends requests, and which crons it fires.
 * @returns The Artifact to stage, and its digest.
 */
export const routerArtifact = (routes: Routes) => {
  const hostnames = Object.entries(routes.hostnames ?? {});
  const scripts = [
    ...new Set([
      routes.defaultScript,
      ...Object.values(routes.services),
      ...hostnames.map(([, script]) => script),
      ...Object.keys(routes.access?.policies ?? {}),
    ]),
  ];
  const binding = (script: string) => `${RESERVED_PREFIX}WORKER_${scripts.indexOf(script)}`;
  const timed = Object.entries(routes.crons ?? {})
    .filter(([, crons]) => crons.length > 0)
    .sort(([a], [b]) => a.localeCompare(b));
  const scheduledBinding = (index: number) => `${RESERVED_PREFIX}SCHEDULED_${index}`;
  const crons = [...new Set(timed.flatMap(([, crons]) => crons))].sort();
  const access = routes.access;
  // The generated module knows whether a policy table is required. A
  // dropped or malformed table never turns a gated router into an open one.
  const content = access === undefined ? ROUTER_MODULE : routerModule(true);
  const artifact: Artifact = {
    module: { name: "router.js", content },
    wasm: [],
    config: {
      compatibility_date: COMPATIBILITY_DATE,
      services: [
        ...scripts.map((script) => ({ binding: binding(script), service: script })),
        ...timed.map(([script], index) => ({
          binding: scheduledBinding(index),
          service: script,
          entrypoint: SCHEDULED_ENTRYPOINT,
        })),
      ],
      vars: {
        ...(access === undefined
          ? {}
          : {
              [ACCESS_VAR]: JSON.stringify({
                version: WORKER_ACCESS_VERSION,
                app: access.app,
                bindings: Object.fromEntries(
                  Object.entries(access.policies).map(([script, policy]) => [
                    binding(script),
                    { script, policy: policy === null ? null : JSON.stringify(policy) },
                  ]),
                ),
              }),
            }),
        [ROUTES_VAR]: JSON.stringify({
          defaultScript: binding(routes.defaultScript),
          services: Object.fromEntries(
            Object.entries(routes.services).map(([name, script]) => [name, binding(script)]),
          ),
          ...(hostnames.length === 0
            ? {}
            : {
                hostnames: Object.fromEntries(
                  hostnames.map(([hostname, script]) => [hostname, binding(script)]),
                ),
              }),
          ...(timed.length === 0
            ? {}
            : {
                crons: Object.fromEntries(
                  crons.map((cron) => [
                    cron,
                    timed.filter(([, own]) => own.includes(cron)).map(([script]) => script),
                  ]),
                ),
                scheduled: Object.fromEntries(
                  timed.map(([script], index) => [script, scheduledBinding(index)]),
                ),
              }),
        }),
      },
      ...(crons.length === 0 ? {} : { triggers: { crons } }),
    },
  };
  const digest = createHash("sha256").update(JSON.stringify(artifact)).digest("hex");
  return { artifact, digest };
};
