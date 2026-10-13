// commitWorkers' side of App tokens: which token each Deployment carries and
// when the others are revoked is organismd's, under the App's Commit lock
// (see tests/commit_secrets.rs). Here: when a Commit asks for a token, and
// how a pending revocation is carried to a later deploy.
import { describe, expect, test } from "bun:test";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import {
  type Client,
  type CommitSecrets,
  type CommitWorker,
  OrganismApiError,
} from "../../src/client.ts";
import { type Committed, commitWorkers } from "../../src/commit.ts";

type Outcome = "ok" | "revoke-failed" | "failed" | "no-broker";

const fakeOrganism = () => {
  const commits: { workers: ReadonlyArray<CommitWorker>; secrets: CommitSecrets | undefined }[] =
    [];
  const commitOutcomes: Outcome[] = [];
  const cleanupOutcomes: ("ok" | "failed")[] = [];
  let cleanups = 0;
  let versions = 0;
  const failure = (status: number | undefined, message = "failed") =>
    new OrganismApiError({ method: "X", path: "/", status, message });

  const client = {
    putSecrets: () => Effect.void,
    digestKey: () => Effect.succeed(undefined),
    commit: (_name: string, workers: ReadonlyArray<CommitWorker>, secrets?: CommitSecrets) =>
      Effect.suspend(() => {
        commits.push({ workers, secrets });
        const outcome = commitOutcomes.shift() ?? "ok";
        if (outcome === "failed") return Effect.fail(failure(500));
        if (outcome === "no-broker") {
          return Effect.fail(failure(409, "the secret broker is not configured"));
        }
        versions += 1;
        return Effect.succeed({
          version: `v${versions}`,
          revokePending: outcome === "revoke-failed",
        });
      }),
    cleanupTokens: () =>
      Effect.suspend(() => {
        cleanups += 1;
        return (cleanupOutcomes.shift() ?? "ok") === "ok" ? Effect.void : Effect.fail(failure(500));
      }),
  } as unknown as Client;

  return {
    client,
    commits,
    cleanups: () => cleanups,
    nextCommit: (outcome: Outcome) => commitOutcomes.push(outcome),
    nextCleanup: (outcome: "ok" | "failed") => cleanupOutcomes.push(outcome),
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
        secrets,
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

  test("asks organismd for an App token only when the Worker has secrets", async () => {
    const organism = fakeOrganism();
    const first = succeeded(await deploy(organism, undefined, { API_KEY: "one" }));
    succeeded(await deploy(organism, first, {}, "a2"));
    expect(organism.commits.map((commit) => commit.secrets)).toEqual([
      { urlVar: "__ORGANISM_SECRETS_URL", tokenVar: "__ORGANISM_SECRETS_TOKEN" },
      undefined,
    ]);
  });

  test("rotating a secret Commits again with a fresh token request", async () => {
    const organism = fakeOrganism();
    const first = succeeded(await deploy(organism, undefined, { API_KEY: "one" }));
    const second = succeeded(await deploy(organism, first, { API_KEY: "two" }));
    expect(organism.commits).toHaveLength(2);
    expect(second.version).not.toBe(first.version);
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
    expect(organism.cleanups()).toBe(0);
  });

  test("a revocation that fails stays pending until a later deploy's cleanup completes it", async () => {
    const organism = fakeOrganism();
    const first = succeeded(await deploy(organism, undefined, { API_KEY: "one" }));
    organism.nextCommit("revoke-failed");
    const second = succeeded(await deploy(organism, first, { API_KEY: "two" }));
    expect(second.revokePending).toBe(true);

    organism.nextCleanup("failed");
    const third = succeeded(await deploy(organism, second, { API_KEY: "two" }));
    expect(third.revokePending).toBe(true);
    expect(third.version).toBe(second.version);

    const fourth = succeeded(await deploy(organism, third, { API_KEY: "two" }));
    expect(fourth.revokePending).toBe(false);
    expect(organism.cleanups()).toBe(2);
    // Retrying the cleanup never Commits again.
    expect(organism.commits).toHaveLength(2);
  });

  test("refuses secrets when organismd brokers none", async () => {
    const organism = fakeOrganism();
    organism.nextCommit("no-broker");
    const exit = await deploy(organism, undefined, { API_KEY: "one" });
    expect(String(exit)).toContain("SecretBrokerError");
  });
});
