// The App a component of Workers deploys as (`component.ts`): its create
// body, its owner tag, and its Workers' Tailscale Services as organismd
// reports them. An App's exposure is each Worker's own, set by its Commits;
// the App itself carries only App-wide settings.
import { Stack } from "alchemy/Stack";
import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import type * as Client from "./client.ts";
import type { AppSettings } from "./settings.ts";

/**
 * One of an App's Tailscale Services, a Worker's own, as organismd reports
 * it.
 */
export type AppService = {
  /**
   * `svc:<script>`, the Worker's own script name.
   */
  service: string;
  /**
   * `https://<script>.<tailnet>.ts.net`, once organismd knows the tailnet's
   * MagicDNS suffix.
   */
  url: string | undefined;
  /**
   * `defining`, `awaitingApproval`, `serving`, `conflict` or `error`.
   */
  state: string;
  /**
   * Why the service is in conflict or failed, when it is.
   */
  error: string | undefined;
};

/**
 * The App's configuration was refused, such as a pinned name a live App
 * already has.
 */
export class AppConflictError extends Data.TaggedError("AppConflictError")<{
  readonly message: string;
}> {}

export const oneServiceOf = (view: Client.ServiceView | undefined): AppService | undefined =>
  view?.service === undefined || view.state === undefined
    ? undefined
    : {
        service: view.service,
        url: view.url ?? undefined,
        state: view.state,
        error: view.error ?? undefined,
      };

/**
 * Why a deploy should mention the Worker `id`'s service, or `undefined`
 * while it serves or is still being defined.
 */
export const serviceNotice = (id: string, service: AppService | undefined) => {
  if (service === undefined) {
    return undefined;
  }
  const why = service.error === undefined ? "" : `: ${service.error}`;
  switch (service.state) {
    case "awaitingApproval":
      return `Organism: Worker ${id}'s Tailscale Service ${service.service} is awaitingApproval; the Worker is deployed, but the tailnet hasn't approved this node to host the service. Check the policy's \`autoApprovers.services\` for its tags, or approve it in the admin console`;
    case "conflict":
      return `Organism: Worker ${id}'s Tailscale Service ${service.service} is in conflict${why}; the Worker is deployed, but organismd leaves a service it doesn't own alone. Delete that service or pin another \`name\``;
    case "error":
      return `Organism: Worker ${id}'s Tailscale Service ${service.service} is in error${why}; the Worker is deployed, and organismd keeps retrying the service`;
    default:
      return undefined;
  }
};

/**
 * How long a deploy waits for organismd to settle the App's services: to
 * know their URLs and see them defined and approved.
 */
const SERVICE_SETTLE_MS = 30_000;
const SERVICE_POLL_MS = 500;
/**
 * States a deploy waits out, since a tailnet with an approval rule usually
 * approves a new service within seconds.
 */
const UNSETTLED = new Set(["defining", "awaitingApproval"]);

/**
 * The body of the `POST /apps` that creates the App `name` with its
 * members' App-wide `settings`. organismd refuses fields it doesn't know, so
 * unset settings are left out.
 */
export const createBody = (name: string, owner: string, settings: AppSettings) => ({
  name,
  owner,
  ...(settings.memoryMb === undefined ? {} : { memoryMb: settings.memoryMb }),
  ...(settings.placementWeight === undefined ? {} : { placementWeight: settings.placementWeight }),
  ...(Object.keys(settings.nodeEnv).length === 0 ? {} : { env: settings.nodeEnv }),
});

/**
 * The tag an App records as its owner: the Alchemy resource instance that
 * created it. A create whose response was lost finds its App again by it.
 */
export const ownerOf = Effect.fn(function* (fqn: string, instanceId: string) {
  const stack = yield* Stack;
  return `alchemy:${stack.name}/${stack.stage}/${fqn}/${instanceId}`;
});

/**
 * The App `name`'s view once organismd knows the URLs of the services
 * `servicesIn` picks from it and none is `defining` or `awaitingApproval`,
 * or as it stands after {@link SERVICE_SETTLE_MS}. A service that never
 * serves doesn't fail the deploy.
 */
export const settledView = Effect.fn(function* (
  client: Client.Client,
  name: string,
  servicesIn: (view: Client.AppView | undefined) => AppService[],
) {
  let view = yield* client.getApp(name);
  const unsettled = () =>
    servicesIn(view).some((service) => service.url === undefined || UNSETTLED.has(service.state));
  for (let waited = 0; unsettled() && waited < SERVICE_SETTLE_MS; waited += SERVICE_POLL_MS) {
    yield* Effect.sleep(SERVICE_POLL_MS);
    view = yield* client.getApp(name);
  }
  return view;
});
