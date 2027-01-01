// The organismd HTTP/JSON API as the providers use it, over its TCP listener
// with a bearer token.
import * as Context from "effect/Context";
import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import * as Option from "effect/Option";
import * as Redacted from "effect/Redacted";
import { credentials } from "./auth.ts";
import type { OutboundDestination } from "./outbound.ts";

/**
 * A request organismd refused or could not serve.
 */
export class OrganismApiError extends Data.TaggedError("OrganismApiError")<{
  readonly method: string;
  readonly path: string;
  /**
   * The HTTP status, or `undefined` when organismd could not be reached.
   */
  readonly status: number | undefined;
  readonly message: string;
}> {}

/**
 * An App as organismd reports it.
 */
export type AppView = {
  name: string;
  /**
   * Whoever created the App, as its create named them, or took it over.
   */
  owner?: string | undefined;
  /**
   * Whom the App's last takeover (`PATCH` with `adopt`) took it from.
   */
  previousOwner?: string | undefined;
  /**
   * The stack and stage whose Stack lease created the App or took it over;
   * absent when no stack manages it.
   */
  managedBy?: { stack: string; stage: string } | null | undefined;
  version: string | null;
  /**
   * The Artifact the last Commit deployed, when organismd knows it.
   */
  artifact?: string | null | undefined;
  /**
   * The public port of the App's Node, on loopback.
   */
  port: number;
  instances: unknown[];
  memoryMb?: number | null | undefined;
  env?: Record<string, string> | undefined;
  /** Absent from a daemon without the setting, which records nothing. */
  recordRequests?: boolean | undefined;
  /** Whether deleting the App is refused; absent when it isn't. */
  protect?: boolean | undefined;
  /** The storage warning limit; absent without one. */
  storageWarnAtMb?: number | undefined;
  /**
   * The Workers of the App's last Commit, in deploy order; empty before
   * any Commit or once a Version was adopted.
   */
  workers?: WorkerView[] | undefined;
};

/**
 * One Worker of an App's last Commit, as organismd reports it. A Commit
 * naming each Worker's exposure reports its own Service, `{}` on an
 * Organism without Tailscale, and absent for a Worker without one.
 */
export type WorkerView = {
  script: string;
  artifact: string;
  service?: (ServiceView & { tags?: string[] | undefined }) | undefined;
  public?: { hostnames: string[]; urls: string[] } | undefined;
};

/**
 * Where one of an App's Tailscale Services stands, while the App is live on
 * a tailnet node.
 */
export type ServiceView = {
  service?: string | undefined;
  url?: string | null | undefined;
  state?: string | undefined;
  error?: string | null | undefined;
};

/**
 * The parts of `GET /status` the provider reads.
 */
export type Status = {
  /**
   * The Organism's id, derived from its bucket.
   */
  id: string;
  /**
   * The daemon's workerd Commit protocol version, absent on legacy daemons.
   */
  workerdCommitVersion?: number | undefined;
  /** Whether native Workflow definitions may have multiple binding names. */
  workerdWorkflowAliases?: boolean | undefined;
  /** Whether the daemon can settle replayed Durable Object moves. */
  workerdDurableObjectMoves?: boolean | undefined;
  /**
   * Whether a Commit can acknowledge App settings alongside its Workers.
   */
  workerdCommitSettings?: boolean | undefined;
  /** Whether an App takes the `recordRequests` setting. */
  workerdRecordRequests?: boolean | undefined;
  /** Whether an App takes the `protect` setting. */
  workerdProtect?: boolean | undefined;
  /** Whether an App takes the `storageWarnAtMb` setting. */
  workerdStorageWarning?: boolean | undefined;
  /** Whether a Commit can name the git commit it was made from. */
  workerdCommitSource?: boolean | undefined;
  /**
   * Whether a Commit can declare the tailnet destinations its App may call,
   * which takes App machines and the Sandbox.
   */
  workerdCommitOutbound?: boolean | undefined;
  /** Absent on a daemon predating Worker Access Commits. */
  workerAccessVersion?: number;
  sandbox?: { mode: "none" | "landlock" };
  /**
   * The public endpoint: whether organismd runs it, and the domains a
   * public hostname is one label under.
   */
  public?: { enabled: boolean; domains: string[] } | undefined;
  /**
   * The Organism's own tailnet node: whether organismd runs it, and the
   * tailnet's MagicDNS suffix once the node has read it, and whether each
   * App gets a machine of its own at its next Commit, absent on a daemon that
   * knows none.
   */
  tailscale?:
    | {
        enabled: boolean;
        magicDnsSuffix?: string | null | undefined;
        appMachines?: boolean | undefined;
      }
    | undefined;
};

