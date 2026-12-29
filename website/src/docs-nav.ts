// The docs' pages in reading order. Each is website/docs/<slug>.md.
export interface DocPage {
  readonly slug: string;
  /** The sidebar's name for the page; its own title is the file's first heading. */
  readonly label: string;
  readonly about: string;
}
export interface DocGroup {
  readonly title: string;
  readonly pages: ReadonlyArray<DocPage>;
}

const page = (slug: string, label: string, about: string): DocPage => ({ slug, label, about });

export const groups: ReadonlyArray<DocGroup> = [
  {
    title: "Get started",
    pages: [page("quick-start", "Quick start", "Install the package, write a stack, and deploy it to your own host.")],
  },
];

export const pages: ReadonlyArray<DocPage> = groups.flatMap((group) => group.pages);
/** The page at /docs. */
export const first = pages[0]!;
export const docPath = (slug: string) => (slug === first.slug ? "/docs" : `/docs/${slug}`);
