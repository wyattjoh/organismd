// The Tailscale Services of an App's Workers as organismd reports them, or for
// the primary Worker of an App with a machine of its own, that machine: each
// Worker's own, which its App's Commits set, read from the App's view after
// a Commit, and the notice a deploy prints for one that doesn't serve.
import * as Effect from "effect/Effect";
import type * as Client from "./client.ts";

/**
 * One of an App's Tailscale Services, a Worker's own, as organismd reports
 * it.
 */
export type AppService = {
  /**
   * `svc:<script>`, the Worker's own script name, or `<script>` when the
   * App's own machine serves it.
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
 * The Tailscale Service a Worker's view reports, or `undefined` while it has
 * none or organismd hasn't given it a state.
 *
 * @param view - The `service` of one Worker in an App's view.
 * @returns The Service, with absent fields as `undefined`.
 */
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
  if (service.state === "error" && !service.service.startsWith("svc:")) {
    return `Organism: Worker ${id}'s Tailscale machine ${service.service} is in error${why}; the Worker is deployed, and organismd keeps retrying the machine`;
  }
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
