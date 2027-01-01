// Publishes Workers and native bindings in one Commit.
import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import type * as Client from "./client.ts";
import { secretsDigest } from "./env.ts";
import type { OutboundDestination } from "./outbound.ts";
import type { SettingsChange } from "./settings.ts";
import { type AccessClause, type WorkerAccess, WORKER_ACCESS_VERSION } from "./worker-access.ts";

/**
 * What an App last Committed, as its attributes record it.
 */
export type Committed = {
  /**
   * The Artifact of the last Worker the App Committed.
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
   * A digest of the native bindings last Committed, if any.
   */
  secrets: string | undefined;
};

/**
 * The Access program and summary validated by organismd before generating
 * the App's ingress router.
 */
export type AccessMarker = {
  version: typeof WORKER_ACCESS_VERSION;
  digest: string;
  policyCount: number;
  requiresCaps: boolean;
  policy: string;
};

const usesCaps = (clause: AccessClause): boolean =>
  [...clause.include, ...clause.require, ...clause.exclude].some((rule) =>
    rule.kind === "group"
      ? usesCaps(rule.clause)
      : rule.kind === "everyone" || rule.kind === "capGroup" || rule.kind === "capService",
  );

/**
 * Encode the compiled Access program as the exact JSON the digest covers.
 */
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
  policy: JSON.stringify(policy),
});

export class WorkerAccessError extends Data.TaggedError("WorkerAccessError")<{
  readonly message: string;
}> {}

/**
 * The component's settings cannot be applied alongside its Worker update.
 */
export class CommitSettingsError extends Data.TaggedError("CommitSettingsError")<{
  readonly message: string;
}> {}

/**
 * A member to Commit, which may not have staged an Artifact yet.
 */
export type WorkerArtifact = Omit<Client.CommitWorker, "artifact"> & {
  artifact: string | undefined;
};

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

/** Whether each client's organismd takes a source, asked once. */
const takesSource = new WeakMap<Client.Client, Effect.Effect<boolean>>();

/**
 * The source to name in a Commit through `client`, if there is one and its
 * organismd takes it. Nothing about it fails a deploy.
 */
const sourceFor = Effect.fnUntraced(function* (
  client: Client.Client,
  read: () => Promise<Client.CommitSource | undefined>,
) {
  let asked = takesSource.get(client);
  if (asked === undefined) {
    // A refused token dies rather than fails, and neither may stop the Commit.
    asked = yield* Effect.cached(
      client.status().pipe(
        Effect.timeout("3 seconds"),
        Effect.map((status) => status.workerdCommitSource === true),
        Effect.catchCause(() => Effect.succeed(false)),
      ),
    );
    takesSource.set(client, asked);
  }
  if (!(yield* asked)) return undefined;
  return yield* Effect.promise(() => read().catch(() => undefined));
});

/**
 * Commits the Workers when their Artifact, bindings or exposure changes,
 * including any changed settings. With no Worker change, PATCH settings alone.
 *
 * @param client - The organismd client.
 * @param name - The App's name.
 * @param want - The Workers to serve, in Commit order, callees before
 *   callers, the App's secrets, and its `defaultScript`, which Hosts naming
 *   no Worker reach; each Worker deploys under its own script with its
 *   exposure, and `exposureChanged` says whether that exposure differs from
 *   the last Commit's, which Commits again even when no Artifact changed.
 *   `appTags` are the tags of the App's machine, part of that exposure.
 *   `settings` names only the changed App-wide settings, if any, and
 *   `outbound` every tailnet destination the App may call, which
 *   `exposureChanged` covers too.
 * @param previous - What the App last Committed; `undefined` for a new App.
 * @param onFailedFirstCommit - Runs when the App's first Commit fails, such
 *   as deleting the App just created for it.
 * @param commitSource - Names the git commit the Commit was built from, asked
 *   right before a Commit that is sent, such as what `sourceSince` (`git.ts`) returns.
 * @returns What the App has Committed now.
 */
export const commitWorkers = Effect.fn("Organism.commitWorkers")(function* (
  client: Client.Client,
  name: string,
  want: {
    workers: readonly WorkerArtifact[];
    secrets: Client.CommitSecrets;
    defaultScript: string;
    exposureChanged: boolean;
    appTags?: readonly string[] | undefined;
    settings?: SettingsChange | undefined;
    outbound?: readonly OutboundDestination[] | undefined;
  },
  previous: Committed | undefined,
  onFailedFirstCommit: Effect.Effect<void> = Effect.void,
  commitSource: () => Promise<Client.CommitSource | undefined> = async () => undefined,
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
  const workers = want.workers.flatMap((worker) =>
    worker.artifact === undefined ? [] : [{ ...worker, artifact: worker.artifact }],
  );
  const last = workers.at(-1);
  // A Worker whose build output is still pending has no Artifact yet; Alchemy
  // reconciles it, and then the App (settings included), again once it does.
  if (last === undefined || workers.length < want.workers.length) {
    return previous ?? { artifact: undefined, version: undefined, secrets: undefined };
  }
  const digest = secretsDigest(
    want.secrets,
    Object.keys(want.secrets).length === 0 ? undefined : yield* client.digestKey(),
  );
  const artifacts = workers.map((worker) => worker.artifact);
  if (
    previous !== undefined &&
    isCommitted(artifacts, previous) &&
    digest === previous.secrets &&
    !want.exposureChanged
  ) {
    if (want.settings !== undefined) {
      yield* client.updateApp(name, want.settings);
    }
    return previous;
  }

  if (want.settings !== undefined && (yield* client.status()).workerdCommitSettings !== true) {
    return yield* new CommitSettingsError({
      message: `Organism: App ${name} needs a daemon advertising workerdCommitSettings at GET /status to change App settings and Workers together.`,
    });
  }
  const source = yield* sourceFor(client, commitSource);
  const result = yield* client
    .commit(
      name,
      workers,
      digest === undefined ? undefined : want.secrets,
      want.defaultScript,
      want.settings,
      source,
      want.appTags,
      want.outbound,
    )
    .pipe(Effect.tapError(() => (previous === undefined ? onFailedFirstCommit : Effect.void)));
  return {
    artifact: last.artifact,
    artifacts,
    version: result.version,
    secrets: digest,
  } satisfies Committed;
});
