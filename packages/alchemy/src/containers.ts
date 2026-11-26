// Containers (celld's experimental support): a stock `Cloudflare.Container`
// bound to a Worker's Durable Object class becomes one entry of the Worker's
// celld `containers` list. organismd can't build an image or reach
// Cloudflare's registry, so only an image the host's engine pulls from a
// registry deploys; the rules here mirror organismd's own
// (`src/artifact/containers.rs`, `src/supervisor/containers.rs`).
import type * as Cloudflare from "@alchemy.run/cloudflare";
import { isResolved } from "alchemy/Diff";
import { isIgnoredSet, isSet, UNRESOLVED } from "./bindings.ts";
import type { Artifact } from "./client.ts";

/**
 * The resource type of Alchemy's `Cloudflare.Container` (its
 * ContainerApplication).
 */
export const CONTAINER_TYPE = "Cloudflare.Container";

/**
 * The props of a `Cloudflare.Container`, across its image sources.
 */
export type ContainerProps = Cloudflare.AnyContainerApplicationProps;

/**
 * One class's container in celld's `containers` shape, without the class.
 */
export type ContainerSettings = {
  image: string;
  instance_type: string;
  max_instances: number;
};

/**
 * What a Node needs on top of its largest container: celld's own memory.
 */
export const NODE_HEADROOM_MB = 256;

/**
 * The memory cap, in MiB, of each instance type celld knows.
 */
const INSTANCE_MEMORY_MB: ReadonlyMap<string, number> = new Map([
  ["lite", 256],
  ["dev", 256],
  ["basic", 1024],
  ["standard-1", 4 * 1024],
  ["standard", 4 * 1024],
  ["standard-2", 6 * 1024],
  ["standard-3", 8 * 1024],
  ["standard-4", 12 * 1024],
]);

/**
 * Alchemy's defaults for a container that sets no instance type or cap,
 * which the Organism keeps so a stack behaves as it does on Cloudflare.
 */
const DEFAULT_INSTANCE_TYPE = "lite";
export const DEFAULT_MAX_INSTANCES = 20;

/**
 * The memory, in MB, a Node needs to run a container of `instanceType`, or
 * `undefined` for a type celld doesn't know.
 */
export const neededMemoryMb = (instanceType: string | undefined) => {
  const memory = INSTANCE_MEMORY_MB.get(instanceType ?? DEFAULT_INSTANCE_TYPE);
  return memory === undefined ? undefined : memory + NODE_HEADROOM_MB;
};

/**
 * Props that tune Cloudflare's container control plane (placement,
 * scheduling, rollout, logs), which have no effect on an Organism; a plan
 * warns about them.
 */
const CLOUDFLARE_ONLY_PROPS = [
  "schedulingPolicy",
  "observability",
  "constraints",
  "affinities",
  "rollout",
] as const;

/**
 * Props a container may set: those celld honors, Alchemy's own, and the
 * Cloudflare-only ones it ignores.
 */
const IGNORED_PROPS = new Set<string>([
  // Alchemy's marker for a declaration without an Effect implementation.
  "isExternal",
  "name",
  "className",
  "maxInstances",
  "instanceType",
  "image",
  ...CLOUDFLARE_ONLY_PROPS,
]);

/**
 * The props of a container that only tune Cloudflare's control plane and
 * that it sets, for a plan warning.
 *
 * @param props - The `Cloudflare.Container`'s props.
 */
export const cloudflareOnlyProps = (props: ContainerProps): string[] =>
  CLOUDFLARE_ONLY_PROPS.filter((key) => isIgnoredSet(props[key as keyof ContainerProps]));

/**
 * Where the Organism's host pulls an image from is the image itself; these
 * say how Cloudflare would build or run one, which celld can't honor.
 */
const BUILD_PROPS = ["main", "context", "dockerfile"] as const;

/**
 * The message for a container whose image the host can't pull.
 */
const PULLABLE =
  "the Organism needs an image its host can pull: push it to a registry the organismd host can reach and set `image` to that reference";

/**
 * The celld config organismd writes beside the module.
 */
export const CONFIG_FILE = "wrangler.json";

/**
 * The directory organismd writes a Worker's static assets into.
 */
