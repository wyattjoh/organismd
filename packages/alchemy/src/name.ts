// Script names: an App's name doubles as its Prefix and its primary Worker's
// script name, so it follows organismd's script-name rules.
import { createPhysicalName } from "alchemy/PhysicalName";
import * as Effect from "effect/Effect";

/**
 * organismd's script-name length limit.
 */
export const MAX_SCRIPT_NAME = 63;

/**
 * Whether `name` follows organismd's script-name rules: 1 to 63 bytes of
 * `[a-z0-9-]`, starting and ending with a letter or digit.
 *
 * @param name - The candidate name.
 * @returns `true` when organismd accepts it.
 */
export const isScriptName = (name: string): boolean =>
  name.length <= MAX_SCRIPT_NAME && /^[a-z0-9](?:[a-z0-9-]*[a-z0-9])?$/.test(name);

/**
 * Normalizes a generated name to organismd's script-name rules: lowercase, every
 * other character a dash, runs of dashes collapsed, and no dash at either end.
 *
 * @param name - A name such as Alchemy's physical name.
 * @returns The normalized name, which may be empty if nothing survives.
 */
export const normalizeScriptName = (name: string): string =>
  name
    .toLowerCase()
    .replace(/[^a-z0-9-]/g, "-")
    .replace(/-+/g, "-")
    .replace(/^-+|-+$/g, "");

/**
 * The default name for a resource: Alchemy's full physical name (stack,
 * logical ID, stage, and instance ID), normalized to organismd's script-name
 * rules. Because it includes the instance ID, a Replacement always gets a
 * fresh name (ADR 0007).
 *
 * @param id - The resource's logical ID.
 * @param instanceId - The resource's instance ID.
 * @returns An Effect producing the script name.
 */
export const defaultScriptName = (id: string, instanceId: string) =>
  createPhysicalName({
    id,
    instanceId,
    lowercase: true,
    maxLength: MAX_SCRIPT_NAME,
  }).pipe(Effect.map(normalizeScriptName));
