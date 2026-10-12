// What a stack's state may still hold of the removed `Organism.App`
// resource. Alchemy refuses to plan a state row whose type no provider
// handles, so this provider stays registered for those rows alone: a stack
// can't declare one any more, and removing a row leaves its App to the
// Workers that take it over with `alchemy deploy --adopt`, or to its
// operator. The App is never deleted from here, since a stack loses the row
// by upgrading this package rather than by choosing to delete the App.
import * as Provider from "alchemy/Provider";
import { Resource } from "alchemy/Resource";
import * as Effect from "effect/Effect";
import { ownerOf } from "./component.ts";
import { UnsupportedResourceError } from "./checks.ts";
import * as Client from "./client.ts";

/**
 * The type of the state rows `Organism.App` left.
 */
const LEGACY_APP_TYPE = "Organism.App";

/**
 * What such a row records of its App: its name, which is also its Prefix.
 */
type LegacyAppAttributes = { name: string };

type LegacyApp = Resource<
  typeof LEGACY_APP_TYPE,
  Record<string, unknown>,
  LegacyAppAttributes,
  never,
  never
>;

/**
 * The resource the legacy rows' providers register for.
 */
export const LegacyAppResource = Resource<LegacyApp>(LEGACY_APP_TYPE);

const removed = Effect.fn(function* () {
  return yield* new UnsupportedResourceError({
    message:
      "Organism: `Organism.App` was removed; a Worker is its own App now. Pin the Worker the App served first to the App's name, move the App's settings onto it (`organism`, `domain`, `workersDev`), and deploy with `--adopt`",
  });
});

/**
 * The live provider: it refuses a declared row and, when a row is removed,
 * leaves its App, warning when no Worker took it over.
 */
export const LegacyAppLive = () =>
  Provider.effect(
    LegacyAppResource,
    Effect.gen(function* () {
      const client = yield* Client.fromEnv().pipe(Effect.orDie);
      return {
        reconcile: removed,
        delete: Effect.fn(function* ({ fqn, instanceId, output }) {
          const view = yield* client.getApp(output.name);
          if (view === undefined || view.owner !== (yield* ownerOf(fqn, instanceId))) {
            return;
          }
          yield* Effect.logWarning(
            `Organism: App ${output.name}, which the removed \`Organism.App\` ${fqn} deployed, is left as it is with its data; take it over by pinning a Worker's \`name\` to ${output.name} and deploying with \`--adopt\`, or delete it with \`organismctl app delete ${output.name}\``,
          );
        }),
      };
    }),
  );

/**
 * The provider under `alchemy dev`, where a row's App is local and goes
 * with it.
 */
export const LegacyAppLocal = () =>
  Provider.succeed(LegacyAppResource, {
    reconcile: removed,
    delete: () => Effect.void,
  });
