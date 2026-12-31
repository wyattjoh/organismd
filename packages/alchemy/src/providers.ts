// The Organism provider collection (ADR 0003), registered under Alchemy's own
// `Cloudflare.Providers` tag so stock Cloudflare resource types type-check
// unchanged. Live mode talks to organismd; local mode (`alchemy dev`)
// delegates to Alchemy's stock workerd providers.
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Command from "alchemy/Command";
import * as ProviderLayer from "alchemy/Local/ProviderLayer";
import * as Provider from "alchemy/Provider";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as Redacted from "effect/Redacted";
import { ApiToken, ApiTokenLive, ApiTokenLocal } from "./api-token.ts";
import { OrganismAuth } from "./auth.ts";
import { Backfill, DOMAIN_BACKFILL_MODULE, DomainProviders } from "./domain.ts";
import { LegacyAppLive, LegacyAppLocal, LegacyAppResource } from "./legacy.ts";
import {
  AccessApplicationLive,
  AccessGroupLive,
  AccessPolicyLive,
  BackfillLive,
  BucketLive,
  ConsumerLive,
  ContainerLive,
  DatabaseLive,
  NamespaceLive,
  QueueLive,
  WorkflowLive,
} from "./resources.ts";
import { WorkerLive } from "./worker.ts";

/**
 * The account id the synthetic Cloudflare environment reports. Only stock
 * local providers read it; nothing in an Organism stack calls Cloudflare.
 */
const PLACEHOLDER_ACCOUNT_ID = "0".repeat(32);

/**
 * The stock local variant of a stock `ProviderLayer.dual` registration.
 * Alchemy doesn't export `localRuntimeServices`, so instead of composing its
 * local Worker provider directly, this builds the stock dual and takes its
 * lazily built `modes.local` service.
 */
const stockLocal = (
  cls: { Type: string },
  stockDual: Layer.Layer<any, any, any>,
): Layer.Layer<any, never, any> =>
  Layer.effect(
    Provider.Provider(cls.Type) as any,
    Effect.gen(function* () {
      const service: Provider.ProviderService = yield* Provider.Provider(cls.Type) as any;
      return yield* service.modes!.local;
    }),
  ).pipe(Layer.provide(stockDual)) as any;

/**
 * Domain's own backfill provider for local mode, from `@alchemy.run/domain`,
 * which a stack declaring a backfill has installed: `alchemy dev` backfills
 * on the model's first call, as it does with Domain's own providers.
 */
const domainBackfillLocal = (): Layer.Layer<any, never, any> =>
  Layer.unwrap(
    Effect.promise(() => import(DOMAIN_BACKFILL_MODULE)).pipe(
      Effect.map((module: { BackfillProvider: () => Layer.Layer<any, any, any> }) =>
        stockLocal(Backfill, module.BackfillProvider()),
      ),
    ),
  );

/**
 * A synthetic Cloudflare environment for the stock local providers, which
 * read it for an account id.
 */
const PlaceholderCloudflareEnvironment = Layer.succeed(
  Cloudflare.CloudflareEnvironment,
  Effect.succeed({
    type: "apiToken" as const,
    apiToken: Redacted.make("organism-placeholder"),
    accountId: PLACEHOLDER_ACCOUNT_ID,
    source: { type: "env" as const },
  }) as any,
);

/**
 * Providers that deploy a stack's `Cloudflare.Worker` resources, and the
 * Websites built on them, to an Organism, with identity-only providers for the KV
 * namespaces, D1 databases, Queues, Queue Consumers, R2 buckets, Workflows,
 * and Containers its Workers use, and, under Domain's own collection tag, a
 * provider for the backfill of `@alchemy.run/domain` models that reports
 * complete at once. Swap them in for `Cloudflare.providers()` and, in a
 * stack deploying a Domain model, `DomainCloudflare.providers()` too.
 *
 * Live mode resolves the selected Alchemy profile's Organism credentials,
 * overridden by a complete `ORGANISM_URL` / `ORGANISM_API_TOKEN` pair.
 * `alchemy dev` runs on Alchemy's stock local
 * workerd provider instead, and still needs placeholder
 * `CLOUDFLARE_ACCOUNT_ID` (32 hex digits) and `CLOUDFLARE_API_TOKEN` values or
 * a Cloudflare profile. Its state is local too, from `Organism.state()`, so
 * a dev run needs no Organism connection.
 *
 * @returns The provider layer for `Alchemy.Stack`'s `providers` option.
 */
