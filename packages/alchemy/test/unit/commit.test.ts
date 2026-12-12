import { describe, expect, test } from "bun:test";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import {
  type Client,
  type CommitSecrets,
  type CommitWorker,
  OrganismApiError,
  type Status,
} from "../../src/client.ts";
import { accessMarker, type Committed, commitWorkers } from "../../src/commit.ts";
import { ACCESS_VAR, routerArtifact } from "../../src/router.ts";
import { compileWorkerAccess } from "../../src/worker-access.ts";

type Outcome = "ok" | "failed";

const fakeOrganism = (status: Status = { id: "old" }) => {
  const commits: { workers: ReadonlyArray<CommitWorker>; secrets: CommitSecrets | undefined }[] =
    [];
  const commitOutcomes: Outcome[] = [];
  let versions = 0;
  const failure = (status: number | undefined, message = "failed") =>
    new OrganismApiError({ method: "X", path: "/", status, message });

  const client = {
    status: () => Effect.succeed(status),
    digestKey: () => Effect.succeed(undefined),
    commit: (_name: string, workers: ReadonlyArray<CommitWorker>, secrets?: CommitSecrets) =>
      Effect.suspend(() => {
        commits.push({ workers, secrets });
        const outcome = commitOutcomes.shift() ?? "ok";
        if (outcome === "failed") return Effect.fail(failure(500));
        versions += 1;
        return Effect.succeed({ version: `v${versions}` });
      }),
  } as unknown as Client;

  return {
    client,
    commits,
    nextCommit: (outcome: Outcome) => commitOutcomes.push(outcome),
  };
};

/**
 * A Worker of a Commit without a Service or public hostnames.
 */
const worker = <A extends string | undefined>(artifact: A, script: string) => ({
  artifact,
  script,
  service: null,
  public: null,
});

const deploy = (
  organism: ReturnType<typeof fakeOrganism>,
  previous: Committed | undefined,
  secrets: Record<string, string>,
  artifact: string | undefined = "a1",
  onFailedFirstCommit: Effect.Effect<void> = Effect.void,
  callees: ReturnType<typeof worker<string | undefined>>[] = [],
) =>
  Effect.runPromiseExit(
    commitWorkers(
      organism.client,
      "shop",
      {
        workers: [...callees, worker(artifact, "api")],
        secrets:
          Object.keys(secrets).length === 0
            ? {}
            : {
                api: Object.fromEntries(
                  Object.entries(secrets).map(([name, text]) => [
                    name,
                    { type: "secret_text" as const, text },
                  ]),
                ),
              },
        defaultScript: "api",
        exposureChanged: false,
      },
      previous,
      onFailedFirstCommit,
    ),
  );

const succeeded = (exit: Exit.Exit<Committed, unknown>) => {
  if (!Exit.isSuccess(exit)) throw new Error(`deploy failed: ${exit.cause}`);
  return exit.value;
};