/**
 * A scoped projection of the App's acknowledged Artifacts and held classes.
 * No uniqueKeys or Commit-only bindings leave the daemon.
 */
export type CommittedWorkers = {
  owner: string | null;
  managedBy: { stack: string; stage: string } | null;
  durableObjectClasses: { script: string; className: string }[];
  workers: (WorkerView & {
    config: {
      durable_objects?: { bindings?: { name: string; class_name: string }[] };
      migrations?: {
        tag?: string;
        renamed_classes?: { from: string; to: string }[];
        transferred_classes?: { from_script: string; from: string; to: string }[];
      }[];
    };
  })[];
};

/**
 * The settings an App Commit can replace. Omitted fields stay unchanged;
 * null memory selects automatic allocation and an empty env clears it.
 */
export type CommitSettings = {
  memoryMb?: number | null | undefined;
  env?: Record<string, string> | undefined;
  recordRequests?: boolean | undefined;
};

/** The git commit a deploy was made from. */
export type CommitSource = {
  commit: string;
  repository?: string | undefined;
};

/**
 * An API token as `GET /api-tokens` lists it, without its value.
 */
export type ApiTokenView = { id: string; name: string; role: string };

/**
 * A client for one organismd.
 */
export type Client = {
  /**
   * The Organism's id, from `GET /status`.
   */
  organismId: () => Effect.Effect<string, OrganismApiError>;
  /**
   * The Organism's status, from `GET /status`.
   */
  status: () => Effect.Effect<Status, OrganismApiError>;
  /**
   * The App, or `undefined` when it doesn't exist.
   */
  getApp: (name: string) => Effect.Effect<AppView | undefined, OrganismApiError>;
  /** Reads the App's acknowledged Workers and DO class holders together. */
  committedWorkers: (name: string) => Effect.Effect<CommittedWorkers | undefined, OrganismApiError>;
  createApp: (body: Record<string, unknown>) => Effect.Effect<AppView, OrganismApiError>;
  updateApp: (
    name: string,
    body: Record<string, unknown>,
  ) => Effect.Effect<AppView, OrganismApiError>;
  /**
   * Deletes the App and its Prefix; an App that is already gone succeeds.
   */
  deleteApp: (name: string) => Effect.Effect<void, OrganismApiError>;
  /**
   * Stages an Artifact and returns its content-addressed id.
   */
  stage: (artifact: Artifact) => Effect.Effect<string, OrganismApiError>;
  /**
   * The digests among `digests` whose asset bodies aren't staged yet.
   */
  missingAssets: (digests: string[]) => Effect.Effect<string[], OrganismApiError>;
  /**
   * Stages one asset body under its SHA-256 digest.
   */
  stageAsset: (sha256: string, body: Uint8Array) => Effect.Effect<void, OrganismApiError>;
  /**
   * Publishes an App's Workers and their native bindings together.
   */
  commit: (
    name: string,
    workers: ReadonlyArray<CommitWorker>,
    secrets: CommitSecrets | undefined,
    defaultScript: string,
    settings?: CommitSettings | undefined,
    source?: CommitSource | undefined,
    appTags?: readonly string[] | undefined,
    outbound?: readonly OutboundDestination[] | undefined,
  ) => Effect.Effect<CommitResult, OrganismApiError>;
  /**
   * Whether the deploy holds a Stack lease, so the Apps it creates or takes
   * over are managed by its stack; never with a state organismd doesn't keep.
   */
  leased: () => boolean;
  /**
   * The key, hex, that the deploy's stack and stage key their secrets
   * digests with, which organismd derives from its secrets identity and
   * hands only to the holder of that stage's live Stack lease; `undefined`
   * without a Stack lease (a state organismd doesn't keep) or on an
   * Organism without a secrets identity. Read once per stack and stage.
   */
  digestKey: () => Effect.Effect<string | undefined, OrganismApiError>;
  /**
   * Every API token organismd keeps, which only an admin may list.
   */
  apiTokens: () => Effect.Effect<ApiTokenView[], OrganismApiError>;
  /**
   * Mints an API token, which only an admin may do. Its value is in this
   * answer alone.
   */
  createApiToken: (
    name: string,
    role: "observer",
  ) => Effect.Effect<{ id: string; token: Redacted.Redacted<string> }, OrganismApiError>;
  /**
   * Revokes an API token; one that is already gone succeeds.
   */
  revokeApiToken: (id: string) => Effect.Effect<void, OrganismApiError>;
  /**
   * Takes the Stack lease of `stack` and `stage`; 409 while someone else
   * holds it.
   */
  acquireStackLease: (
    stack: string,
    stage: string,
    body: { ttlSeconds: number; holder: string },
    timeoutMs: number,
  ) => Effect.Effect<StackLease, OrganismApiError>;
  /**
   * Pushes the Stack lease's expiry out by its TTL.
   */
  renewStackLease: (
    stack: string,
    stage: string,
    token: string,
    timeoutMs: number,
  ) => Effect.Effect<StackLease, OrganismApiError>;
  releaseStackLease: (
    stack: string,
    stage: string,
    token: string,
    timeoutMs: number,
  ) => Effect.Effect<void, OrganismApiError>;
};

