// Organism's profile integration uses Alchemy's existing stored-token flow.
// Registration is lazy: listing/configuring profiles never contacts organismd.
import {
  AuthError,
  AuthProviders,
  getEnv,
  getEnvRedacted,
  ProfileStore,
  resolveProviderConfig,
} from "alchemy/Auth";
import {
  makeStoredAuthProvider,
  storedSecret,
  storedValueText,
  type StoredAuthConfig,
} from "alchemy/Auth/StoredAuthProvider";
import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import * as Option from "effect/Option";
import * as Redacted from "effect/Redacted";
import * as Schema from "effect/Schema";

/**
 * Environment variable holding organismd's TCP API URL.
 */
export const URL_ENV = "ORGANISM_URL";

/**
 * Environment variable holding organismd's TCP API bearer token.
 */
export const TOKEN_ENV = "ORGANISM_API_TOKEN";

/**
 * The organismd connection is missing or malformed.
 */
export class OrganismConfigError extends Data.TaggedError("OrganismConfigError")<{
  readonly message: string;
}> {}

/**
 * A resolved connection, with its token redacted until the HTTP boundary.
 */
export type OrganismCredentials = {
  readonly url: string;
  readonly token: Redacted.Redacted<string>;
};

const apiUrl = Schema.URLFromString.check(
  Schema.makeFilter((url) =>
    (url.protocol === "http:" || url.protocol === "https:") &&
    url.username === "" &&
    url.password === "" &&
    url.search === "" &&
    url.hash === ""
      ? undefined
      : "Expected an HTTP(S) API URL without credentials, query, or fragment",
  ),
);

const urlError = (value: string) =>
  Option.isSome(Schema.decodeUnknownOption(apiUrl)(value))
    ? undefined
    : "Expected a valid HTTP(S) API URL without credentials, query, or fragment";

const validate = Effect.fn(function* (connection: OrganismCredentials) {
  const parsed = yield* Schema.decodeUnknownEffect(apiUrl)(connection.url).pipe(
    Effect.mapError(
      () =>
        new OrganismConfigError({
          message:
            "Organism: url must be a valid http:// or https:// API URL without credentials, query, or fragment",
        }),
    ),
  );
  if (Redacted.value(connection.token).trim() === "") {
    return yield* new OrganismConfigError({ message: "Organism: apiToken must not be empty" });
  }
  return { url: parsed.href.replace(/\/+$/, ""), token: connection.token };
});

const readEnvironment = Effect.gen(function* () {
  const url = yield* getEnv(URL_ENV);
  const token = yield* getEnvRedacted(TOKEN_ENV);
  if (!url || !token) {
    return yield* new OrganismConfigError({
      message: `Organism: set ${URL_ENV} and ${TOKEN_ENV}, or configure an Organism profile with alchemy profile edit --profile <name> --add Organism`,
    });
  }
  return yield* validate({ url, token });
}).pipe(Effect.mapError((error) => new AuthError({ message: error.message })));

const auth = makeStoredAuthProvider<OrganismCredentials>({
  provider: "Organism",
  fields: [
    {
      name: "url",
      label: "Organism API URL",
      validate: urlError,
    },
    {
      name: "apiToken",
      label: "Organism API token",
      secret: true,
      validate: (value) => (value.trim() === "" ? "Required" : undefined),
    },
  ],
  toResolved: (values) => ({
    url: storedValueText(values.url) ?? "",
    token: storedSecret(values.apiToken) ?? Redacted.make(""),
  }),
  readEnvironment,
  environment: [
    { name: URL_ENV, required: true },
    { name: TOKEN_ENV, required: true, secret: true },
  ],
});

/**
 * Registers Organism's URL/token profile fields without resolving credentials.
 */
export const OrganismAuth = auth.layer;

/**
 * Resolves the selected Alchemy profile, or a complete environment override.
 * Partial environment settings never mix with a profile's credentials.
 * Uses Alchemy's ConfigProvider, so --env-file and CI follow CLI precedence.
 *
 * @returns The API URL and redacted token; performs no network requests.
 */
export const credentials = Effect.fn(function* () {
  const registry = yield* Effect.serviceOption(AuthProviders);
  const profiles = yield* Effect.serviceOption(ProfileStore);
  if (Option.isSome(registry) && registry.value.Organism && Option.isSome(profiles)) {
    const selected = yield* resolveProviderConfig<StoredAuthConfig, OrganismCredentials>(
      "Organism",
    ).pipe(
      Effect.provideService(AuthProviders, registry.value),
      Effect.provideService(ProfileStore, profiles.value),
      Effect.flatMap(({ resolve }) => resolve),
      Effect.mapError((error) => new OrganismConfigError({ message: error.message })),
    );
    return yield* validate(selected);
  }
  return yield* readEnvironment.pipe(
    Effect.mapError((error) => new OrganismConfigError({ message: error.message })),
  );
});
