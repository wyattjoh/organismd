// `Organism.state()`: Alchemy's StateService against organismd, which serves
// it at the paths of Alchemy's own HTTP state store, plus the Stack lease that
// keeps two deploys of one stack and stage from interleaving their writes.
import os from "node:os";
import { Stack } from "alchemy/Stack";
import { makeHttpStateStore, State } from "alchemy/State";
import * as Data from "effect/Data";
import * as Duration from "effect/Duration";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as Scope from "effect/Scope";
import type * as HttpClient from "effect/unstable/http/HttpClient";
import * as HttpClientRequest from "effect/unstable/http/HttpClientRequest";
import * as Client from "./client.ts";

/**
 * Alchemy's marker for errors whose message its CLI prints as one line
 * (`alchemy/UserFacingError`, which the package doesn't export).
 */
const UserFacing: unique symbol = Symbol.for("alchemy/UserFacingError") as any;

/**
 * The deploy could not take its stack and stage's Stack lease, most often
 * because another deploy holds it.
 */
export class StackLeaseError extends Data.TaggedError("StackLeaseError")<{
  readonly message: string;
}> {
  readonly [UserFacing] = true;
}

export type StateOptions = {
  /**
   * How long the Stack lease outlives a deploy that stops renewing it, such
   * as one that crashed. Renewed every third of it. Default 60, at most 3600.
   */
  ttlSeconds?: number;
  /**
   * Names this deploy in the refusal a concurrent one gets. Defaults to the
   * user, host, and process id.
   */
  holder?: string;
};

const defaultHolder = () => `${os.userInfo().username}@${os.hostname()} (pid ${process.pid})`;

/**
 * A state store that keeps the stack's state in the Organism, so deploys
 * from any machine share it. Pass it as `Alchemy.Stack`'s `state` option.
 *
 * The first time the stack's state is read, it takes the Stack lease of the
 * stack and stage, renews it while the command runs, and releases it when
 * the command ends; a deploy that finds the lease held fails at once, naming
 * the holder. A crashed deploy's lease expires after `ttlSeconds`.
 *
 * Reads organismd's API URL from `ORGANISM_URL` and its bearer token from
 * `ORGANISM_API_TOKEN`.
 */
export const state = (options: StateOptions = {}) =>
  Layer.effect(
    State,
    Effect.gen(function* () {
      const stack = yield* Stack;
      const scope = yield* Effect.scope;
      const context = yield* Effect.context<HttpClient.HttpClient>();
      // Building the layer takes nothing: Alchemy also builds it to collect
      // auth providers, under a placeholder stage.
      return yield* Effect.cached(
        open(stack.name, stack.stage, options, scope).pipe(Effect.provideContext(context)),
      );
    }),
  );

const open = Effect.fn(function* (
  stack: string,
  stage: string,
  options: StateOptions,
  scope: Scope.Scope,
) {
  const { url, token } = yield* Client.settings().pipe(Effect.orDie);
  const client = Client.make(url, token);
  const ttlSeconds = options.ttlSeconds ?? 60;
  const grant = yield* client
    .acquireStackLease(stack, stage, { ttlSeconds, holder: options.holder ?? defaultHolder() })
    .pipe(
      Effect.catchTag("OrganismApiError", (error) =>
        Effect.die(
          new StackLeaseError({
            message:
              error.status === 409
                ? `Organism: ${error.message}`
                : `Organism: could not take the Stack lease of stack ${stack} stage ${stage}: ${error.message}`,
          }),
        ),
      ),
    );
  let leaseToken = grant.token;
  yield* Scope.addFinalizer(
    scope,
    Effect.suspend(() => client.releaseStackLease(stack, stage, leaseToken)).pipe(
      Effect.catch((error) =>
        Effect.logWarning(
          `Organism: could not release the Stack lease of stack ${stack} stage ${stage}; it expires on its own: ${error.message}`,
        ),
      ),
    ),
  );
  // A renewal that fails leaves the lease to run out; organismd then refuses
  // this deploy's writes rather than let them land unleased.
  const renew = Effect.suspend(() => client.renewStackLease(stack, stage, leaseToken)).pipe(
    Effect.tap((renewed) =>
      Effect.sync(() => {
        leaseToken = renewed.token;
      }),
    ),
    Effect.catch((error) =>
      Effect.logWarning(
        `Organism: could not renew the Stack lease of stack ${stack} stage ${stage}: ${error.message}`,
      ),
    ),
  );
  yield* Effect.sleep(Duration.millis((ttlSeconds * 1000) / 3)).pipe(
    Effect.andThen(renew),
    Effect.forever,
    Effect.forkIn(scope),
  );
  return yield* makeHttpStateStore({
    id: "organism",
    url,
    authToken: token,
    transformClient: (request) =>
      HttpClientRequest.setHeader(request, Client.STACK_LEASE_HEADER, leaseToken),
  });
});
