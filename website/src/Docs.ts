// The docs: a sidebar of pages, the page's Markdown, and its own contents.
import { Array, Effect, Option, Schema } from "effect";
import { Command, Component, UiSchema } from "effect/ui";
import { Html, Markdown } from "effect/ui/html";
import { Code, plain, sites } from "./content.ts";
import { Diagram } from "./diagrams.ts";
import { type DocPage, docPath, first, groups, pages } from "./docs-nav.ts";
import { asLang } from "./highlight.ts";

const files = import.meta.glob<Markdown.DocumentEncoded>("../docs/*.md", { eager: true, import: "default" });

/** Links the first mention of each project in running text; headings and code stay as they are. */
const linkSites = (blocks: ReadonlyArray<Markdown.Block>, linked = new Set<string>()): ReadonlyArray<Markdown.Block> => {
  const inline = (content: ReadonlyArray<Markdown.Inline>): ReadonlyArray<Markdown.Inline> =>
    content.flatMap((node): ReadonlyArray<Markdown.Inline> => {
      if (node._tag === "Strong" || node._tag === "Emphasis") return [{ ...node, content: inline(node.content) }];
      if (node._tag === "Link") linked.add(words(node.content));
      if (node._tag !== "Text") return [node];
      return node.value.split(/\b(Alchemy|Tailscale|workerd)\b/).flatMap((value): ReadonlyArray<Markdown.Inline> => {
        if (value === "") return [];
        const url = sites[value];
        if (url === undefined || linked.has(value)) return [{ _tag: "Text", value }];
        linked.add(value);
        return [{ _tag: "Link", url, title: Option.none(), content: [{ _tag: "Text", value }] }];
      });
    });
  return blocks.map((block): Markdown.Block => {
    if (block._tag === "Paragraph") return { ...block, content: inline(block.content) };
    if (block._tag === "Blockquote") return { ...block, blocks: linkSites(block.blocks, linked) };
    if (block._tag === "List")
      return {
        ...block,
        items: Array.map(block.items, (item) => ({ ...item, blocks: linkSites(item.blocks, linked) })),
      };
    return block;
  });
};

const documents = new Map<string, Markdown.Document>();
const read = (slug: string): Markdown.Document => {
  const known = documents.get(slug);
  if (known !== undefined) return known;
  const file = files[`../docs/${slug}.md`];
  if (file === undefined) throw new Error(`website/docs/${slug}.md is missing`);
  const document = { blocks: linkSites(Markdown.decodeDocument(file).blocks) };
  documents.set(slug, document);
  return document;
};

const words = (content: ReadonlyArray<Markdown.Inline>): string =>
  content
    .map((each) => ("value" in each ? each.value : "content" in each ? words(each.content) : ""))
    .join("");

/** A heading's address on its page, as GitHub writes it, but never the root element's own id. */
const anchor = (heading: Markdown.Heading) =>
  words(heading.content)
    .toLowerCase()
    .replace(/[^\p{L}\p{N}\s_-]/gu, "")
    .trim()
    .replace(/\s/g, "-")
    .replace(/^app$/, "app-commands");

const Pages = <M>(h: Html.H<M>, current: DocPage) =>
  groups.map(({ title, pages }) =>
    h.div.class("docs-group").key(title).children(
      h.p(title),
      h.ul(
        pages.map(({ slug, label }) =>
          h.li.key(slug).children(
            h.a
              .attrs({ href: docPath(slug), "aria-current": slug === current.slug ? "page" : undefined })
              .children(label),
          ),
        ),
      ),
    ),
  );

const Step = <M>(h: Html.H<M>, to: DocPage | undefined, name: string) =>
  to === undefined
    ? h.span
    : h.a.class("docs-step").attr("href", docPath(to.slug)).children(h.span(name), to.label);

const Copy = Command.make("Copy", { args: { text: Schema.String } }, ({ text }) =>
  Effect.tryPromise(() => navigator.clipboard.writeText(text)).pipe(Effect.ignore, Effect.as(Component.noop)),
);

const Message = UiSchema.TaggedEnum({ ClickedCopy: { at: Schema.Number, text: Schema.String } });

export const Docs = Html.component({
  name: "Docs",
  props: Schema.Struct({ slug: Schema.String }),
  // The code block copied last, by its place on the page.
  model: Schema.Struct({ copied: Schema.Number }),
  message: Message,
}).make({
  init: () => ({ copied: -1 }),
  update: {
    ClickedCopy: ($, { at, text }) => $.evolve({ copied: at }).run(Copy.make({ text })),
  },
  view: (h, { copied }) => {
  const page = pages.find(({ slug }) => slug === h.props.slug) ?? first;
  const document = read(page.slug);
  const sections = document.blocks.filter(
    (block): block is Markdown.Heading => block._tag === "Heading" && block.level === 2,
  );
  const at = pages.indexOf(page);
  return h.div.class("docs").key(page.slug).children(
    h.nav.class("docs-side").attr("aria-label", "Docs").children(Pages(h, page)),
    h.details.class("docs-menu").children(
      h.summary(h.span("Docs"), page.label),
      h.nav.attr("aria-label", "Docs menu").children(Pages(h, page)),
    ),
    h.main.class("docs-page").children(
      h.article(
        Markdown.viewBlocks(h, document, {
          islands: { Diagram },
          views: {
            Heading: (h, heading, content) => {
              const id = anchor(heading);
              const tag = h[`h${heading.level}`] as typeof h.h2;
              return heading.level === 1
                ? tag.children(words(heading.content))
                : tag.attr("id", id).children(h.a.class("anchor").attr("href", `#${id}`).children(content));
            },
            // Short code stays on one line; longer code may wrap.
            InlineCode: (h, { value }) => h.code.class(value.length <= 28 && "short").children(value),
            CodeBlock: (h, { language, value }, at) => {
              const text = value.replace(/\n$/, "");
              return h.div.class("copyable").children(
                Code(
                  h,
                  plain(text),
                  Option.getOrElse(language, () => "Example"),
                  asLang(Option.getOrUndefined(language)),
                ),
                h.button
                  .class("copy")
                  .attrs({ type: "button", "aria-live": "polite" })
                  .on("click", Message.ClickedCopy({ at, text }))
                  .children(copied === at ? "Copied" : "Copy"),
              );
            },
            Table: (h, _table, head, body) =>
              h.div.class("table").attrs({ tabindex: "0", role: "region", "aria-label": "Table" }).children(
                h.table(h.thead(head), h.tbody(body)),
              ),
          },
        }),
      ),
      h.p.class("docs-more").children(
        "Limits, edge cases and rare errors are in ",
        h.a.attr("href", `${docPath(page.slug)}.md`).children("this page's Markdown version"),
        ", which is also the one for coding agents.",
      ),
      h.nav.class("docs-steps").attr("aria-label", "Next and previous page").children(
        Step(h, pages[at - 1], "Previous"),
        Step(h, pages[at + 1], "Next"),
      ),
    ),
    h.nav.class("docs-toc").attr("aria-label", "On this page").children(
      sections.length > 1 && [
        h.p.key("title").children("On this page"),
        h.ul.key("list").children(
          sections.map((section) => {
            const id = anchor(section);
            return h.li.key(id).children(h.a.attr("href", `#${id}`).children(words(section.content)));
          }),
        ),
      ],
    ),
  );
  },
});
