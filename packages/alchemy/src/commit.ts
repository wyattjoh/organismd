// Committing an App's Worker together with its Brokered secrets (ADR 0005).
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
   * The Artifact the App last Committed.
   */
  artifact: string | undefined;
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
 * Stores the Worker's secrets when they changed, Commits `artifact` when it
 * or the secrets changed, and otherwise retries a pending token cleanup.
 *
 * @param client - The organismd client.
 * @param name - The App's name.
 * @param want - The Artifact to serve and the Worker's secrets.
 * @param previous - What the App last Committed; `undefined` for a new App.
 * @param onFailedFirstCommit - Runs when the App's first Commit fails, such
 *   as deleting the App just created for it.
 * @returns What the App has Committed now.
 */
export const commitWorker = Effect.fn("Organism.commitWorker")(function* (
  client: Client.Client,
  name: string,
  want: { artifact: string | undefined; secrets: Record<string, string> },
  previous: Committed | undefined,
  onFailedFirstCommit: Effect.Effect<void> = Effect.void,
) {
  const digest = secretsDigest(want.secrets);
  if (digest !== previous?.secrets) {
    yield* client.putSecrets(name, want.secrets);
  }
  const unchanged: Committed = {
    artifact: previous?.artifact,
    version: previous?.version,
    secrets: digest,
    revokePending: previous?.revokePending ?? false,
  };
  if (want.artifact === undefined) {
    return unchanged;
  }
  if (want.artifact === previous?.artifact && digest === previous?.secrets) {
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
      // A single-Worker App's Commit is a list of one.
      [want.artifact],
      digest === undefined ? undefined : { urlVar: SECRETS_URL_VAR, tokenVar: SECRETS_TOKEN_VAR },
    )
    .pipe(
      Effect.tapError(() => (previous === undefined ? onFailedFirstCommit : Effect.void)),
      Effect.catchIf(isNoBroker, () =>
        Effect.fail(
          new SecretBrokerError({
            message: `Organism: App ${name}'s Worker has Brokered secrets, but organismd has no secret broker; set \`secrets.listen\` in its config, with its age identity in \`secrets.identityFile\` or the systemd credential organism-secrets-identity`,
          }),
        ),
      ),
    );
  return {
    artifact: want.artifact,
    version: result.version,
    secrets: digest,
    revokePending: result.revokePending,
  } satisfies Committed;
});
