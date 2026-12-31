import { describe, expect, test } from "bun:test";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import {
  type Client,
  type CommitSecrets,
  type CommitSettings,
  type CommitSource,
  type CommitWorker,
  OrganismApiError,
  type Status,
} from "../../src/client.ts";
import { accessMarker, type Committed, commitWorkers } from "../../src/commit.ts";
import { compileWorkerAccess } from "../../src/worker-access.ts";

type Outcome = "ok" | "failed" | "lost";

const fakeOrganism = (status: Status = { id: "old" }) => {
  const commits: {
    workers: ReadonlyArray<CommitWorker>;
    secrets: CommitSecrets | undefined;
    settings: CommitSettings | undefined;
  }[] = [];
  const patches: Record<string, unknown>[] = [];
  const commitOutcomes: Outcome[] = [];
  let versions = 0;
  const failure = (status: number | undefined, message = "failed") =>
    new OrganismApiError({ method: "X", path: "/", status, message });

  const client = {
    status: () => Effect.succeed(status),
    digestKey: () => Effect.succeed(undefined),
    updateApp: (_name: string, body: Record<string, unknown>) =>
      Effect.sync(() => patches.push(body)),
    commit: (
      _name: string,
      workers: ReadonlyArray<CommitWorker>,
      secrets: CommitSecrets | undefined,
      _defaultScript: string,
      settings: CommitSettings | undefined,
    ) =>
      Effect.suspend(() => {
        commits.push({ workers, secrets, settings });
        const outcome = commitOutcomes.shift() ?? "ok";
        if (outcome === "failed") return Effect.fail(failure(500));
        if (outcome === "lost") return Effect.fail(failure(undefined));
        versions += 1;
        return Effect.succeed({ version: `v${versions}` });
      }),
  } as unknown as Client;

  return {
    client,
    commits,
    patches,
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
  settings?: CommitSettings,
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
        settings,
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
    const expectedPolicy =
      '{"version":1,"policies":[{"include":[{"kind":"everyone"}],"require":[],"exclude":[]}]}';
    expect(access).toEqual({
      version: 1,
      digest,
      policyCount: 1,
      requiresCaps: true,
      policy: expectedPolicy,
    });
    const submit = (organism: ReturnType<typeof fakeOrganism>) =>
      Effect.runPromiseExit(
        commitWorkers(
          organism.client,
          "shop",
          {
            workers: [
              {
                ...worker("a1", "api"),
                public: { hostnames: ["api.example.test"] },
                service: { tags: ["tag:api"] },
                access,
              },
              worker("a2", "open"),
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
    expect(supported.commits[0]?.workers).toEqual([
      {
        ...worker("a1", "api"),
        public: { hostnames: ["api.example.test"] },
        service: { tags: ["tag:api"] },
        access,
      },
      worker("a2", "open"),
    ]);
  });

  test("refuses a mixed update on a daemon without Commit settings, without writing", async () => {
    const organism = fakeOrganism({ id: "old", workerdCommitVersion: 1 });
    const previous = succeeded(await deploy(organism, undefined, {}));
    const result = await deploy(organism, previous, {}, "a2", Effect.void, [], { memoryMb: 256 });
    expect(Exit.isFailure(result) && String(result.cause)).toContain("workerdCommitSettings");
    expect(organism.commits).toHaveLength(1);
    expect(organism.patches).toEqual([]);
  });

  test("does not fall back or compensate when a mixed Commit fails or its response is lost", async () => {
    const organism = fakeOrganism({ id: "new", workerdCommitSettings: true });
    const previous = succeeded(await deploy(organism, undefined, {}));
    const settings = { memoryMb: null, env: {} };
    const retry = () => deploy(organism, previous, {}, "a2", Effect.void, [], settings);
    for (const [index, outcome] of (["failed", "lost"] as const).entries()) {
      organism.nextCommit(outcome);
      expect(Exit.isFailure(await retry())).toBe(true);
      expect(organism.commits).toHaveLength(index + 2);
      expect(organism.patches).toEqual([]);
    }
    expect(succeeded(await retry()).artifact).toBe("a2");
    expect(organism.commits.map((commit) => commit.settings)).toEqual([
      undefined,
      settings,
      settings,
      settings,
    ]);
    expect(organism.patches).toEqual([]);
  });

  test("PATCHes a settings-only change without capability but defers settings for pending Workers", async () => {
    const organism = fakeOrganism();
    const previous = succeeded(await deploy(organism, undefined, {}));
    const settings = { memoryMb: 256 };
    const pending = [worker(undefined, "greeter")];
    succeeded(await deploy(organism, previous, {}, "a2", Effect.void, pending, settings));
    expect(organism.patches).toEqual([]);
    succeeded(await deploy(organism, previous, {}, "a1", Effect.void, [], settings));
    succeeded(await deploy(organism, previous, {}));
    expect(organism.patches).toEqual([settings]);
    expect(organism.commits).toHaveLength(1);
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

describe("commitWorkers and the git commit", () => {
  const source = { commit: "a".repeat(40), repository: "https://example.test/owner/repo" };
  const recording = (status?: Status) => {
    const organism = fakeOrganism(status);
    const sent: (CommitSource | undefined)[] = [];
    const commit = organism.client.commit;
    organism.client.commit = (...args) => {
      sent.push(args[5]);
      return commit(...args);
    };
    let reads = 0;
    let asked = 0;
    const answer = organism.client.status;
    organism.client.status = () =>
      Effect.suspend(() => {
        asked += 1;
        return answer();
      });
    const submit = (previous: Committed | undefined, read = source, artifact = "a1") =>
      Effect.runPromiseExit(
        commitWorkers(
          organism.client,
          "shop",
          {
            workers: [worker(artifact, "api")],
            secrets: {},
            defaultScript: "api",
            exposureChanged: false,
          },
          previous,
          Effect.void,
          async () => {
            reads += 1;
            return read;
          },
        ),
      );
    return { sent, submit, reads: () => reads, asked: () => asked };
  };

  test("names no commit to a daemon that doesn't advertise it", async () => {
    const { sent, submit } = recording();
    succeeded(await submit(undefined));
    expect(sent).toEqual([undefined]);
  });

  test("names it to a daemon that does, reading it for each Commit and asking once", async () => {
    const { sent, submit, reads, asked } = recording({ id: "new", workerdCommitSource: true });
    const first = succeeded(await submit(undefined));
    succeeded(await submit(first, source, "a2"));
    expect(sent).toEqual([source, source]);
    expect(reads()).toBe(2);
    expect(asked()).toBe(1);
  });

  test("Commits nothing when only the git commit changed", async () => {
    const { sent, submit, reads } = recording({ id: "new", workerdCommitSource: true });
    const first = succeeded(await submit(undefined));
    const other = { ...source, commit: "b".repeat(40) };
    expect(succeeded(await submit(first, other))).toEqual(first);
    expect(sent).toHaveLength(1);
    expect(reads()).toBe(1);
  });

  test("Commits without a source, asking once, when the status can't be read", async () => {
    const organism = fakeOrganism();
    let asked = 0;
    organism.client.status = () =>
      Effect.suspend(() => {
        asked += 1;
        return Effect.fail(
          new OrganismApiError({ method: "GET", path: "/status", status: 500, message: "x" }),
        );
      });
    for (const artifact of ["a1", "a2"]) {
      const result = await Effect.runPromiseExit(
        commitWorkers(
          organism.client,
          "shop",
          {
            workers: [worker(artifact, "api")],
            secrets: {},
            defaultScript: "api",
            exposureChanged: false,
          },
          undefined,
          Effect.void,
          async () => source,
        ),
      );
      succeeded(result);
    }
    expect(organism.commits).toHaveLength(2);
    expect(asked).toBe(1);
  });
});