describe("commitWorkers", () => {
  test("Worker Access negotiates before a Commit or secrets write", async () => {
    const policy = compileWorkerAccess("Api", {
      policies: [{ decision: "allow", include: ["everyone"] }],
    });
    if (policy === undefined) throw new Error("expected a compiled gate");
    const digest = new Bun.CryptoHasher("sha256").update(JSON.stringify(policy)).digest("hex");
    const access = accessMarker({ policy, digest });
    const router = routerArtifact({
      defaultScript: "api",
      services: {},
      access: {
        app: "shop",
        policies: { api: policy, open: null },
      },
    });
    expect(router.artifact.config.vars).toMatchObject({
      [ACCESS_VAR]: JSON.stringify({
        version: 1,
        app: "shop",
        bindings: {
          __ORGANISM_WORKER_0: { script: "api", policy: JSON.stringify(policy) },
          __ORGANISM_WORKER_1: { script: "open", policy: null },
        },
      }),
    });
    expect(router.artifact.module?.content).toContain("readAccessTable");
    const submit = (organism: ReturnType<typeof fakeOrganism>) =>
      Effect.runPromiseExit(
        commitWorkers(
          organism.client,
          "shop",
          {
            workers: [
              { ...worker("a1", "api"), access },
              worker("a2", "open"),
              { artifact: router.digest, router: true },
            ],
            secrets: { api: { KEY: { type: "secret_text", text: "test" } } },
            defaultScript: "api",
            exposureChanged: false,
          },
          undefined,
        ),
      );
    for (const status of [
      { id: "old" },
      { id: "other", workerAccessVersion: 99, sandbox: { mode: "landlock" } },
      { id: "unconfined", workerAccessVersion: 1, sandbox: { mode: "none" } },
    ] as const) {
      const daemon = fakeOrganism(status);
      const exit = await submit(daemon);
      expect(Exit.isFailure(exit) && String(exit.cause)).toContain(
        "Worker Access protocol 1 and the Landlock sandbox",
      );
      expect(daemon.commits).toEqual([]);
    }
    const supported = fakeOrganism({
      id: "new",
      workerAccessVersion: 1,
      sandbox: { mode: "landlock" },
    });
    succeeded(await submit(supported));
    expect(supported.commits[0]?.workers[0]).toEqual({ ...worker("a1", "api"), access });
  });

  test("Commits a single Worker's Artifact as a list of one", async () => {
    const organism = fakeOrganism();
    succeeded(await deploy(organism, undefined, {}));
    expect(organism.commits.map((commit) => commit.workers)).toEqual([[worker("a1", "api")]]);
  });

  test("Commits callees first, and again when only one of them changes", async () => {
    const organism = fakeOrganism();
    const greeter = (artifact: string | undefined) => [worker(artifact, "greeter")];
    const first = succeeded(
      await deploy(organism, undefined, {}, "a1", Effect.void, greeter("g1")),
    );
    expect(first).toMatchObject({ artifact: "a1", artifacts: ["g1", "a1"] });
    const same = succeeded(await deploy(organism, first, {}, "a1", Effect.void, greeter("g1")));
    const changed = succeeded(await deploy(organism, same, {}, "a1", Effect.void, greeter("g2")));
    expect(changed.artifacts).toEqual(["g2", "a1"]);
    expect(organism.commits.map((commit) => commit.workers)).toEqual([
      [worker("g1", "greeter"), worker("a1", "api")],
      [worker("g2", "greeter"), worker("a1", "api")],
    ]);
  });

  test("Commits a router last and records the last other Worker's Artifact", async () => {
    const organism = fakeOrganism();
    const workers = [
      worker("g1", "greeter"),
      worker("a1", "api"),
      { artifact: "r1", router: true as const },
    ];
    const run = (previous: Committed | undefined) =>
      Effect.runPromiseExit(
        commitWorkers(
          organism.client,
          "shop",
          { workers, secrets: {}, defaultScript: "api", exposureChanged: false },
          previous,
        ),
      );
    const first = succeeded(await run(undefined));
    expect(first).toMatchObject({ artifact: "a1", artifacts: ["g1", "a1", "r1"] });
    expect(organism.commits.map((commit) => commit.workers)).toEqual([workers]);
    succeeded(await run(first));
    expect(organism.commits).toHaveLength(1);
  });

  test("Commits nothing while a Worker has no Artifact yet", async () => {
    const organism = fakeOrganism();
    const first = succeeded(await deploy(organism, undefined, {}));
    const pending = [worker(undefined, "greeter")];
    expect(succeeded(await deploy(organism, first, {}, "a2", Effect.void, pending))).toEqual(first);
    expect(organism.commits).toHaveLength(1);
  });

  test("a single-Worker App's state from before Apps had more than one Worker needs no Commit", async () => {
    const organism = fakeOrganism();
    const { artifacts: _, ...before } = succeeded(await deploy(organism, undefined, {}));
    succeeded(await deploy(organism, before, {}));
    expect(organism.commits).toHaveLength(1);
  });

  test("carries per-Worker bindings on Commit and omits the empty set", async () => {
    const organism = fakeOrganism();
    const first = succeeded(await deploy(organism, undefined, { API_KEY: "one" }));
    succeeded(await deploy(organism, first, {}, "a2"));
    expect(organism.commits.map((commit) => commit.secrets)).toEqual([
      { api: { API_KEY: { type: "secret_text", text: "one" } } },
      undefined,
    ]);
  });

  test("rotating a secret Commits again without a new Artifact", async () => {
    const organism = fakeOrganism();
    const first = succeeded(await deploy(organism, undefined, { API_KEY: "one" }));
    const second = succeeded(await deploy(organism, first, { API_KEY: "two" }));
    expect(organism.commits).toHaveLength(2);
    expect(second.artifacts).toEqual(first.artifacts);
    expect(second.secrets).not.toBe(first.secrets);
  });

  test("a failed Commit leaves cleanup to organismd and records nothing", async () => {
    const organism = fakeOrganism();
    const first = succeeded(await deploy(organism, undefined, { API_KEY: "one" }));
    organism.nextCommit("failed");
    let deleted = false;
    const failed = await deploy(
      organism,
      first,
      { API_KEY: "two" },
      "a1",
      Effect.sync(() => {
        deleted = true;
      }),
    );
    expect(Exit.isFailure(failed)).toBe(true);
    // Only a new App's failed first Commit deletes it.
    expect(deleted).toBe(false);
  });
});