/**
 * A value workerd delivers as a native binding to one Worker.
 */
export type NativeBinding =
  | { type: "secret_text"; text: string }
  | { type: "json"; json: unknown }
  | ({
      type: "secret_key";
      algorithm: string | Record<string, unknown>;
      usages: (
        | "encrypt"
        | "decrypt"
        | "sign"
        | "verify"
        | "deriveKey"
        | "deriveBits"
        | "wrapKey"
        | "unwrapKey"
      )[];
      extractable?: boolean;
    } & ({ keyBase64: string } | { keyJwk: Record<string, unknown> }));

/**
 * A Commit's native bindings, keyed by script and binding name.
 */
export type CommitSecrets = Record<string, Record<string, NativeBinding>>;

/**
 * One Worker of a Commit: its staged Artifact and its script name, which it
 * deploys under and the App's service bindings reach it by, with its own
 * Service (`null` for none), public hostnames (`null` for none), and optional
 * Access program. The daemon generates the router, not the provider.
 */
export type CommitWorker = {
  artifact: string;
  script: string;
  service: { tags?: string[] } | null;
  public: { hostnames: string[] } | null;
  access?: import("./commit.ts").AccessMarker;
};

/**
 * A Commit's outcome.
 */
export type CommitResult = {
  version: string;
};

/**
 * A Stack lease as organismd grants it.
 */
export type StackLease = {
  token: string;
  holder: string;
  ttlSeconds: number;
  /**
   * Milliseconds since the epoch.
   */
  expiresAt: number;
};

/**
 * The header that presents a Stack lease's token.
 */
export const STACK_LEASE_HEADER = "Organism-Stack-Lease";

/**
 * The headers naming the stack and stage, each percent-encoded, whose Stack
 * lease a request that changes an App presents.
 */
const STACK_HEADER = "Organism-Stack";
const STAGE_HEADER = "Organism-Stage";

/**
 * The Stack lease a deploy holds, as its requests present it.
 */
export type HeldLease = { stack: string; stage: string; token: string };

/**
 * A built Worker in the shape `POST /artifacts` takes: one JavaScript module,
 * wasm modules as base64, organismd `wrangler.json` keys, and the manifest of
 * the static assets `config.assets` serves, whose bodies are staged first.
 * An asset-only Worker has no module, and organismd serves it as an asset-only
 * project.
 */
export type Artifact = {
  module?: { name: string; content: string } | undefined;
  wasm: { name: string; content: string }[];
  config: Record<string, unknown>;
  assets?: AssetEntry[];
  /**
   * The migration files of the D1 databases `config.d1_databases` declares,
   * each named by its path inside its database's `migrations_dir`, which
   * organismd applies at Commit (ADR 0020).
   */
  d1Migrations?: { name: string; content: string }[];
};

/**
 * One static asset: its path in the asset directory, without a leading
 * `/`, and its body's SHA-256 and size.
 */
export type AssetEntry = { path: string; sha256: string; size: number };

/**
 * Resolves profile/environment credentials, revealing the token for HTTP I/O.
 */
export const settings = Effect.fn(function* () {
  const { url, token } = yield* credentials();
  return { url, token: Redacted.value(token) };
});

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

/**
 * organismd refused a request (403) because the API token's role or Scope
 * doesn't reach it: a deploy token reaches only the Apps, State and Stack
 * leases of its one stack's stages, and creates or deletes Apps only when
 * its Scope allows it.
 */
export class OrganismScopeError extends Data.TaggedError("OrganismScopeError")<{
  readonly message: string;
}> {
  readonly [UserFacing] = true;
}

/**
 * The daemon does not advertise a workerd Commit protocol this provider supports.
 */
export class WorkerdCommitVersionError extends Data.TaggedError("WorkerdCommitVersionError")<{
  readonly message: string;
}> {
  readonly [UserFacing] = true;
}

/**
 * Guards a deploy's organismd requests with its Stack lease.
 */
