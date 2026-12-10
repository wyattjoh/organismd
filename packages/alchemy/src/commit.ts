// Committing an App's Workers together with their Brokered secrets (ADR 0005).
// organismd stores the secrets, and each Commit of a Worker with secrets asks
// organismd to issue its Deployment an App token, never the secrets
// themselves. organismd records that token with the Version and revokes the
// tokens of the Deployments it replaced, all under the App's Commit lock, so
// no token a served Deployment carries is ever revoked. When that revocation
// fails, the App's `revokePending` attribute keeps it pending until a later
// deploy's cleanup completes it.
import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import type * as Client from "./client.ts";
import { secretsDigest } from "./env.ts";
import { SECRETS_TOKEN_VAR, SECRETS_URL_VAR } from "./runtime.ts";
import { type AccessClause, type WorkerAccess, WORKER_ACCESS_VERSION } from "./worker-access.ts";

/**
 * A Worker with Brokered secrets can't deploy because organismd brokers no
 * secrets.
 */
export class SecretBrokerError extends Data.TaggedError("SecretBrokerError")<{
  readonly message: string;
}> {}

/**
 * What an App last Committed, as its attributes record it.
 */
export type Committed = {
  /**
   * The Artifact of the last Worker the App last Committed before its
   * router.
   */
  artifact: string | undefined;
  /**
   * Every Worker's Artifact the App last Committed, in Commit order. State
   * written before Apps had more than one Worker lacks it.
   */
  artifacts?: string[] | undefined;
  /**
   * The Version that Commit made.
   */
  version: string | undefined;
  /**
   * A digest of the Brokered secrets last stored with organismd, if any.
   */
  secrets: string | undefined;
  /**
   * Whether revoking superseded App tokens failed and must be retried.
   */
  revokePending: boolean;
};

const isNoBroker = (error: Client.OrganismApiError) =>
  error.status === 409 && error.message.includes("secret broker");

/**
 * One Worker an App Commits: its staged Artifact, unknown while it waits on
 * a Container's settings, its script name and its exposure; or, last, the
 * App's router.
 */
export type AccessMarker = {
  version: typeof WORKER_ACCESS_VERSION;
  digest: string;
  policyCount: number;
  requiresCaps: boolean;
};

const usesCaps = (clause: AccessClause): boolean =>
  [...clause.include, ...clause.require, ...clause.exclude].some((rule) =>
    rule.kind === "group"
      ? usesCaps(rule.clause)
      : rule.kind === "everyone" || rule.kind === "capGroup" || rule.kind === "capService",
  );

export const accessMarker = ({
  policy,
  digest,
}: {
  policy: WorkerAccess;
  digest: string;
}): AccessMarker => ({
  version: policy.version,
  digest,
  policyCount: policy.policies.length,
  requiresCaps: policy.policies.some(usesCaps),
});

export class WorkerAccessError extends Data.TaggedError("WorkerAccessError")<{
  readonly message: string;
}> {}

export type WorkerArtifact =
  | {
      artifact: string | undefined;
      script: string;
      service: { tags?: string[] } | null;
      public: { hostnames: string[] } | null;
      access?: AccessMarker;
    }
  | { artifact: string; router: true };

/**
 * Whether `artifacts`, in Commit order, are what the App last Committed.
 * State from before Apps had more than one Worker records only the one.
 */
export const isCommitted = (
  artifacts: readonly (string | undefined)[],
  previous: Committed | undefined,
) => {
  const committed =
    previous?.artifacts ?? (previous?.artifact === undefined ? [] : [previous.artifact]);
  return (
    artifacts.length === committed.length &&
    artifacts.every((artifact, index) => artifact === committed[index])
  );
};

