import type { Html } from "effect/ui/html";
import { Code, plain } from "./content.ts";
import { docs, docsLead, docsTitle } from "./docs-content.ts";

/** Text with its backticked parts as code. */
const rich = <M>(h: Html.H<M>, text: string) =>
  text.split("`").map((part, index) => (index % 2 === 1 ? h.code(part) : part));

/** How to deploy with the npm package. */
export const Docs = <M>(h: Html.H<M>) =>
  h.main.class("docs").children(
    h.section.class("docs-intro").children(
      h.h1(docsTitle),
      h.p.class("lead").children(rich(h, docsLead)),
    ),
    docs.map(({ title, text, blocks, options }) => {
      const prose = text.map((each, index) => h.p.key(`${index}`).children(rich(h, each)));
      const aside = blocks !== undefined || options !== undefined;
      return h.section
        .class("split")
        .key(title)
        .children(
          h.div(h.h2(title), aside && prose),
          options !== undefined
            ? h.dl.class("docs-options").children(
                options.map(([name, about]) =>
                  h.div.key(name).children(h.dt(h.code(name)), h.dd(about)),
                ),
              )
            : h.div.class("docs-blocks").children(
                blocks === undefined
                  ? prose
                  : blocks.map(({ label, code }) => h.div.key(label).children(Code(h, plain(code), label))),
              ),
        );
    }),
  );
