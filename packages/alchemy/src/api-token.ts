// An API token the stack manages (ADR 0016). organismd shows a token's value
// once, so the first deploy keeps it in the stack's State, which organismd
// seals (ADR 0017), and every later one reads it back from there.
import type * as Cloudflare from "@alchemy.run/cloudflare";
import { createPhysicalName } from "alchemy/PhysicalName";
import * as Provider from "alchemy/Provider";
import { Resource } from "alchemy/Resource";
import * as Effect from "effect/Effect";
import type * as Redacted from "effect/Redacted";
import { UnsupportedResourceError } from "./checks.ts";
import * as Client from "./client.ts";

/**
 * What an {@link ApiToken} may do.
 */
export type ApiTokenProps = {
  /**
   * The token's role. Only `observer`, which reads status, events, logs and
   * Apps' Workers and changes nothing.
   */
  role: "observer";
};

/**
 * What the stack's State keeps of an {@link ApiToken}.
 */
export type ApiTokenAttributes = {
  /**
   * The id `organismctl token list` shows and `organismctl token revoke` takes.
   */
  tokenId: string;
  /**
   * Its generated name, which names the stack and stage.
   */
  tokenName: string;
  value: Redacted.Redacted<string>;
};

export type ApiToken = Resource<
  "Organism.ApiToken",
  ApiTokenProps,
  ApiTokenAttributes,
  never,
  Cloudflare.Providers
>;

/**
 * An API token of the stack's own, for a Worker that reads organismd's API.
 * The first deploy mints it, which takes an admin's API token; later ones
 * reuse it, and destroying the stack revokes it. To rotate it, revoke it with
 * `organismctl token revoke` and deploy as an admin.
 *
 * ```ts
 * const token = yield* Organism.ApiToken("Token", { role: "observer" });
 * // In a Worker's `env`: { ORGANISM_API_TOKEN: token.value }
 * ```
 */
export const ApiToken = Resource<ApiToken>("Organism.ApiToken");

/**
 * Adds, to organismd's refusal of a deploying token that isn't an admin's,
 * what `id` needs one for.
 */
const needsAdmin =
  (id: string) =>
  <A, E, R>(effect: Effect.Effect<A, E, R>) =>
    Effect.catchDefect(effect, (defect) =>
      Effect.die(
        defect instanceof Client.OrganismScopeError
          ? new Client.OrganismScopeError({
              message: `${defect.message}. Creating or revoking ApiToken ${id} takes an admin's API token`,
            })
          : defect,
      ),
    );

/**
 * The live provider. Token names aren't unique in organismd, but the
 * generated one holds this resource's instance id, so any token under it is
 * this resource's own: a deploy that stopped before State recorded its token
 * leaves one there, whose value is lost, and the next deploy revokes it.
 */
export const ApiTokenLive = () =>
  Provider.effect(
    ApiToken,
    Effect.gen(function* () {
      const client = yield* Client.fromEnv().pipe(Effect.orDie);
      const nameFor = (id: string, output: ApiTokenAttributes | undefined) =>
        output === undefined ? createPhysicalName({ id }) : Effect.succeed(output.tokenName);
      const held = (name: string) =>
        client
          .apiTokens()
          .pipe(Effect.map((tokens) => tokens.filter((token) => token.name === name)));
      // Only an admin may list tokens. Any other deploy trusts State, so it can
      // redeploy a stack whose token an admin's deploy minted.
      const isLive = (output: ApiTokenAttributes) =>
        held(output.tokenName).pipe(
          Effect.map((tokens) => tokens.some((token) => token.id === output.tokenId)),
          Effect.catchDefect((defect) =>
            defect instanceof Client.OrganismScopeError ? Effect.succeed(true) : Effect.die(defect),
          ),
        );
      return {
        // A create plans through `read`, so a deploying token that can't mint
        // one is refused before anything changes.
        read: ({ id, output }) =>
          output !== undefined
            ? Effect.succeed(output)
            : client.apiTokens().pipe(needsAdmin(id), Effect.as(undefined)),
        diff: Effect.fn(function* ({ output }) {
          if (output === undefined) {
            return undefined;
          }
          return (yield* isLive(output)) ? undefined : ({ action: "update" } as const);
        }),
        reconcile: Effect.fn(function* ({ id, news, output }) {
          if (output !== undefined && (yield* isLive(output))) {
            return output;
          }
          const tokenName = yield* nameFor(id, output);
          const tokens = yield* held(tokenName).pipe(needsAdmin(id));
          // organismd would refuse to store the value, leaving a live token
          // no one can use.
          if (client.leased() && (yield* client.digestKey()) === undefined) {
            return yield* new UnsupportedResourceError({
              message: `Organism: ApiToken ${id}: organismd needs a secrets identity (\`secrets\` in its config) to keep the token's value`,
            });
          }
          yield* Effect.forEach(tokens, (token) => client.revokeApiToken(token.id), {
            discard: true,
          });
          const minted = yield* client.createApiToken(tokenName, news.role);
          return { tokenId: minted.id, tokenName, value: minted.token };
        }),
        delete: Effect.fn(function* ({ id, output }) {
          const tokens = yield* held(yield* nameFor(id, output)).pipe(needsAdmin(id));
          yield* Effect.forEach(tokens, (token) => client.revokeApiToken(token.id), {
            discard: true,
          });
        }),
      };
    }),
  );

/**
 * The provider under `alchemy dev`, which runs without an Organism to mint
 * a token.
 */
export const ApiTokenLocal = () =>
  Provider.succeed(ApiToken, {
    reconcile: ({ id }) =>
      Effect.fail(
        new UnsupportedResourceError({
          message: `Organism: ApiToken ${id}: \`alchemy dev\` runs without an Organism, so it can't create an API token`,
        }),
      ),
    delete: () => Effect.void,
  });
