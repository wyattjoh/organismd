// Console tagging and scheduled dispatch, bundled into the Worker.
//
// A Worker of an App with more than one Worker that declares crons also
// exports a reserved named entrypoint the App's router fires them through.

/**
 * The prefix of every var organism adds to a Worker.
 */
export const RESERVED_PREFIX = "__ORGANISM_";

/**
 * The console methods celld writes to its journal, the ones the tag covers.
 */
const CONSOLE_METHODS = ["debug", "error", "info", "log", "warn"] as const;

/**
 * The tag starting each line a Worker's `console` prints: `[organism:` and
 * the Worker's script name (celld's script-name rules: 1 to 63 bytes of
 * `[a-z0-9-]`, starting and ending with a letter or digit), then `] `. celld
 * puts `ERROR ` or `WARN ` ahead of it for `console.error` and
 * `console.warn`, so a line's message is `[ERROR |WARN ]<tag><text>`.
 *
 * @param script - The Worker's script name.
 * @returns The tag, its trailing space included.
 */
export const consoleTag = (script: string) => `[organism:${script}] `;

/**
 * One console argument as celld's console prints it: a string as it is, an
 * Error as its stack, anything else as JSON, else as a string.
 */
const formatted = (value: unknown): unknown => {
  if (typeof value === "string") {
    return value;
  }
  if (value instanceof Error) {
    return value.stack || `${value.name}: ${value.message}`;
  }
  try {
    return JSON.stringify(value);
  } catch {
    return String(value);
  }
};

/**
 * Patches `target`'s `debug`, `error`, `info`, `log` and `warn` so each line
 * they print starts with {@link consoleTag}, which lets organismd tell which
 * Worker printed it. The arguments are formatted as celld would, and each
 * line of the message (split on `\n` or `\r\n`) goes to the original method
 * as a call of its own, so every journal line carries both celld's level
 * prefix and the tag. Other methods are left as they are.
 *
 * @param target - The console to patch, `globalThis.console` in a Worker.
 * @param script - The Worker's script name.
 */
export const tagConsole = (target: Record<string, unknown>, script: string): void => {
  const tag = consoleTag(script);
  for (const method of CONSOLE_METHODS) {
    const original = target[method];
    if (typeof original !== "function") {
      continue;
    }
    target[method] = (...args: unknown[]) => {
      for (const line of args.map(formatted).join(" ").split(/\r?\n/)) {
        original.call(target, `${tag}${line}`);
      }
    };
  }
};

/**
 * The named entrypoint each cron-declaring Worker of an App with more than
 * one Worker exports, through which the App's router fires its crons. celld
 * fires only the served script's crons, and a service binding's
 * `scheduled()` reaches only its own script, so the router calls this over
 * RPC instead. No Worker may export a name of its own like it.
 */
export const SCHEDULED_ENTRYPOINT = "__OrganismScheduled";

/**
 * One cron occurrence the router asks a Worker to run.
 */
export type ScheduledEvent = { cron: string; scheduledTime: number };

/**
 * How a Worker's `scheduled` handler ended for one occurrence: `error`
 * describes a failure, and `noRetry` says the handler called
 * `controller.noRetry()`. A function can't cross RPC, so the controller's
 * `noRetry` is reported back this way.
 */
export type ScheduledOutcome = { error?: string; noRetry: boolean };

/**
 * The {@link SCHEDULED_ENTRYPOINT} class for a Worker whose default export
 * is `handler` (an object of handlers or a `WorkerEntrypoint` class), built
 * on celld's `WorkerEntrypoint` as `Base`. Its `run` method runs the
 * handler's `scheduled` for one occurrence, with celld's `env` and this
 * call's `ctx`, and reports how it ended rather than throwing.
 *
 * @param Base - celld's `WorkerEntrypoint`.
 * @param handler - The Worker's (possibly wrapped) default export.
 * @returns The entrypoint class.
 */
export const scheduledEntrypoint = (Base: any, handler: any): any =>
  class extends Base {
    async run(event: ScheduledEvent): Promise<ScheduledOutcome> {
      let noRetry = false;
      const controller = {
        cron: event.cron,
        scheduledTime: event.scheduledTime,
        noRetry: () => {
          noRetry = true;
        },
      };
      try {
        if (typeof handler === "function") {
          await new handler(this.ctx, this.env).scheduled(controller);
        } else {
          await handler.scheduled.call(handler, controller, this.env, this.ctx);
        }
        return { noRetry };
      } catch (error) {
        console.error(`scheduled handler for cron ${JSON.stringify(event.cron)} failed:`, error);
        return {
          error: error instanceof Error ? (error.stack ?? error.message) : String(error),
          noRetry,
        };
      }
    }
  };