export const providers = () =>
  Layer.mergeAll(cloudflareProviders(), domainProviders()).pipe(
    Layer.provide(OrganismAuth),
    // `Cloudflare.Website.StaticSite` runs its build command through a
    // `Command.Build`, as in Alchemy's own collection.
    Layer.provideMerge(Command.providers()),
    // Provider methods run against the stack's context, not this layer's
    // build context, so the environment must be merged into the output.
    Layer.provideMerge(PlaceholderCloudflareEnvironment),
    Layer.orDie,
  );

/**
 * The Cloudflare collection of {@link providers}.
 */
const cloudflareProviders = () =>
  Layer.effect(
    Cloudflare.Providers,
    Provider.collection([
      Cloudflare.Worker,
      Cloudflare.Access.Application,
      Cloudflare.Access.Group,
      Cloudflare.Access.Policy,
      Cloudflare.KV.Namespace,
      Cloudflare.D1.Database,
      Cloudflare.Queues.Queue,
      Cloudflare.Queues.Consumer,
      Cloudflare.R2.Bucket,
      Cloudflare.WorkflowResource,
      // The Container's resource registers through its platform, as in
      // Alchemy's own collection.
      Cloudflare.ContainerPlatform,
      ApiToken,
      // Only for the state rows the removed `Organism.App` left.
      LegacyAppResource,
    ]),
  ).pipe(
    Layer.provide(
      Layer.mergeAll(
        AccessApplicationLive(),
        AccessGroupLive(),
        AccessPolicyLive(),
        ProviderLayer.dual(Cloudflare.Worker, {
          live: () => WorkerLive(),
          local: () => stockLocal(Cloudflare.Worker, Cloudflare.Workers.WorkerProvider()),
        }),
        ProviderLayer.dual(Cloudflare.KV.Namespace, {
          live: () => NamespaceLive(),
          local: () => stockLocal(Cloudflare.KV.Namespace, Cloudflare.KV.NamespaceProvider()),
        }),
        ProviderLayer.dual(Cloudflare.D1.Database, {
          live: () => DatabaseLive(),
          local: () => stockLocal(Cloudflare.D1.Database, Cloudflare.D1.DatabaseProvider()),
        }),
        ProviderLayer.dual(Cloudflare.Queues.Queue, {
          live: () => QueueLive(),
          local: () => stockLocal(Cloudflare.Queues.Queue, Cloudflare.Queues.QueueProvider()),
        }),
        ProviderLayer.dual(Cloudflare.Queues.Consumer, {
          live: () => ConsumerLive(),
          local: () => stockLocal(Cloudflare.Queues.Consumer, Cloudflare.Queues.ConsumerProvider()),
        }),
        ProviderLayer.dual(Cloudflare.R2.Bucket, {
          live: () => BucketLive(),
          local: () => stockLocal(Cloudflare.R2.Bucket, Cloudflare.R2.BucketProvider()),
        }),
        ProviderLayer.dual(Cloudflare.WorkflowResource, {
          live: () => WorkflowLive(),
          local: () => stockLocal(Cloudflare.WorkflowResource, Cloudflare.WorkflowProvider()),
        }),
        ProviderLayer.dual(Cloudflare.Container, {
          live: () => ContainerLive(),
          local: () => stockLocal(Cloudflare.Container, Cloudflare.ContainerProvider()),
        }),
        ProviderLayer.dual(ApiToken, {
          live: () => ApiTokenLive(),
          local: () => ApiTokenLocal(),
        }),
        ProviderLayer.dual(LegacyAppResource, {
          live: () => LegacyAppLive(),
          local: () => LegacyAppLocal(),
        }),
      ),
    ),
  );

/**
 * The Domain collection of {@link providers}, under Domain's own tag.
 */
const domainProviders = () =>
  Layer.effect(DomainProviders, Provider.collection([Backfill])).pipe(
    Layer.provide(
      ProviderLayer.dual(Backfill, {
        live: () => BackfillLive(),
        local: () => domainBackfillLocal(),
      }),
    ),
  );
