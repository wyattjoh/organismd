import type { Html } from "effect/ui/html";

// The text of organism.svg and organism-small.svg, from vite.config.ts.
declare const __ORGANISM_SVG__: string;
declare const __ORGANISM_SMALL_SVG__: string;

// The artwork is read from public/brand/organism.svg at build time. Replace
// that file and every mascot changes, as long as its ids stay the same.
interface Node {
  readonly tag: string;
  readonly attrs: Record<string, string>;
  readonly children: Array<Node>;
}

const parse = (svg: string): Node => {
  const root: Node = { tag: "root", attrs: {}, children: [] };
  const stack = [root];
  for (const [, close, tag, rest, selfClose] of svg
    .replace(/<!--[\s\S]*?-->|<title>[\s\S]*?<\/title>/g, "")
    .matchAll(/<(\/?)([a-zA-Z]+)([^>]*?)(\/?)>/g)) {
    if (close) {
      stack.pop();
      continue;
    }
    const attrs = Object.fromEntries(
      [...rest!.matchAll(/([\w:-]+)="([^"]*)"/g)].map(([, name, value]) => [name!, value!]),
    );
    const node: Node = { tag: tag!, attrs, children: [] };
    stack.at(-1)!.children.push(node);
    if (!selfClose) stack.push(node);
  }
  return root.children[0]!;
};

const rig = parse(__ORGANISM_SVG__);
const smallRig = parse(__ORGANISM_SMALL_SVG__);

export type Tone = "purple" | "mint" | "white";

export interface MascotOptions {
  /** Unique on the page: it prefixes the artwork's ids, clip paths included. */
  readonly uid: string;
  readonly tone?: Tone;
  /** The simplified artwork, for 32 to 64 px. */
  readonly small?: boolean;
  readonly class?: string;
  /** Closed eye, for a cell that has not woken up yet. */
  readonly asleep?: boolean;
  readonly label?: string;
}

// Spreads the blinks out, and leaves every eye open for the first moments.
const delayOf = (uid: string): string => {
  const sum = [...uid].reduce((total, char) => (total * 31 + char.charCodeAt(0)) % 2800, 7);
  return `-${sum}ms`;
};

export const Mascot = <M>(h: Html.H<M>, options: MascotOptions) => {
  const artwork = options.small ? smallRig : rig;
  // Size, colours and the accessible name come from the page, not the file.
  const { xmlns: _1, style: _2, width: _3, height: _4, role: _5, ...rootAttrs } = artwork.attrs;
  const tags = h as unknown as Record<string, any>;
  const draw = (node: Node): never => {
    const attrs = Object.fromEntries(
      Object.entries(node.attrs).map(([name, value]) => [
        name,
        name === "id"
          ? `${options.uid}-${value}`
          : value.replace(/url\(#([^)]+)\)/g, `url(#${options.uid}-$1)`),
      ]),
    );
    const part = node.attrs.id === undefined ? {} : { "data-part": node.attrs.id };
    return tags[node.tag].attrs({ ...attrs, ...part }).children(...node.children.map(draw)) as never;
  };
  return h.svg
    .class(
      "mascot",
      `tone-${options.tone ?? "purple"}`,
      options.asleep && "asleep",
      options.class,
    )
    .style({ "--blink-delay": delayOf(options.uid) })
    .attrs({
      ...rootAttrs,
      "data-follow": "",
      ...(options.label === undefined
        ? { "aria-hidden": "true" }
        : { role: "img", "aria-label": options.label }),
    } as Record<string, string>)
    .children(...artwork.children.map(draw));
};