const ASSETS_DIRECTORY = "assets";

/**
 * The files organismd materializes for an Artifact, as its Commit writes
 * them into the project `celld deploy` runs in: the module, each wasm file,
 * `wrangler.json`, and each asset under `assets/`. celld takes an image
 * naming one of them for a Dockerfile.
 *
 * @param artifact - The Worker's Artifact.
 * @returns The project-relative paths.
 */
export const materializedFiles = (artifact: Artifact): string[] => [
  ...(artifact.module === undefined ? [] : [artifact.module.name]),
  ...artifact.wasm.map((wasm) => wasm.name),
  CONFIG_FILE,
  ...(artifact.assets ?? []).map((asset) => assetFile(asset.path)),
];

/**
 * Where organismd materializes the asset served at `path`.
 */
export const assetFile = (path: string) => `${ASSETS_DIRECTORY}/${path.replace(/^\/+/, "")}`;

/**
 * The registry host an image names, lowercased and without its port, or
 * `undefined` when its first component isn't a registry (Docker Hub).
 */
const registryHost = (image: string) => {
  const components = image.split("@")[0]!.split("/");
  const first = components[0]!;
  if (
    components.length < 2 ||
    !(first.includes(".") || first.includes(":") || first === "localhost")
  ) {
    return undefined;
  }
  return first.split(":")[0]!.toLowerCase();
};

/**
 * Why the host's engine can't pull `image`, or `undefined` when it can: a
 * path, anything naming a Dockerfile, or one of the `files` organismd
 * materializes (see {@link materializedFiles}); an image in Cloudflare's
 * registry; or anything that isn't a registry reference.
 */
export const imageRefusal = (image: string, files: readonly string[] = []): string | undefined => {
  if (/^[./~]/.test(image) || image.toLowerCase().includes("dockerfile") || files.includes(image)) {
    return `image ${JSON.stringify(image)} is a Dockerfile or a file path; ${PULLABLE}`;
  }
  if (registryHost(image) === "registry.cloudflare.com") {
    return `image ${JSON.stringify(image)} is in Cloudflare's registry; ${PULLABLE}`;
  }
  return isReference(image)
    ? undefined
    : `image ${JSON.stringify(image)} is not a registry image reference, such as docker.io/library/nginx:1.27 or ghcr.io/owner/app@sha256:…`;
};

/**
 * `[registry/]path[:tag][@digest]`, as the distribution reference grammar
 * spells it and organismd checks it.
 */
const isReference = (image: string) => {
  const at = image.indexOf("@");
  const [named, digest] =
    at === -1 ? [image, undefined] : [image.slice(0, at), image.slice(at + 1)];
  if (digest !== undefined && !/^[A-Za-z0-9+._-]+:[0-9A-Fa-f]{32,}$/.test(digest)) {
    return false;
  }
  // A tag's `:` comes after the last `/`; one before it is a port.
  const colon = named.lastIndexOf(":");
  const tagged = colon !== -1 && !named.slice(colon + 1).includes("/");
  const name = tagged ? named.slice(0, colon) : named;
  const tag = tagged ? named.slice(colon + 1) : undefined;
  if (tag !== undefined && !/^\w[\w.-]{0,127}$/.test(tag)) {
    return false;
  }
  if (name.length === 0 || name.length > 255) {
    return false;
  }
  const components = name.split("/");
  const first = components[0]!;
  const isDomain =
    components.length > 1 && (first.includes(".") || first.includes(":") || first === "localhost");
  if (
    isDomain &&
    !/^[A-Za-z0-9](?:[A-Za-z0-9-]*[A-Za-z0-9])?(?:\.[A-Za-z0-9](?:[A-Za-z0-9-]*[A-Za-z0-9])?)*(?::\d{1,5})?$/.test(
      first,
    )
  ) {
    return false;
  }
  return (isDomain ? components.slice(1) : components).every((component) =>
    /^[a-z0-9]+(?:(?:[._]|__|-+)[a-z0-9]+)*$/.test(component),
  );
};

/**
 * Why an Organism can't run a container with these props, or `undefined`
 * when it can. A value that is {@link UNRESOLVED} is skipped.
 *
 * @param props - The `Cloudflare.Container`'s props.
 * @returns The first refusal.
 */
