import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { mkdir, mkdtemp, readFile, rm, stat } from "node:fs/promises";
import path from "node:path";
import * as BunServices from "@effect/platform-bun/BunServices";
import { AuthProviders, getAuthProvider, ProfileStore, ProfileStoreLive } from "alchemy/Auth";
import { Interaction, layerNonInteractive } from "alchemy/Interaction";
import * as ConfigProvider from "effect/ConfigProvider";
import * as SecureRandom from "effect/crypto/SecureRandom";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as Redacted from "effect/Redacted";
import * as FetchHttpClient from "effect/http/FetchHttpClient";
import type * as HttpClient from "effect/http/HttpClient";
import { Organism as ConsoleOrganism } from "../../../console/src/organism.ts";
import { credentials, OrganismAuth, type OrganismCredentials } from "../../src/auth.ts";
import { fromEnv, settings } from "../../src/client.ts";
import { envConfig, workerEnv } from "../../src/env.ts";

const token = "organism-profile-test-secret";
let home: string;
const previousHome = process.env.ALCHEMY_HOME;

beforeAll(async () => {
  const scratch = path.resolve(import.meta.dirname, "../../../../.scratch");
  await mkdir(scratch, { recursive: true });
  home = await mkdtemp(path.join(scratch, "organism-auth-"));
  process.env.ALCHEMY_HOME = home;
});
afterAll(async () => {
  if (previousHome === undefined) delete process.env.ALCHEMY_HOME;
  else process.env.ALCHEMY_HOME = previousHome;
  await rm(home, { recursive: true, force: true });
});

const run = <A, E>(
  effect: Effect.Effect<A, E, AuthProviders | ProfileStore | Interaction>,
  env: Record<string, string> = {},
) =>
  Effect.runPromise(
    effect.pipe(
      Effect.provide(
        Layer.mergeAll(OrganismAuth, ProfileStoreLive, layerNonInteractive()).pipe(
          Layer.provideMerge(Layer.succeed(AuthProviders, {})),
          Layer.provideMerge(BunServices.layer),
          // Alchemy's credentials lock draws its owner token from it.
          Layer.provideMerge(SecureRandom.layerWebCrypto),
        ),
        { local: true },
      ),
      Effect.provideService(ConfigProvider.ConfigProvider, ConfigProvider.fromEnvRecord(env)),
      Effect.scoped,
    ),
  );

const configure = Effect.fn(function* (name: string, url: string) {
  const profiles = yield* ProfileStore;
  if (!(yield* profiles.getProfile(name))) yield* profiles.createProfile(name);
  const auth = yield* getAuthProvider("Organism");
  const values = yield* auth.configureWith!(name, {
    method: "stored",
    values: { url, apiToken: token },
  });
  yield* (yield* ProfileStore).setProviderConfig(name, "Organism", values);
});

const plain = (connection: OrganismCredentials) => ({
  url: connection.url,
  token: Redacted.value(connection.token),
});