export type Fence = {
  /**
   * Interrupts the effect, aborting its requests, once the lease is lost.
   */
  readonly guard: <A, E>(effect: Effect.Effect<A, E>) => Effect.Effect<A, E>;
  /**
   * `fetch`, except that it throws `StackLeaseError` instead of sending
   * anything once the lease is lost or overdue, checked as it sends.
   */
  readonly fetch: typeof globalThis.fetch;
  /**
   * The lease as it stands, once taken, which every request that changes an
   * App presents so organismd refuses it once the lease is no longer live.
   */
  readonly held: () => HeldLease | undefined;
};

/**
 * The stack's Fence, which `Organism.state()` provides.
 */
export class StackLeaseFence extends Context.Service<StackLeaseFence, Fence>()(
  "organism/StackLeaseFence",
) {}

/**
 * A client for the organismd the selected profile or environment names.
 */
export const fromEnv = Effect.fn(function* () {
  const { url, token } = yield* settings();
  const fence = yield* Effect.serviceOption(StackLeaseFence);
  return make(url, token, Option.getOrUndefined(fence));
});

type RequestOptions = {
  accept?: (status: number) => boolean;
  /**
   * Presents the deploy's Stack lease, when it holds one.
   */
  leased?: boolean;
  headers?: Record<string, string>;
  /**
   * Aborts the request after this long; by default it waits as long as
   * organismd takes, which a Commit's health wait needs.
   */
  timeoutMs?: number;
};

/**
 * The headers that present `held`, or none without a lease.
 */
const presentHeld = (held: HeldLease | undefined): Record<string, string> =>
  held === undefined
    ? {}
    : {
        [STACK_LEASE_HEADER]: held.token,
        [STACK_HEADER]: encodeURIComponent(held.stack),
        [STAGE_HEADER]: encodeURIComponent(held.stage),
      };

/**
 * A client for the organismd at `url`, authenticating with `token`.
 */
