import type { Html } from "effect/ui/html";
import { Code, plain, rich } from "./content.ts";
import { docs, docsLead, docsTitle } from "./docs-content.ts";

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
                  h.div.key(name).children(h.dt(h.code(name)), h.dd(rich(h, about))),
                ),
              )
            : h.div.class("docs-blocks").children(
                blocks === undefined
                  ? prose
                  : blocks.map(({ label, lang, code }) =>
                      h.div.key(label).children(Code(h, plain(code), label, lang)),
                    ),
              ),
        );
    }),
  );
