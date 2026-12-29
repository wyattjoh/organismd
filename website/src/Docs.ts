// The docs: a sidebar of pages, the page's Markdown, and its own contents.
import type { Html } from "effect/ui/html";
import { Markdown } from "effect/ui/html";
import { Array, Option } from "effect";
import { Code, plain, sites } from "./content.ts";
import { type DocPage, docPath, groups, pages } from "./docs-nav.ts";
import { asLang } from "./highlight.ts";

const files = import.meta.glob<Markdown.DocumentEncoded>("../docs/*.md", { eager: true, import: "default" });

/** Links the first mention of each project in running text; headings and code stay as they are. */
const linkSites = (blocks: ReadonlyArray<Markdown.Block>, linked = new Set<string>()): ReadonlyArray<Markdown.Block> => {
  const inline = (content: ReadonlyArray<Markdown.Inline>): ReadonlyArray<Markdown.Inline> =>
    content.flatMap((node): ReadonlyArray<Markdown.Inline> => {
      if (node._tag === "Strong" || node._tag === "Emphasis") return [{ ...node, content: inline(node.content) }];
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

/** A heading's address on its page, as GitHub writes it. */
const anchor = (heading: Markdown.Heading) =>
  words(heading.content)
    .toLowerCase()
    .replace(/[^\p{L}\p{N}\s_-]/gu, "")
    .trim()
    .replace(/\s/g, "-");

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

export const Docs = <M>(h: Html.H<M>, page: DocPage) => {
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
          views: {
            Heading: (h, heading, content) => {
              const id = anchor(heading);
              const tag = h[`h${heading.level}`] as typeof h.h2;
              return heading.level === 1
                ? tag.children(words(heading.content))
                : tag.attr("id", id).children(h.a.class("anchor").attr("href", `#${id}`).children(content));
            },
            CodeBlock: (h, { language, value }) =>
              Code(
                h,
                plain(value.replace(/\n$/, "")),
                Option.getOrElse(language, () => "Example"),
                asLang(Option.getOrUndefined(language)),
              ),
            Table: (h, _table, head, body) =>
              h.div.class("table").attrs({ tabindex: "0", role: "region", "aria-label": "Table" }).children(
                h.table(h.thead(head), h.tbody(body)),
              ),
          },
        }),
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
};