export const make = (
  url: string,
  token: string,
  fence: Fence = {
    guard: (effect) => effect,
    fetch: ((input, init) => fetch(input, init)) as typeof globalThis.fetch,
    held: () => undefined,
  },
): Client => {
  const request = <T>(
    method: string,
    path: string,
    body: unknown,
    {
      accept = (status) => status >= 200 && status < 300,
      headers = {},
      leased = false,
      timeoutMs,
    }: RequestOptions = {},
  ): Effect.Effect<{ status: number; body: T }, OrganismApiError> =>
    Effect.tryPromise({
      try: async (signal) => {
        const response = await fence.fetch(`${url}${path}`, {
          method,
          signal:
            timeoutMs === undefined
              ? signal
              : AbortSignal.any([signal, AbortSignal.timeout(timeoutMs)]),
          headers: {
            authorization: `Bearer ${token}`,
            ...(leased ? presentHeld(fence.held()) : {}),
            ...headers,
            ...(body === undefined
              ? {}
              : {
                  "content-type":
                    body instanceof Uint8Array ? "application/octet-stream" : "application/json",
                }),
          },
          body:
            body === undefined || body instanceof Uint8Array
              ? (body as Uint8Array<ArrayBuffer> | undefined)
              : JSON.stringify(body),
        });
        const text = await response.text();
        const parsed = text ? JSON.parse(text) : undefined;
        return { status: response.status, body: parsed };
      },
      catch: (cause) =>
        cause instanceof StackLeaseError
          ? cause
          : new OrganismApiError({
              method,
              path,
              status: undefined,
              message: `organismd at ${url} is unreachable: ${String(cause)}`,
            }),
    }).pipe(
      Effect.catchTag("StackLeaseError", (error) => Effect.die(error)),
      fence.guard,
      Effect.flatMap((response) => {
        if (accept(response.status)) {
          return Effect.succeed(response as { status: number; body: T });
        }
        const message =
          (response.body as { error?: string } | undefined)?.error ?? `HTTP ${response.status}`;
        // No retry or fallback can help a token refused its route or App,
        // so the deploy stops with organismd's reason, which names the
        // token's Scope.
        if (response.status === 403) {
          return Effect.die(
            new OrganismScopeError({
              message: `Organism: ${method} ${path} was refused to this API token: ${message}`,
            }),
          );
        }
        return Effect.fail(
          new OrganismApiError({ method, path, status: response.status, message }),
        );
      }),
    );
  const app = (name: string) => `/apps/${encodeURIComponent(name)}`;
  // Each stack and stage's digest key, which never changes for an Organism.
  const digestKeys = new Map<string, string | undefined>();
  const lease = (stack: string, stage: string) =>
    `/state/stacks/${encodeURIComponent(stack)}/stages/${encodeURIComponent(stage)}/lease`;
  const presenting = (token: string, timeoutMs: number) => ({
    headers: { [STACK_LEASE_HEADER]: token },
    timeoutMs,
  });
  return {
    organismId: () =>
      request<{ id: string }>("GET", "/status", undefined).pipe(
        Effect.map((response) => response.body.id),
      ),
    status: () =>
      request<Status>("GET", "/status", undefined).pipe(Effect.map((response) => response.body)),
    getApp: (name) =>
      request<AppView>("GET", app(name), undefined, {
        accept: (status) => status === 200 || status === 404,
      }).pipe(Effect.map((response) => (response.status === 404 ? undefined : response.body))),
    committedWorkers: (name) =>
      request<CommittedWorkers>("GET", `${app(name)}/workers`, undefined, {
        accept: (status) => status === 200 || status === 404,
      }).pipe(Effect.map((response) => (response.status === 404 ? undefined : response.body))),
    createApp: (body) =>
      request<AppView>("POST", "/apps", body, { leased: true }).pipe(
        Effect.map((response) => response.body),
      ),
    updateApp: (name, body) =>
      request<AppView>("PATCH", app(name), body, { leased: true }).pipe(
        Effect.map((response) => response.body),
      ),
    deleteApp: (name) =>
      request("DELETE", app(name), undefined, {
        accept: (status) => status === 204 || status === 404,
        leased: true,
      }).pipe(Effect.asVoid),
    stage: (artifact) =>
      request<{ id: string }>("POST", "/artifacts", artifact, { leased: true }).pipe(
        Effect.map((response) => response.body.id),
      ),
    missingAssets: (digests) =>
      request<{ missing: string[] }>("POST", "/artifacts/assets/missing", { digests }).pipe(
        Effect.map((response) => response.body.missing),
      ),
    stageAsset: (sha256, body) =>
      request("PUT", `/artifacts/assets/${sha256}`, body, { leased: true }).pipe(Effect.asVoid),
    commit: (name, workers, secrets, defaultScript, settings, source, appTags, outbound) =>
      request<CommitResult>(
        "POST",
        `${app(name)}/commit`,
        {
          workers,
          defaultScript,
          ...(secrets === undefined ? {} : { secrets }),
          ...(settings === undefined ? {} : { settings }),
          ...(source === undefined ? {} : { source }),
          ...(appTags === undefined ? {} : { appTags }),
          ...(outbound === undefined ? {} : { outbound }),
        },
        { leased: true },
      ).pipe(Effect.map((response) => response.body)),
    leased: () => fence.held() !== undefined,
    digestKey: () => {
      const held = fence.held();
      if (held === undefined) {
        return Effect.succeed(undefined);
      }
      const id = JSON.stringify([held.stack, held.stage]);
      if (digestKeys.has(id)) {
        return Effect.succeed(digestKeys.get(id));
      }
      const path = lease(held.stack, held.stage).replace(/\/lease$/, "/digest-key");
      return request<{ key: string }>("GET", path, undefined, { leased: true }).pipe(
        Effect.map((response): string | undefined => response.body.key),
        Effect.catchIf(
          (error) =>
            error.status === 409 && error.message.includes("a secrets identity is required"),
          () => Effect.succeed(undefined),
        ),
        Effect.tap((key) => Effect.sync(() => digestKeys.set(id, key))),
      );
    },
    apiTokens: () =>
      request<ApiTokenView[]>("GET", "/api-tokens", undefined).pipe(
        Effect.map((response) => response.body),
      ),
    createApiToken: (name, role) =>
      request<{ id: string; token: string }>("POST", "/api-tokens", { name, role }).pipe(
        Effect.map(({ body }) => ({ id: body.id, token: Redacted.make(body.token) })),
      ),
    revokeApiToken: (id) =>
      request("DELETE", `/api-tokens/${encodeURIComponent(id)}`, undefined, {
        accept: (status) => status === 204 || status === 404,
      }).pipe(Effect.asVoid),
    acquireStackLease: (stack, stage, body, timeoutMs) =>
      request<StackLease>("POST", lease(stack, stage), body, { timeoutMs }).pipe(
        Effect.map((response) => response.body),
      ),
    renewStackLease: (stack, stage, token, timeoutMs) =>
      request<StackLease>("PUT", lease(stack, stage), undefined, presenting(token, timeoutMs)).pipe(
        Effect.map((response) => response.body),
      ),
    releaseStackLease: (stack, stage, token, timeoutMs) =>
      request("DELETE", lease(stack, stage), undefined, presenting(token, timeoutMs)).pipe(
        Effect.asVoid,
      ),
  };
};
