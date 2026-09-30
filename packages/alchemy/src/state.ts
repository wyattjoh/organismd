// `Organism.state()`: Alchemy's StateService against organismd, which serves
// it at the paths of Alchemy's own HTTP state store, plus the Stack lease that
// keeps two deploys of one stack and stage from interleaving their writes.
import os from "node:os";
import { Stack } from "alchemy/Stack";
import { makeHttpStateStore, State, type StateService } from "alchemy/State";
import * as Context from "effect/Context";
import * as Data from "effect/Data";
import * as Deferred from "effect/Deferred";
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
 * because another deploy holds it, or lost it midway.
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
 * How long acquiring or releasing the lease may take before it's abandoned.
 */
const LEASE_REQUEST_MS = 30_000;

/**
 * A state store that keeps the stack's state in the Organism, so deploys
 * from any machine share it. Pass it as `Alchemy.Stack`'s `state` option.
 *
 * The first time the stack's state is read, it takes the Stack lease of the
 * stack and stage, renews it while the command runs, and releases it when
 * the command ends; a deploy that finds the lease held fails at once, naming
 * the holder. A crashed deploy's lease expires after `ttlSeconds`. A deploy
 * that can't renew its lease stops (every state and organismd request fails)
 * a sixth of `ttlSeconds` before the lease could expire and pass to another.
 *
 * Reads organismd's API URL from `ORGANISM_URL` and its bearer token from
 * `ORGANISM_API_TOKEN`.
 */
export const state = (options: StateOptions = {}): Layer.Layer<State, never, any> =>
  Layer.effectContext(
    Effect.gen(function* () {
      const stack = yield* Stack;
      const scope = yield* Effect.scope;
      const context = yield* Effect.context<HttpClient.HttpClient>();
      const fence = yield* makeFence;
      // Building the layer takes nothing: Alchemy also builds it to collect
      // auth providers, under a placeholder stage.
      const service = yield* Effect.cached(
        open(stack.name, stack.stage, options, scope, fence).pipe(Effect.provideContext(context)),
      );
      return Context.make(State, service).pipe(
        Context.add(Client.StackLeaseFence, { guard: fence.guard }),
      );
    }),
  );

type Fence = Effect.Success<typeof makeFence>;

const makeFence = Effect.gen(function* () {
  const lost = yield* Deferred.make<never>();
  let reason: StackLeaseError | undefined;
  return {
    guard: <A, E>(effect: Effect.Effect<A, E>): Effect.Effect<A, E> =>
      Effect.suspend(() =>
        reason ? Effect.die(reason) : Effect.raceFirst(effect, Deferred.await(lost)),
      ),
    lose: (message: string) =>
      Effect.suspend(() => {
        reason ??= new StackLeaseError({ message });
        return Effect.logError(reason.message).pipe(Effect.andThen(Deferred.die(lost, reason)));
      }),
    isLost: () => reason !== undefined,
  };
});

const open = Effect.fn(function* (
  stack: string,
  stage: string,
  options: StateOptions,
  scope: Scope.Scope,
  fence: Fence,
) {
  const { url, token } = yield* Client.settings().pipe(Effect.orDie);
  const client = Client.make(url, token);
  const ttlMs = (options.ttlSeconds ?? 60) * 1000;
  const where = `stack ${stack} stage ${stage}`;
  // The lease is ours until a sixth of its TTL before it could expire,
  // counted by the monotonic clock from when the request that set its
  // expiry was sent, so no rival can take it while this deploy still acts.
  const margin = ttlMs / 6;
  const sent = performance.now();
  let deadline = sent + ttlMs - margin;
  // Renewals may hand out a new token; the release presents the latest.
  let leaseToken: string | undefined;
  // Acquire and registering the release are one uninterruptible step, so a
  // granted lease always has a release, however the command ends.
  const grant: Client.StackLease = yield* Effect.acquireRelease(
    client
      .acquireStackLease(
        stack,
        stage,
        { ttlSeconds: ttlMs / 1000, holder: options.holder ?? defaultHolder() },
        LEASE_REQUEST_MS,
      )
      .pipe(
        Effect.catchTag("OrganismApiError", (error) =>
          Effect.die(
            new StackLeaseError({
              message:
                error.status === 409
                  ? `Organism: ${error.message}`
                  : `Organism: could not take the Stack lease of ${where}: ${error.message}`,
            }),
          ),
        ),
      ),
    (granted) =>
      Effect.suspend(() =>
        client.releaseStackLease(stack, stage, leaseToken ?? granted.token, LEASE_REQUEST_MS),
      ).pipe(
        Effect.catch((error) =>
          Effect.logWarning(
            `Organism: could not release the Stack lease of ${where}; it expires on its own: ${error.message}`,
          ),
        ),
      ),
  ).pipe(Scope.provide(scope));
  leaseToken = grant.token;

  // Each renewal gets until the next would be due; a failed one is retried
  // until the deadline, and a refused one means the lease is gone.
  const renew = Effect.suspend(() => {
    const at = performance.now();
    return client.renewStackLease(stack, stage, leaseToken!, ttlMs / 6).pipe(
      Effect.map((renewed) => {
        leaseToken = renewed.token;
        deadline = at + ttlMs - margin;
        return ttlMs / 3;
      }),
    );
  }).pipe(
    Effect.catch((error) =>
      error.status === 409
        ? fence
            .lose(`Organism: lost the Stack lease of ${where}: ${error.message}`)
            .pipe(Effect.as(ttlMs / 3))
        : Effect.logWarning(
            `Organism: could not renew the Stack lease of ${where}, retrying: ${error.message}`,
          ).pipe(Effect.as(Math.min(1000, ttlMs / 12))),
    ),
  );
  yield* Effect.gen(function* () {
    let wait = ttlMs / 3;
    while (!fence.isLost()) {
      yield* Effect.sleep(Duration.millis(wait));
      wait = yield* renew;
    }
  }).pipe(Effect.forkIn(scope));
  yield* Effect.gen(function* () {
    while (!fence.isLost()) {
      const left = deadline - performance.now();
      if (left <= 0) {
        return yield* fence.lose(
          `Organism: lost the Stack lease of ${where}: it could not be renewed in time, so this deploy stopped before another could take it`,
        );
      }
      yield* Effect.sleep(Duration.millis(left));
    }
  }).pipe(Effect.forkIn(scope));

  const store = yield* makeHttpStateStore({
    id: "organism",
    url,
    authToken: token,
    transformClient: (request) =>
      HttpClientRequest.setHeader(request, Client.STACK_LEASE_HEADER, leaseToken!),
  });
  // Every state request stops too once the lease is lost.
  return Object.fromEntries(
    Object.entries(store).map(([key, value]) => [
      key,
      typeof value === "function"
        ? (...args: any[]) => fence.guard((value as any)(...args))
        : value,
    ]),
  ) as unknown as StateService;
});
