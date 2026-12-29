// What the site serves to agents, built from the docs and the repository's own
// skills: llms.txt, llms-full.txt, each docs page as .md, and /.well-known/agent-skills/.
import { createHash } from "node:crypto";
import { readdirSync, readFileSync } from "node:fs";
import { gzipSync } from "node:zlib";
import type { Plugin } from "vite";
import { docPath, groups, pages } from "./src/docs-nav.ts";

const SITE = "https://organismd.dev";
const REPO = "https://github.com/wyattjoh/organismd";
const SKILLS = new URL("../skills/", import.meta.url);
const WELL_KNOWN = ".well-known/agent-skills";

/** The docs' Markdown under each page's own address, plus `.md`. */
const markdownPath = (slug: string) => `${docPath(slug).slice(1)}.md`;

const docsMarkdown = pages.map(
  ({ slug }) =>
    [
      slug,
      readFileSync(new URL(`./docs/${slug}.md`, import.meta.url), "utf8")
        // A diagram becomes its description, and links go to the Markdown pages.
        .replace(/^::Diagram\{.*text="([^"]*)".*\}$/gm, "> Diagram: $1")
        .replace(/\]\(\/docs\/([\w-]+)/g, (_, to: string) => `](/${markdownPath(to)}`),
    ] as const,
);
/** A ustar archive with fixed owners and times, so equal files give equal bytes. */
const tar = (files: ReadonlyArray<readonly [path: string, body: Buffer]>): Buffer => {
  const parts = files.flatMap(([path, body]) => {
    if (Buffer.byteLength(path) > 100) throw new Error(`${path}: too long for the skill archive`);
    // Fields end in the zero bytes the header starts out filled with.
    const header = Buffer.alloc(512);
    header.write(path, 0);
    header.write("0000644", 100);
    header.write("0000000", 108);
    header.write("0000000", 116);
    header.write(body.length.toString(8).padStart(11, "0"), 124);
    header.write("00000000000", 136);
    header.write("        ", 148);
    header.write("0", 156);
    header.write("ustar", 257);
    header.write("00", 263);
    const sum = header.reduce((total, byte) => total + byte, 0);
    header.write(sum.toString(8).padStart(6, "0"), 148);
    header[154] = 0;
    return [header, body, Buffer.alloc((512 - (body.length % 512)) % 512)];
  });
  return Buffer.concat([...parts, Buffer.alloc(1024)]);
};

const skills = () =>
  readdirSync(SKILLS, { withFileTypes: true })
    .filter((entry) => entry.isDirectory())
    .map(({ name }) => {
      const dir = new URL(`${name}/`, SKILLS);
      const files = readdirSync(dir, { recursive: true, encoding: "utf8", withFileTypes: true })
        .filter((entry) => entry.isFile() && !entry.name.startsWith("."))
        .map((entry) => `${entry.parentPath}/${entry.name}`.replace(/\/+/g, "/").slice(dir.pathname.length))
        .sort()
        .map((path) => [path, readFileSync(new URL(path, dir))] as const);
      const body = files.find(([path]) => path === "SKILL.md")?.[1].toString("utf8");
      const description = body?.match(/^description: (.+)$/m)?.[1];
      if (body === undefined || description === undefined) {
        throw new Error(`skills/${name}/SKILL.md needs a one-line description`);
      }
      return { name, description, files, body };
    });

/** Every generated file, by its path on the site. */
const agentFiles = (): ReadonlyArray<readonly [path: string, body: string | Buffer]> => {
  const all = skills();
  const archives = all.map(({ name, files }) => [`${WELL_KNOWN}/${name}.tar.gz`, gzipSync(tar(files))] as const);
  const index = {
    $schema: "https://schemas.agentskills.io/discovery/0.2.0/schema.json",
    skills: all.map(({ name, description }, at) => ({
      name,
      type: "archive",
      description,
      url: `/${archives[at]![0]}`,
      digest: `sha256:${createHash("sha256").update(archives[at]![1]).digest("hex")}`,
    })),
  };
  const summary = `# Organism

> Organism runs many Cloudflare Workers apps side by side on one host you own. It is a daemon (organismd), a CLI (organismctl) and an Alchemy provider (@wyattjoh/organism-alchemy).

It supports Workers, Durable Objects, KV, D1, R2, Queues, Cron Triggers, static assets and service bindings. Containers are not supported yet. A stack written for Cloudflare moves over by swapping its Alchemy providers and state.`;
  const llms = `${summary}

## Docs

- [Everything in one file](${SITE}/llms-full.txt): the docs and the skills' main files

${groups.map(({ title, pages }) => `### ${title}

${pages.map(({ slug, label, about }) => `- [${label}](${SITE}/${markdownPath(slug)}): ${about}`).join("\n")}`).join("\n\n")}

## Skills

Install them all with \`bunx skills add ${SITE}\`.

${all.map(({ name, description }) => `- [${name}](${SITE}/${WELL_KNOWN}/${name}/SKILL.md): ${description}`).join("\n")}

## Source

- [Repository](${REPO}): the daemon, the CLI and the provider
`;
  return [
    ["llms.txt", llms],
    ["llms-full.txt", `${[summary, ...docsMarkdown.map(([, body]) => body.trim()), ...all.map(({ body }) => body.replace(/^---\n[\s\S]*?\n---\n/, "").trim())].join("\n\n---\n\n")}\n`],
    ...docsMarkdown.map(([slug, body]) => [markdownPath(slug), body] as const),
    [`${WELL_KNOWN}/index.json`, `${JSON.stringify(index, null, 2)}\n`],
    ...archives,
    // The same files unpacked, so an agent can read one without the archive.
    ...all.flatMap(({ name, files }) => files.map(([path, body]) => [`${WELL_KNOWN}/${name}/${path}`, body] as const)),
  ];
};

export const agents = (): Plugin => ({
  name: "organism-agents",
  generateBundle() {
    if (this.environment.name !== "client") return;
    for (const [fileName, source] of agentFiles()) this.emitFile({ type: "asset", fileName, source });
  },
});
