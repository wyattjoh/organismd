import type { Html } from "effect/ui/html";
import { highlight, type Lang } from "./highlight.ts";

export const GITHUB = "https://github.com/wyattjoh/organismd";

const sites: Readonly<Record<string, string>> = {
  Alchemy: "https://alchemy.run",
  Tailscale: "https://tailscale.com",
  workerd: "https://github.com/cloudflare/workerd",
};

/** Text with its backticked parts as code, and the first mention of each project as a link. */
export const rich = <M>(h: Html.H<M>, text: string) => {
  const linked = new Set<string>();
  return text.split(/(`[^`]*`|\b(?:Alchemy|Tailscale|workerd)\b)/).map((part) => {
    if (part.startsWith("`")) return h.code(part.slice(1, -1));
    const site = sites[part];
    if (site === undefined || linked.has(part)) return part;
    linked.add(part);
    return h.a.attr("href", site).children(part);
  });
};

export interface CodeLine {
  readonly text: string;
  readonly kind?: "old" | "new";
}

const line = (text: string, kind?: CodeLine["kind"]): CodeLine =>
  kind === undefined ? { text } : { text, kind };

/** The whole move, as a diff of alchemy.run.ts. */
export const swap: ReadonlyArray<CodeLine> = [
  line('import * as Cloudflare from "@alchemy.run/cloudflare";'),
  line('import * as Organism from "@wyattjoh/organism-alchemy";', "new"),
  line(""),
  line("export default Alchemy.Stack("),
  line('  "Shop",'),
  line("  {"),
  line("    providers: Cloudflare.providers(),", "old"),
  line("    state: Cloudflare.state(),", "old"),
  line("    providers: Organism.providers(),", "new"),
  line("    state: Organism.state(),", "new"),
  line("  },"),
  line("  Effect.gen(function* () {"),
  line('    const shop = yield* Cloudflare.Worker("Shop", {'),
  line('      main: "./shop.ts",'),
  line("    });"),
  line("    return { url: shop.url };"),
  line("  }),"),
  line(");"),
];

/** Plain code, one CodeLine per line. */
export const plain = (text: string): ReadonlyArray<CodeLine> =>
  text.split("\n").map((each) => line(each));

const Tokens = <M>(h: Html.H<M>, text: string, lang: Lang) =>
  highlight(text, lang).map(([part, kind]) =>
    kind === undefined ? part : h.span.class(`t-${kind}`).children(part),
  );

export const Code = <M>(
  h: Html.H<M>,
  lines: ReadonlyArray<CodeLine>,
  label: string,
  lang: Lang = "ts",
) =>
  h.pre.class("code").attrs({ tabindex: "0", role: "region", "aria-label": label }).children(
    h.code(
      lines.map(({ text, kind }, index) =>
        h.span
          .key(`${index}`)
          .class("line", kind)
          .children(
            text === ""
              ? " "
              : kind === "old"
                ? h.del(Tokens(h, text, lang))
                : kind === "new"
                  ? h.ins(Tokens(h, text, lang))
                  : Tokens(h, text, lang),
          ),
      ),
    ),
  );

/** Code whose old and new lines are marked, under its file name and a count of each. */
export const Diff = <M>(h: Html.H<M>, lines: ReadonlyArray<CodeLine>, name: string) => {
  const count = (kind: CodeLine["kind"]) => lines.filter((each) => each.kind === kind).length;
  const added = count("new");
  const removed = count("old");
  return h.figure.class("diff").children(
    h.figcaption(
      h.span(name),
      h.span
        .class("counts")
        .attrs({ role: "img", "aria-label": `${added} lines added, ${removed} removed` })
        .children(h.span.class("plus").children(`+${added}`), h.span.class("minus").children(`−${removed}`)),
    ),
    Code(h, lines, `Changes to ${name}`),
  );
};
