// The tailnet destinations an App may call, which a Worker's
// `organism.outbound` declares and its App's Commit carries.
import { isPlainData } from "alchemy/Util/data";
import { UNRESOLVED } from "./bindings.ts";
import type * as Client from "./client.ts";

/**
 * A destination on the tailnet: another Worker, or a machine.
 */
export type OutboundDestination =
  | {
      /**
       * The Worker, by its `workerName` output (`reports.workerName`) or its
       * name, the label of its tailnet address. It is called on 443 with
       * `fetch` or a WebSocket, never with `connect()`.
       */
      worker: string;
    }
  | {
      /**
       * The machine, by its name on the tailnet.
       */
      machine: string;
      /**
       * The TCP ports it is called on.
       */
      ports: number[];
    };

/**
 * A name as organismd checks it: one DNS label, in lowercase.
 */
const NAME = /^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$/;

const MAX_DESTINATIONS = 128;
const MAX_PORTS = 128;

const isPort = (port: unknown) =>
  port === UNRESOLVED || (Number.isInteger(port) && Number(port) >= 1 && Number(port) <= 65535);

const destinationRefusal = (destination: unknown): string | undefined => {
  if (destination === UNRESOLVED) {
    return undefined;
  }
  if (!isPlainData(destination) || Array.isArray(destination)) {
    return "must be `{ worker }` or `{ machine, ports }`";
  }
  const { worker, machine, ports, ...others } = destination as Record<string, unknown>;
  const [unknown] = Object.keys(others);
  if (unknown !== undefined) {
    return `\`${unknown}\` is not a field; use \`{ worker }\` or \`{ machine, ports }\``;
  }
  if ((worker === undefined) === (machine === undefined)) {
    return "must name either a `worker` or a `machine`";
  }
  const name = worker ?? machine;
  if (name !== UNRESOLVED && (typeof name !== "string" || !NAME.test(name))) {
    return `${JSON.stringify(name)} is not a name; give a Worker's \`workerName\` or a machine's name on the tailnet, without \`svc:\` or the tailnet's own name`;
  }
  if (worker !== undefined) {
    return ports === undefined ? undefined : "a `worker` is called on 443; leave out `ports`";
  }
  if (ports === UNRESOLVED) {
    return undefined;
  }
  if (!Array.isArray(ports) || ports.length === 0 || !ports.every(isPort)) {
    return "a `machine` needs at least one TCP port in `ports`, from 1 to 65535";
  }
  return new Set(ports).size > MAX_PORTS
    ? `a \`machine\` lists at most ${MAX_PORTS} ports`
    : undefined;
};

/**
 * Why a plan refuses a Worker's `organism.outbound`, or `undefined` when it
 * doesn't. A value not resolved yet is skipped; organismd checks them all.
 *
 * @param outbound - The declared destinations, resolved as far as a plan allows.
 * @returns The refusal, naming the destination.
 */
export const outboundPropsRefusal = (outbound: unknown): string | undefined => {
  if (outbound === undefined || outbound === UNRESOLVED) {
    return undefined;
  }
  if (!Array.isArray(outbound)) {
    return "`organism.outbound` must be a list of destinations";
  }
  if (outbound.length > MAX_DESTINATIONS) {
    return `\`organism.outbound\` lists at most ${MAX_DESTINATIONS} destinations`;
  }
  for (const [index, destination] of outbound.entries()) {
    const refusal = destinationRefusal(destination);
    if (refusal !== undefined) {
      return `\`organism.outbound[${index}]\`: ${refusal}`;
    }
  }
  return undefined;
};

/**
 * Why the Organism `status` describes can't hold an App to `outbound`, or
 * `undefined` when it can.
 */
export const outboundRefusal = (
  outbound: readonly OutboundDestination[] | undefined,
  status: Pick<Client.Status, "workerdCommitOutbound">,
): string | undefined =>
  outbound === undefined || outbound.length === 0 || status.workerdCommitOutbound === true
    ? undefined
    : "`organism.outbound` needs an Organism with `tailscale.appMachines` and the Landlock sandbox on, whose organismd reports `workerdCommitOutbound`";
