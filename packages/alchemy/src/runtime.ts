// ADR 0018 console tagging, bundled into the Worker.

/**
 * The prefix of every var organism adds to a Worker.
 */
export const RESERVED_PREFIX = "__ORGANISM_";

/**
 * The workerd console methods the tag covers.
 */
const CONSOLE_METHODS = ["debug", "error", "info", "log", "warn"] as const;

/**
 * The tag starting each line a Worker's `console` prints: `[organism:` and
 * the Worker's script name (organismd's script-name rules: 1 to 63 bytes of
 * `[a-z0-9-]`, starting and ending with a letter or digit), then `] `. organismd
 * puts `ERROR ` or `WARN ` ahead of it for `console.error` and
 * `console.warn`, so a line's message is `[ERROR |WARN ]<tag><text>`.
 *
 * @param script - The Worker's script name.
 * @returns The tag, its trailing space included.
 */
export const consoleTag = (script: string) => `[organism:${script}] `;

/**
 * One console argument as workerd's console prints it: a string as it is, an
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
 * Worker printed it. The arguments are formatted as workerd would, and each
 * line of the message (split on `\n` or `\r\n`) goes to the original method
 * as a call of its own, so every journal line carries both workerd's level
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