export const containerRefusal = (props: ContainerProps): string | undefined => {
  const build = BUILD_PROPS.find((key) => isSet(props[key]));
  if (build === "main") {
    return `\`main\` builds an image from an Effect program; ${PULLABLE}`;
  }
  if (build !== undefined) {
    return `\`${build}\` builds the image from a Dockerfile; ${PULLABLE}`;
  }
  const image = props.image as unknown;
  if (image === undefined) {
    return `\`image\` is not set; ${PULLABLE}`;
  }
  if (image !== UNRESOLVED) {
    if (typeof image !== "string") {
      return "`image` is not a string (an Effect prop reaches the provider unevaluated)";
    }
    const refusal = imageRefusal(image);
    if (refusal !== undefined) {
      return refusal;
    }
  }
  const instanceType = props.instanceType as unknown;
  if (
    instanceType !== UNRESOLVED &&
    instanceType !== undefined &&
    (typeof instanceType !== "string" || neededMemoryMb(instanceType) === undefined)
  ) {
    return `instance type ${JSON.stringify(instanceType)} is not one celld knows; use lite, basic, standard-1, standard-2, standard-3 or standard-4`;
  }
  const maxInstances = props.maxInstances as unknown;
  if (
    maxInstances !== UNRESOLVED &&
    maxInstances !== undefined &&
    !(Number.isSafeInteger(maxInstances) && (maxInstances as number) >= 0)
  ) {
    return `\`maxInstances\` must be a non-negative integer of at most ${Number.MAX_SAFE_INTEGER}`;
  }
  const unsupported = Object.keys(props).find(
    (key) =>
      !IGNORED_PROPS.has(key) &&
      isSet(props[key as keyof ContainerProps]) &&
      !(key === "instances" && props.instances === 0),
  );
  if (unsupported !== undefined) {
    return `\`${unsupported}\` is not supported by an Organism; celld runs a container from its image, instance type and instance cap, and the Durable Object's \`start()\` sets its entrypoint and env`;
  }
  return undefined;
};

/**
 * The settings a container's precreate can already give: its image, instance
 * type and cap, each resolved and valid, whatever its other props wait on.
 * `undefined` while any of the three waits on another resource or is refused.
 *
 * @param props - The `Cloudflare.Container`'s props, possibly unresolved.
 * @returns The settings, or `undefined` while they aren't known.
 */
export const provisionalSettings = (props: ContainerProps): ContainerSettings | undefined => {
  const known: ContainerProps = {
    image: props.image,
    instanceType: props.instanceType,
    maxInstances: props.maxInstances,
  };
  return isResolved(known) && containerRefusal(known) === undefined
    ? containerSettings(known)
    : undefined;
};

/**
 * The celld settings of a container with these (checked, resolved) props.
 */
export const containerSettings = (props: ContainerProps): ContainerSettings => ({
  image: props.image as string,
  instance_type: props.instanceType ?? DEFAULT_INSTANCE_TYPE,
  max_instances: props.maxInstances ?? DEFAULT_MAX_INSTANCES,
});

/**
 * The container's settings as its `hash.image` attribute carries them to
 * the Worker hosting its class. Alchemy's binding layers hand a Worker only
 * that value of a bound Container, and stock Alchemy uses it to notice an
 * image changing, which this does too.
 */
export const encodeSettings = (settings: ContainerSettings) =>
  JSON.stringify({
    image: settings.image,
    instance_type: settings.instance_type,
    max_instances: settings.max_instances,
  });

/**
 * The settings a container's `hash.image` carries, or `undefined` when it
 * carries none, such as from a provider other than the Organism's.
 */
export const decodeSettings = (hash: unknown): ContainerSettings | undefined => {
  if (typeof hash !== "string") {
    return undefined;
  }
  try {
    const value = JSON.parse(hash) as Partial<ContainerSettings>;
    return typeof value?.image === "string" &&
      typeof value.instance_type === "string" &&
      typeof value.max_instances === "number"
      ? (value as ContainerSettings)
      : undefined;
  } catch {
    return undefined;
  }
};
