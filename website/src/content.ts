import type { Html } from "effect/ui/html";

export const GITHUB = "https://github.com/wyattjoh/organismd";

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

export const Code = <M>(h: Html.H<M>, lines: ReadonlyArray<CodeLine>, label: string) =>
  h.pre.class("code").attrs({ tabindex: "0", role: "region", "aria-label": label }).children(
    h.code(
      lines.map(({ text, kind }, index) =>
        h.span
          .key(`${index}`)
          .class("line", kind)
          .children(
            kind === "old"
              ? [text.match(/^ */)![0], h.del(text.trimStart())]
              : kind === "new"
                ? h.ins(text)
                : text === ""
                  ? " "
                  : text,
          ),
      ),
    ),
  );
