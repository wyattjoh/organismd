// `Organism.state()`: Alchemy's StateService against organismd, which serves
// it at the paths of Alchemy's own HTTP state store, plus the Stack lease that
// keeps two deploys of one stack and stage from interleaving their writes.
// Under `alchemy dev` it is Alchemy's local state store instead.
import os from "node:os";
import { defaultProviderMode } from "alchemy/ProviderMode";
import { Stack } from "alchemy/Stack";
import { localState, makeHttpStateStore, State, type StateService } from "alchemy/State";
import { isPlainData } from "alchemy/Util/data";
import * as Context from "effect/Context";
import * as Deferred from "effect/Deferred";
import * as Duration from "effect/Duration";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as Redacted from "effect/Redacted";
import * as Scope from "effect/Scope";
import * as FetchHttpClient from "effect/http/FetchHttpClient";
import type * as HttpClient from "effect/http/HttpClient";
import * as HttpClientRequest from "effect/http/HttpClientRequest";
import * as Client from "./client.ts";

export type StateOptions = {
  /**
   * How long the Stack lease outlives a deploy that stops renewing it, such
   * as one that crashed. Renewed every third of it. Default 60, at most 3600.
   */
  ttlSeconds?: number;
  /**
   * Names this deploy in the refusal a concurrent one gets. Defaults to the
   * user, host, and process id. At most 256 bytes, without control characters.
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
 * Uses the selected Alchemy profile's Organism connection, overridden by
 * a complete `ORGANISM_URL` / `ORGANISM_API_TOKEN` pair.
 *
 * Under `alchemy dev` (the same run default that makes `providers()` local)
 * it is Alchemy's local state store under `.alchemy/state` instead: no
 * Organism connection, no Stack lease, and no request to organismd. The
 * options apply only to a live deploy.
 */
export const state = (options: StateOptions = {}): Layer.Layer<State, never, any> =>
  Layer.unwrap(
    Effect.map(defaultProviderMode, (mode) =>
      mode === "local" ? localState() : liveState(options),
    ),
  );

const liveState = (options: StateOptions): Layer.Layer<State, never, any> =>
  Layer.effectContext(
    Effect.gen(function* () {
      const stack = yield* Stack;
      const scope = yield* Effect.scope;
      const context = yield* Effect.context<HttpClient.HttpClient>();
      const ttlMs = (options.ttlSeconds ?? 60) * 1000;
      const fence = makeFence(stack.name, stack.stage, ttlMs);
      // Building the layer takes nothing: Alchemy also builds it to collect
      // auth providers, under a placeholder stage.
      const service = yield* Effect.cached(
        open(stack.name, stack.stage, ttlMs, options.holder, scope, fence).pipe(
          Effect.provideContext(context),
        ),
      );
      return Context.make(State, service).pipe(Context.add(Client.StackLeaseFence, fence));
    }),
  );

// Stock beta.88 SecretKey props and binding rows carry plain key material.
// Restore its Redacted representation on reads so both the State CLI and
// plan views of old props recognize it. The HTTP and Bucket shapes are unchanged.
const redactStoredKeys = <A>(value: A): A => {
  // These are fresh HTTP decodes. Keep their identity for Alchemy's codec marks.
  const visit = (input: unknown): void => {
    if (!isPlainData(input)) return;
    if (Array.isArray(input)) {
      input.forEach(visit);
      return;
    }
    const key = input.kind === "Cloudflare.Workers.SecretKey" || input.type === "secret_key";
    for (const [name, field] of Object.entries(input)) {
      if (key && (name === "keyBase64" || name === "keyJwk") && !Redacted.isRedacted(field)) {
        input[name] = Redacted.make(field);
      } else {
        visit(field);
      }
    }
  };
  visit(value);
  return value;
};

type Fence = ReturnType<typeof makeFence>;

/**
 * The Stack lease's hold on this deploy. The lease is ours until a sixth of
 * its TTL before it could expire, counted by the monotonic clock from when
 * the request that set its expiry was sent, so no rival can take it while
 * this deploy still acts. Every request checks that deadline as it's sent,
 * so a stalled event loop can't slip one past it; the watchdog only aborts
 * the requests already in flight.
 */
const makeFence = (stack: string, stage: string, ttlMs: number) => {
  const where = `stack ${stack} stage ${stage}`;
  const lost = Deferred.makeUnsafe<never>();
  let reason: Client.StackLeaseError | undefined;
  let token: string | undefined;
  // Nothing to hold before the lease is taken.
  let deadline = Number.POSITIVE_INFINITY;
  const lose = (message: string) => {
    if (!reason) {
      reason = new Client.StackLeaseError({
        message: `Organism: lost the Stack lease of ${where}: ${message}`,
      });
      Deferred.doneUnsafe(lost, Effect.die(reason));
    }
    return reason;
  };
  const check = () =>
    reason ??
    (performance.now() >= deadline
      ? lose("it could not be renewed in time, so this deploy stopped before another could take it")
      : undefined);
  return {
    where,
    guard: <A, E>(effect: Effect.Effect<A, E>): Effect.Effect<A, E> =>
      Effect.suspend(() => {
        const refused = check();
        return refused ? Effect.die(refused) : Effect.raceFirst(effect, Deferred.await(lost));
      }),
    fetch: ((input, init) => {
      const refused = check();
      return refused ? Promise.reject(refused) : fetch(input, init);
    }) as typeof globalThis.fetch,
    held: (): Client.HeldLease | undefined =>
      token === undefined ? undefined : { stack, stage, token },
    /**
     * Moves the deadline out after a grant or renewal of `granted` sent at
     * `sentAt`, unless the old one already passed; `false` once the lease is
     * lost.
     */
    extend: (sentAt: number, granted: string) => {
      if (check()) return false;
      deadline = sentAt + ttlMs - ttlMs / 6;
      token = granted;
      return true;
    },
    lose: (message: string) => Effect.sync(() => lose(message)),
    /**
     * Resolves once the lease is lost.
     */
    watch: Effect.gen(function* () {
      while (!check()) {
        yield* Effect.sleep(Duration.millis(Math.max(0, deadline - performance.now())));
      }
    }),
    isLost: () => reason !== undefined,
  };
};

const open = Effect.fn(function* (
  stack: string,
  stage: string,
  ttlMs: number,
  holder: string | undefined,
  scope: Scope.Scope,
  fence: Fence,
) {
  const { url, token } = yield* Client.settings().pipe(Effect.orDie);
  const client = Client.make(url, token);
  const { where } = fence;
  const sent = performance.now();
  // Renewals may hand out a new token; the release presents the latest.
  let leaseToken: string | undefined;
  // Acquire and registering the release are one uninterruptible step, so a
  // granted lease always has a release, however the command ends.
  const grant: Client.StackLease = yield* Effect.acquireRelease(
    client
      .acquireStackLease(
        stack,
        stage,
        { ttlSeconds: ttlMs / 1000, holder: holder ?? defaultHolder() },
        LEASE_REQUEST_MS,
      )
      .pipe(
        Effect.catchTag("OrganismApiError", (error) =>
          Effect.die(
            new Client.StackLeaseError({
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
  fence.extend(sent, grant.token);

  // Each renewal gets until the next would be due; a failed one is retried
  // until the deadline, and a refused one means the lease is gone.
  const renew = Effect.suspend(() => {
    const at = performance.now();
    return client.renewStackLease(stack, stage, leaseToken!, ttlMs / 6).pipe(
      Effect.map((renewed) => {
        leaseToken = renewed.token;
        fence.extend(at, renewed.token);
        return ttlMs / 3;
      }),
    );
  }).pipe(
    Effect.catch((error) =>
      error.status === 409
        ? fence.lose(error.message).pipe(Effect.as(ttlMs / 3))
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
  yield* fence.watch.pipe(Effect.forkIn(scope));

  const httpStore = yield* makeHttpStateStore({
    id: "organism",
    url,
    authToken: token,
    transformClient: (request) =>
      HttpClientRequest.setHeader(request, Client.STACK_LEASE_HEADER, leaseToken!),
  });
  const store: StateService = {
    ...httpStore,
    get: (request) => httpStore.get(request).pipe(Effect.map(redactStoredKeys)),
    getOutput: (request) => httpStore.getOutput(request).pipe(Effect.map(redactStoredKeys)),
    getReplacedResources: (request) =>
      httpStore.getReplacedResources(request).pipe(Effect.map(redactStoredKeys)),
  };
  // Every state request stops too once the lease is lost, and none is sent
  // past its deadline.
  return Object.fromEntries(
    Object.entries(store).map(([key, value]) => [
      key,
      typeof value === "function"
        ? (...args: any[]) =>
            fence.guard(
              (value as any)(...args).pipe(
                Effect.provideService(FetchHttpClient.Fetch, fence.fetch),
              ),
            )
        : value,
    ]),
  ) as unknown as StateService;
});