describe("Organism profiles", () => {
  test("registers lazily and declares redacted fields and CI variables", async () => {
    const auth = await run(getAuthProvider("Organism"));
    expect(auth.configureMethods?.[0].fields.map(({ name, secret }) => ({ name, secret }))).toEqual(
      [
        { name: "url", secret: undefined },
        { name: "apiToken", secret: true },
      ],
    );
    expect(auth.environment).toEqual([
      { name: "ORGANISM_URL", required: true },
      { name: "ORGANISM_API_TOKEN", required: true, secret: true },
    ]);
  });

  test("resolves the selected profile and uses it for API requests", async () => {
    const server = Bun.serve({
      port: 0,
      fetch: (request) => {
        expect(request.headers.get("authorization")).toBe(`Bearer ${token}`);
        return Response.json({ id: "profile-organism" });
      },
    });
    try {
      await run(configure("selected", server.url.href));
      const connection = await run(settings(), { ALCHEMY_PROFILE: "selected" });
      expect(connection).toEqual({ url: server.url.href.replace(/\/$/, ""), token });
      expect(
        await run(fromEnv().pipe(Effect.flatMap((client) => client.organismId())), {
          ALCHEMY_PROFILE: "selected",
        }),
      ).toBe("profile-organism");
      const file = path.join(home, "profiles/selected/organism.json");
      expect((await stat(file)).mode & 0o777).toBe(0o600);
    } finally {
      server.stop(true);
    }
  });

  test("complete environment overrides profiles, partial environment does not mix", async () => {
    await run(configure("precedence", "https://profile.example/api///"));
    const env = { ALCHEMY_PROFILE: "precedence", ORGANISM_URL: "https://env.example" };
    expect(plain(await run(credentials(), env))).toEqual({
      url: "https://profile.example/api",
      token,
    });
    expect(plain(await run(credentials(), { ...env, ORGANISM_API_TOKEN: "env-token" }))).toEqual({
      url: "https://env.example",
      token: "env-token",
    });
    expect(
      plain(
        await run(credentials(), { ALCHEMY_PROFILE: "precedence", ORGANISM_API_TOKEN: "other" }),
      ),
    ).toEqual({ url: "https://profile.example/api", token });
  });

  test("CI never falls back to a stored profile", async () => {
    await run(configure("ci", "https://profile.example"));
    await expect(run(credentials(), { ALCHEMY_PROFILE: "ci", CI: "true" })).rejects.toThrow(
      "set ORGANISM_URL",
    );
    expect(
      plain(
        await run(credentials(), {
          ALCHEMY_PROFILE: "ci",
          CI: "true",
          ORGANISM_URL: "https://ci.example/",
          ORGANISM_API_TOKEN: "ci-token",
        }),
      ),
    ).toEqual({ url: "https://ci.example", token: "ci-token" });
  });

  test("standalone clients still use environment credentials without a profile registry", async () => {
    const connection = await Effect.runPromise(
      credentials().pipe(
        Effect.provideService(
          ConfigProvider.ConfigProvider,
          ConfigProvider.fromEnvRecord({
            ORGANISM_URL: "https://standalone.example///",
            ORGANISM_API_TOKEN: token,
          }),
        ),
      ),
    );
    expect(plain(connection)).toEqual({ url: "https://standalone.example", token });
    await expect(
      Effect.runPromise(
        credentials().pipe(
          Effect.provideService(ConfigProvider.ConfigProvider, ConfigProvider.fromUnknown({})),
        ),
      ),
    ).rejects.toThrow("profile edit");
  });

  test("missing profiles and provider entries report actionable errors", async () => {
    await expect(run(credentials(), { ALCHEMY_PROFILE: "missing" })).rejects.toThrow(
      "profile create",
    );
    await expect(run(credentials(), { ALCHEMY_PROFILE: "default" })).rejects.toThrow("profile");
  });

  test("validates saved connections too and never echoes URL credentials", async () => {
    await run(ProfileStore.use((store) => store.createProfile("edited")));
    for (const url of [
      "not-a-url",
      "http://",
      "ftp://host",
      `https://user:${token}@host`,
      "https://host?token=secret",
      "https://host/#fragment",
    ]) {
      await expect(run(configure("invalid", url))).rejects.toThrow("url");
      await run(
        ProfileStore.use((store) =>
          store.setProviderConfig("edited", "Organism", {
            method: "stored",
            url,
            apiToken: token,
          }),
        ),
      );
      const message = await run(
        credentials().pipe(Effect.catch((error) => Effect.succeed(error.message))),
        {
          ALCHEMY_PROFILE: "edited",
        },
      );
      expect(message).toBeString();
      expect(message).not.toContain(token);
      expect(message).not.toContain("token=secret");
    }
    await expect(run(configure("invalid", "https://host"), {})).resolves.toBeUndefined();
  });

  test("details mask tokens and Worker env keeps profile tokens out of Artifacts", async () => {
    await run(configure("redaction", "https://profile.example"));
    const details = await run(
      Effect.gen(function* () {
        const auth = yield* getAuthProvider("Organism");
        const store = yield* ProfileStore;
        return yield* auth.details("redaction", store.loadProviderConfig(auth, "redaction"));
      }),
    );
    expect(JSON.stringify(details)).not.toContain(token);
    const connection = await run(credentials(), { ALCHEMY_PROFILE: "redaction" });
    const classified = workerEnv(
      {
        ORGANISM_URL: connection.url,
        ORGANISM_API_TOKEN: connection.token,
      },
      [],
      undefined,
    );
    expect(classified.secrets).toEqual({ ORGANISM_API_TOKEN: token });
    expect(classified.plain).toEqual({ ORGANISM_URL: "https://profile.example" });
    expect(JSON.stringify(envConfig(classified))).not.toContain(token);
  });

  test("the console resolves its explicit bindings only at request time", async () => {
    const organism = await Effect.runPromise(
      ConsoleOrganism.pipe(
        Effect.provideService(ConfigProvider.ConfigProvider, ConfigProvider.fromUnknown({})),
      ),
    );
    const server = Bun.serve({
      port: 0,
      fetch: (request) => {
        expect(request.headers.get("authorization")).toBe(`Bearer ${token}`);
        return new URL(request.url).pathname === "/events"
          ? new Response(`${JSON.stringify({ id: "console-organism" })}\n`, {
              headers: { "content-type": "application/x-ndjson" },
            })
          : new Response(null, { status: 404 });
      },
    });
    const runtime = <A, E>(effect: Effect.Effect<A, E, HttpClient.HttpClient>) =>
      Effect.runPromise(
        effect.pipe(
          Effect.provide(FetchHttpClient.layer),
          Effect.provideService(
            ConfigProvider.ConfigProvider,
            ConfigProvider.fromEnvRecord({
              ORGANISM_URL: server.url.href.replace(/\/$/, ""),
              ORGANISM_API_TOKEN: token,
            }),
          ),
        ),
      );
    try {
      const snapshots: unknown[] = [];
      await runtime(organism.watch((snapshot) => Effect.sync(() => snapshots.push(snapshot))));
      expect(snapshots).toEqual([{ id: "console-organism" }]);
      expect(await runtime(organism.workers("missing"))).toBeUndefined();
    } finally {
      server.stop(true);
    }
  });

  test("CLI discovers Organism from the console stack without credentials or API access", async () => {
    const cwd = path.resolve(import.meta.dirname, "../../../console");
    const cli = path.resolve(cwd, "../node_modules/alchemy/bin/cli.js");
    const runtimeToken = "console-runtime-test-secret";
    const invokeWith = async (env: Record<string, string>, ...args: string[]) => {
      const proc = Bun.spawn([process.execPath, cli, ...args, "--no-input"], {
        cwd,
        env: {
          ...process.env,
          ALCHEMY_HOME: path.join(home, "cli"),
          CI: "false",
          ORGANISM_URL: "",
          ORGANISM_API_TOKEN: "",
          // Blank counts as unset: profile commands must work without it.
          ORGANISM_RUNTIME_TOKEN: "",
          ALCHEMY_PROFILE: "default",
          PROFILE_TEST_TOKEN: token,
          ...env,
        },
        stdout: "pipe",
        stderr: "pipe",
      });
      const timer = setTimeout(() => proc.kill(), 20_000);
      try {
        const [stdout, stderr, code] = await Promise.all([
          new Response(proc.stdout).text(),
          new Response(proc.stderr).text(),
          proc.exited,
        ]);
        expect(`${stdout}\n${stderr}`).not.toContain(token);
        expect(`${stdout}\n${stderr}`).not.toContain(runtimeToken);
        expect(code, `${stdout}\n${stderr}`).toBe(0);
        return stdout;
      } finally {
        clearTimeout(timer);
      }
    };
    const invoke = (...args: string[]) => invokeWith({}, ...args);
    await invoke("profile", "create", "organism");
    await invoke(
      "profile",
      "edit",
      "--profile",
      "organism",
      "--add",
      "Organism",
      "--method",
      "stored",
      "--set",
      "url=https://organism.example/api",
      "--set",
      "apiToken=env:PROFILE_TEST_TOKEN",
    );
    expect(await invoke("profile", "show", "--profile", "organism")).toContain("Organism");
    const saved = JSON.parse(
      await readFile(path.join(home, "cli/profiles/organism/organism.json"), "utf8"),
    );
    expect(saved.values).toEqual({
      method: "stored",
      url: "https://organism.example/api",
      apiToken: token,
    });

    const requests: { method: string; path: string }[] = [];
    const server = Bun.serve({
      port: 0,
      fetch: (request) => {
        expect(request.headers.get("authorization")).toBe(`Bearer ${token}`);
        const pathname = new URL(request.url).pathname;
        requests.push({ method: request.method, path: pathname });
        if (pathname.endsWith("/lease")) {
          if (request.method === "DELETE") return new Response(null, { status: 204 });
          return Response.json({
            token: "test-lease",
            holder: "test",
            ttlSeconds: 60,
            expiresAt: Date.now() + 60_000,
          });
        }
        if (pathname === "/version") return Response.json({ version: 5 });
        if (pathname === "/status") {
          return Response.json({ id: "test-organism", workerdCommitVersion: 1 });
        }
        if (pathname.startsWith("/apps/"))
          return Response.json({ error: "not found" }, { status: 404 });
        if (pathname.endsWith("/resources") || pathname.endsWith("/replaced-resources"))
          return Response.json([]);
        return Response.json(null);
      },
    });
    try {
      await invoke(
        "profile",
        "edit",
        "--profile",
        "organism",
        "--reconfigure",
        "Organism",
        "--method",
        "stored",
        "--set",
        `url=${server.url.href}`,
        "--set",
        "apiToken=env:PROFILE_TEST_TOKEN",
      );
      const fixture = path.join(import.meta.dirname, "fixtures/profile-stack.ts");
      await invoke("plan", "--config", fixture, "--profile", "organism", "--stage", "profile-test");
      const consoleConfig = path.resolve(cwd, "alchemy.run.ts");
      // Unlike discovery, planning the console needs the token it runs on.
      const fallback = await invokeWith(
        { ORGANISM_RUNTIME_TOKEN: runtimeToken },
        "plan",
        "--config",
        consoleConfig,
        "--profile",
        "organism",
        "--stage",
        "profile-test",
        "--detailed",
      );
      expect(fallback).toContain(server.url.href.replace(/\/$/, ""));
      const overridden = await invokeWith(
        { ORGANISM_RUNTIME_TOKEN: runtimeToken, ORGANISM_RUNTIME_URL: "http://127.0.0.1:3004" },
        "plan",
        "--config",
        consoleConfig,
        "--profile",
        "organism",
        "--stage",
        "profile-test",
        "--detailed",
      );
      expect(overridden).toContain("http://127.0.0.1:3004");
      expect(requests).toContainEqual({
        method: "POST",
        path: "/state/stacks/ProfileTest/stages/profile-test/lease",
      });
      expect(requests).toContainEqual({
        method: "DELETE",
        path: "/state/stacks/ProfileTest/stages/profile-test/lease",
      });
      expect(requests.some(({ path }) => path.endsWith("/resources"))).toBe(true);
      expect(
        requests.filter(({ method, path }) => method !== "GET" && !path.endsWith("/lease")),
      ).toEqual([]);
    } finally {
      server.stop(true);
    }
  }, 100_000);
});
