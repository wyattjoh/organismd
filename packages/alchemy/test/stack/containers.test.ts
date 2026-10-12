import { afterAll, describe, expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { api, appFor, expectSuccess, serve, keys, object, stack, stackSource } from "./harness.ts";

// A deploy pulls the image and starts Nodes; a first request starts the
// container.
const DEPLOY_TIMEOUT = 300_000;

/**
 * A Worker whose `Web` Durable Object is a stock `@cloudflare/containers`
 * Container running busybox's HTTP server, which serves the first line of
 * busybox's banner (its version). Each path is its own container.
 */
const webWorker = `
import { Container, getContainer } from "@cloudflare/containers";

export class Web extends Container {
  defaultPort = 8080;
  entrypoint = ["sh", "-c", "mkdir -p /www && busybox | head -n 1 > /www/index.html && exec httpd -f -p 8080 -h /www"];
}

export default {
  fetch(request, env) {
    const { pathname } = new URL(request.url);
    return getContainer(env.Web, pathname).fetch(new Request("http://container/"));
  },
};
`;

/**
 * A stack serving {@link webWorker}, its Container declared with
 * `container` (the props' source) or, as `env`, its whole env, its App with
 * `organism.memoryMb`, and `preamble` run before the Worker's declaration.
 */
const webStack = (
  container: string,
  options: { memoryMb?: number; preamble?: string; env?: string } = {},
) =>
  stackSource({
    preamble: options.preamble,
    workerProps: `env: ${options.env ?? `{ Web: Cloudflare.Container("Web", ${container}) }`},
      organism: { memoryMb: ${options.memoryMb ?? 512} },`,
  });

// The Container's name waits on a KV namespace's output, so its precreate
// runs while that prop is unresolved, as with any slow upstream.
const delayed = { preamble: `const cache = yield* Cloudflare.KV.Namespace("Cache");` };

/**
 * Whether the docker CLI reaches a container engine, which `celld deploy`
 * pulls images with; says why the test skips when it doesn't.
 */
const engineReachable = (test: string) => {
  const info = spawnSync("docker", ["info", "--format", "{{.ServerVersion}}"], {
    timeout: 10_000,
    encoding: "utf8",
  });
  if (info.status === 0) {
    return true;
  }
  const reason = info.error?.message ?? info.stderr.trim();
  console.warn(`SKIPPED ${test}: no container engine is reachable (${reason})`);
  return false;
};

/**
 * Whether the Organism confines its Nodes, which can't run containers yet;
 * says why the test skips when it does.
 */
const sandboxed = async (test: string) => {
  const { body } = await api("GET", "/status");
  if (body.sandbox?.mode !== "landlock") {
    return false;
  }
  console.warn(`SKIPPED ${test}: the Organism's Nodes run under sandbox.mode "landlock"`);
  return true;
};

/**
 * celld's warning when a Node can't fence its container bridges, after which
 * no container starts on it.
 */
const UNFENCED = "the container bridges are not fenced";

/**
 * The line where App `app`'s Node logged the known host problem, celld
 * 0.6.0's fence image (nftables 1.0.9) segfaulting on the host's existing
 * nftables ruleset; `undefined` when it logged no fence failure. Throws on any
 * other fence failure, which is a real one.
 */
const hostCannotFence = (app: string) => {
  const path = process.env.ORGANISM_TEST_DAEMON_LOG;
  if (path === undefined) {
    return undefined;
  }
  const lines = readFileSync(path, "utf8")
    .split("\n")
    .filter((line) => line.startsWith(`[${app}/`) && line.includes(UNFENCED));
  const other = lines.find(
    (line) =>
      !(
        line.includes("the fence container exited with 139") && line.includes("Segmentation fault")
      ),
  );
  if (other !== undefined) {
    throw new Error(`App ${app}'s Node couldn't fence its container bridges: ${other}`);
  }
  return lines[0];
};

/**
 * The Artifacts staged since `before` whose config declares containers.
 */
const containerArtifacts = async (before: string[]) => {
  const staged = (await keys("_organism/artifacts")).filter(
    (key) => key.endsWith(".json") && !before.includes(key),
  );
  const artifacts = await Promise.all(staged.map((key) => object(key)));
  return artifacts.filter((artifact) => artifact?.config?.containers !== undefined);
};

describe("a stock Container Durable Object", () => {
  const web = stack({
    "alchemy.run.ts": webStack(
      `{ image: "docker.io/library/busybox:1.37", maxInstances: 2, name: cache.title }`,
      delayed,
    ),
    "worker.ts": webWorker,
  });
  afterAll(() => web.dispose(), DEPLOY_TIMEOUT);

  const name = "a_stock_container_answers_on_its_node_and_a_new_tag_redeploys";
  test(
    "answers on its Node's port, and a changed image tag redeploys",
    async () => {
      if (!engineReachable(name) || (await sandboxed(name))) {
        if (process.env.ORGANISM_REQUIRE_CONTAINER_SERVING) {
          throw new Error(
            "container serving is required, but this Organism can't serve containers",
          );
        }
        return;
      }
      const before = await keys("_organism/artifacts");
      expectSuccess("alchemy deploy", await web.deploy());
      const app = await appFor(web.stage);
      expect(app?.version).toBeDefined();
      const [artifact] = await containerArtifacts(before);
      expect(artifact.config.containers).toEqual([
        {
          class_name: "Web",
          image: "docker.io/library/busybox:1.37",
          instance_type: "lite",
          max_instances: 2,
        },
      ]);
      expect(artifact.config.migrations).toContainEqual({
        tag: "class:Web",
        new_sqlite_classes: ["Web"],
      });
      // @cloudflare/containers is bundled into the Worker's one module.
      expect(artifact.module.content).toContain("containerFetch");

      const first = await serve(web.stage, "/one");
      let serving = true;
      if (first.status !== 200) {
        const known = hostCannotFence(app!.name);
        if (known === undefined) {
          throw new Error(`the container answered ${first.status}: ${first.body}`);
        }
        if (process.env.ORGANISM_REQUIRE_CONTAINER_SERVING) {
          throw new Error(
            `container serving is required but celld can't fence its container bridges: ${known}`,
          );
        }
        console.warn(
          `SKIPPED ${name} (serving): the host's engine is reachable, but celld can't fence its container bridges here, so no container starts:\n${known}`,
        );
        serving = false;
      } else {
        expect(first.body).toStartWith("BusyBox v1.37");
      }

      web.write(
        "alchemy.run.ts",
        webStack(
          `{ image: "docker.io/library/busybox:1.36", maxInstances: 2, name: cache.title }`,
          delayed,
        ),
      );
      const redeployed = await keys("_organism/artifacts");
      expectSuccess("alchemy deploy", await web.deploy());
      const next = await appFor(web.stage);
      expect(next?.name).toBe(app!.name);
      expect(next?.version).not.toBe(app!.version);
      const [updated] = await containerArtifacts(redeployed);
      expect(updated.config.containers[0].image).toBe("docker.io/library/busybox:1.36");
      if (serving) {
        // A new object starts a container from the new image.
        const second = await serve(web.stage, "/two");
        expect(second.status).toBe(200);
        expect(second.body).toStartWith("BusyBox v1.36");
      }
    },
    DEPLOY_TIMEOUT * 2,
  );
});

describe("a Container an Organism can't run", () => {
  const cases: [string, string, Parameters<typeof webStack>[1], string][] = [
    [
      "a Dockerfile",
      `{ context: "./box" }`,
      {},
      "Container Web: `context` builds the image from a Dockerfile; the Organism needs an image its host can pull",
    ],
    [
      "Cloudflare's registry",
      `{ image: "registry.cloudflare.com/account/web:1" }`,
      {},
      "is in Cloudflare's registry; the Organism needs an image its host can pull",
    ],
    [
      "Cloudflare's registry behind an explicit port",
      `{ image: "registry.cloudflare.com:443/account/web:1" }`,
      {},
      "is in Cloudflare's registry; the Organism needs an image its host can pull",
    ],
    [
      "an image naming a file organismd materializes",
      `{ image: "wrangler.json" }`,
      {},
      'Container class Web: image "wrangler.json" is a Dockerfile or a file path',
    ],
    [
      "two Containers for one class",
      "",
      {
        env: `{
          One: Cloudflare.Container("One", { image: "docker.io/library/busybox:1.37", className: "Web" }),
          Two: Cloudflare.Container("Two", { image: "docker.io/library/busybox:1.36", className: "Web" }),
        }`,
      },
      "Container class Web is declared by two Containers (One and Two)",
    ],
    [
      "an instance type larger than the App's memory",
      `{ image: "docker.io/library/busybox:1.37", instanceType: "basic" }`,
      { memoryMb: 1024 },
      "its Node has 1024 MB of memory (`organism.memoryMb`), but Container Web's instance type basic needs 1280 MB",
    ],
  ];
  for (const [what, container, options, message] of cases) {
    test(
      `fails \`alchemy plan\` for ${what} and writes nothing`,
      async () => {
        const refused = stack({
          "alchemy.run.ts": webStack(container, options),
          "worker.ts": webWorker,
        });
        try {
          const artifacts = await keys("_organism/artifacts");
          const run = await refused.plan();
          expect(run.exitCode).not.toBe(0);
          expect(run.output).toContain(message);
          expect(await appFor(refused.stage)).toBeUndefined();
          expect(await keys("_organism/artifacts")).toEqual(artifacts);
        } finally {
          await refused.dispose();
        }
      },
      DEPLOY_TIMEOUT,
    );
  }
});
