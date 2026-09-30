// The organismd HTTP/JSON API as the providers use it, over its TCP listener
// with a bearer token.
import * as Data from "effect/Data";
import * as Effect from "effect/Effect";

/**
 * Environment variable holding organismd's TCP API URL, such as
 * `http://127.0.0.1:7070`.
 */
export const URL_ENV = "ORGANISM_URL";

/**
 * Environment variable holding the bearer token organismd's TCP API requires.
 */
export const TOKEN_ENV = "ORGANISM_API_TOKEN";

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
 * The organismd environment is missing or malformed.
 */
export class OrganismConfigError extends Data.TaggedError("OrganismConfigError")<{
  readonly message: string;
}> {}

/**
 * An App as organismd reports it.
 */
export type AppView = {
  name: string;
  hosts: string[];
  /**
   * Whoever created the App, as its create named them.
   */
  owner?: string | undefined;
  version: string | null;
  nodes: unknown[];
  memoryMb?: number | null | undefined;
  placementWeight?: number | null | undefined;
  env?: Record<string, string> | undefined;
};

/**
 * A client for one organismd.
 */
export type Client = {
  /**
   * The Organism's id, from `GET /status`.
   */
  organismId: () => Effect.Effect<string, OrganismApiError>;
  /**
   * The App, or `undefined` when it doesn't exist.
   */
  getApp: (name: string) => Effect.Effect<AppView | undefined, OrganismApiError>;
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
   * Commits a staged Artifact to the App and returns the new Version.
   */
  commit: (name: string, artifact: string) => Effect.Effect<string, OrganismApiError>;
};

/**
 * A built Worker in the shape `POST /artifacts` takes: one JavaScript module,
 * wasm modules as base64, and celld `wrangler.json` keys.
 */
export type Artifact = {
  module: { name: string; content: string };
  wasm: { name: string; content: string }[];
  config: Record<string, unknown>;
};

/**
 * Reads the organismd URL and token from the environment.
 */
export const fromEnv = Effect.fn(function* () {
  const url = process.env[URL_ENV];
  const token = process.env[TOKEN_ENV];
  if (!url || !token) {
    return yield* new OrganismConfigError({
      message: `Organism: set ${URL_ENV} to organismd's API URL and ${TOKEN_ENV} to its bearer token`,
    });
  }
  if (!/^https?:\/\//.test(url)) {
    return yield* new OrganismConfigError({
      message: `Organism: ${URL_ENV} must be an http:// or https:// URL, got ${JSON.stringify(url)}`,
    });
  }
  return make(url.replace(/\/+$/, ""), token);
});

/**
 * A client for the organismd at `url`, authenticating with `token`.
 */
export const make = (url: string, token: string): Client => {
  const request = <T>(
    method: string,
    path: string,
    body: unknown,
    accept: (status: number) => boolean = (status) => status >= 200 && status < 300,
  ): Effect.Effect<{ status: number; body: T }, OrganismApiError> =>
    Effect.tryPromise({
      try: async () => {
        const response = await fetch(`${url}${path}`, {
          method,
          headers: {
            authorization: `Bearer ${token}`,
            ...(body === undefined ? {} : { "content-type": "application/json" }),
          },
          body: body === undefined ? undefined : JSON.stringify(body),
        });
        const text = await response.text();
        const parsed = text ? JSON.parse(text) : undefined;
        return { status: response.status, body: parsed };
      },
      catch: (cause) =>
        new OrganismApiError({
          method,
          path,
          status: undefined,
          message: `organismd at ${url} is unreachable: ${String(cause)}`,
        }),
    }).pipe(
      Effect.flatMap((response) =>
        accept(response.status)
          ? Effect.succeed(response as { status: number; body: T })
          : Effect.fail(
              new OrganismApiError({
                method,
                path,
                status: response.status,
                message:
                  (response.body as { error?: string } | undefined)?.error ??
                  `HTTP ${response.status}`,
              }),
            ),
      ),
    );
  const app = (name: string) => `/apps/${encodeURIComponent(name)}`;
  return {
    organismId: () =>
      request<{ id: string }>("GET", "/status", undefined).pipe(
        Effect.map((response) => response.body.id),
      ),
    getApp: (name) =>
      request<AppView>(
        "GET",
        app(name),
        undefined,
        (status) => status === 200 || status === 404,
      ).pipe(Effect.map((response) => (response.status === 404 ? undefined : response.body))),
    createApp: (body) =>
      request<AppView>("POST", "/apps", body).pipe(Effect.map((response) => response.body)),
    updateApp: (name, body) =>
      request<AppView>("PATCH", app(name), body).pipe(Effect.map((response) => response.body)),
    deleteApp: (name) =>
      request("DELETE", app(name), undefined, (status) => status === 204 || status === 404).pipe(
        Effect.asVoid,
      ),
    stage: (artifact) =>
      request<{ id: string }>("POST", "/artifacts", artifact).pipe(
        Effect.map((response) => response.body.id),
      ),
    commit: (name, artifact) =>
      request<{ version: string }>("POST", `${app(name)}/commit`, {
        artifact,
      }).pipe(Effect.map((response) => response.body.version)),
  };
};