/**
 * Stores the Workers' secrets when they changed, Commits the Workers when
 * an Artifact or the secrets changed, and otherwise retries a pending token
 * cleanup.
 *
 * @param client - The organismd client.
 * @param name - The App's name.
 * @param want - The Workers to serve, in Commit order, callees before
 *   callers, the App's secrets, and its `defaultScript`, which Hosts naming
 *   no Worker reach; each Worker deploys under its own script with its
 *   exposure, and `exposureChanged` says whether that exposure differs from
 *   the last Commit's, which Commits again even when no Artifact changed.
 * @param previous - What the App last Committed; `undefined` for a new App.
 * @param onFailedFirstCommit - Runs when the App's first Commit fails, such
 *   as deleting the App just created for it.
 * @returns What the App has Committed now.
 */
export const commitWorkers = Effect.fn("Organism.commitWorkers")(function* (
  client: Client.Client,
  name: string,
  want: {
    workers: readonly WorkerArtifact[];
    secrets: Record<string, string>;
    defaultScript: string;
    exposureChanged: boolean;
  },
  previous: Committed | undefined,
  onFailedFirstCommit: Effect.Effect<void> = Effect.void,
) {
  if (want.workers.some((worker) => "access" in worker && worker.access !== undefined)) {
    const status = yield* client.status();
    if (
      status.workerAccessVersion !== WORKER_ACCESS_VERSION ||
      status.sandbox?.mode !== "landlock"
    ) {
      return yield* new WorkerAccessError({
        message: `Organism: App ${name} needs Worker Access protocol ${WORKER_ACCESS_VERSION} and the Landlock sandbox`,
      });
    }
  }
  const digest = secretsDigest(
    want.secrets,
    Object.keys(want.secrets).length === 0 ? undefined : yield* client.digestKey(),
  );
  if (digest !== previous?.secrets) {
    yield* client.putSecrets(name, want.secrets);
  }
  const unchanged: Committed = {
    artifact: previous?.artifact,
    artifacts: previous?.artifacts,
    version: previous?.version,
    secrets: digest,
    revokePending: previous?.revokePending ?? false,
  };
  const workers = want.workers.flatMap((worker) =>
    worker.artifact === undefined ? [] : [{ ...worker, artifact: worker.artifact }],
  );
  const last = workers.findLast((worker) => !("router" in worker));
  // A Worker waiting on a Container's settings has no Artifact yet; Alchemy
  // reconciles it, and then the App, again once it does.
  if (last === undefined || workers.length < want.workers.length) {
    return unchanged;
  }
  const artifacts = workers.map((worker) => worker.artifact);
  if (
    previous !== undefined &&
    isCommitted(artifacts, previous) &&
    digest === previous.secrets &&
    !want.exposureChanged
  ) {
    if (!previous.revokePending) {
      return unchanged;
    }
    // organismd checks, under the App's Commit lock, which token the served
    // Version carries; a cleanup that fails again stays pending.
    const retried = yield* client.cleanupTokens(name).pipe(
      Effect.as(false),
      Effect.catchIf(isNoBroker, () => Effect.succeed(false)),
      Effect.catch(() => Effect.succeed(true)),
    );
    return { ...unchanged, revokePending: retried };
  }

  const result = yield* client
    .commit(
      name,
      workers,
      digest === undefined ? undefined : { urlVar: SECRETS_URL_VAR, tokenVar: SECRETS_TOKEN_VAR },
      want.defaultScript,
    )
    .pipe(
      Effect.tapError(() => (previous === undefined ? onFailedFirstCommit : Effect.void)),
      Effect.catchIf(isNoBroker, () =>
        Effect.fail(
          new SecretBrokerError({
            message: `Organism: App ${name}'s Workers have Brokered secrets, but organismd has no secret broker; set \`secrets.listen\` in its config, with its age identity in \`secrets.identityFile\` or the systemd credential organism-secrets-identity`,
          }),
        ),
      ),
    );
  return {
    artifact: last.artifact,
    artifacts,
    version: result.version,
    secrets: digest,
    revokePending: result.revokePending,
  } satisfies Committed;
});
