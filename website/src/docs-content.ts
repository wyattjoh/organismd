// The docs, once: Docs.ts renders them as the page, agents.ts as Markdown.
// Backticks mark code in `text`.
export interface Block {
  readonly label: string;
  readonly lang: "sh" | "ts";
  readonly code: string;
}
export interface DocSection {
  readonly title: string;
  readonly text: ReadonlyArray<string>;
  readonly blocks?: ReadonlyArray<Block>;
  readonly options?: ReadonlyArray<readonly [name: string, text: string]>;
}

export const docsTitle = "Deploy with Alchemy";
export const docsLead =
  "`@wyattjoh/organism-alchemy` deploys an Alchemy stack to your own Organism. You need Bun, and a host already running organismd.";

export const docs: ReadonlyArray<DocSection> = [
  {
    title: "Install",
    text: [
      "This also installs the versions of Alchemy, its Cloudflare package and Effect that it was built with, so you don't pick them yourself.",
      "If your project already has Effect, check `bun why effect`. With two copies, your secrets may be unreadable.",
    ],
    blocks: [
      {
        label: "Install command",
        lang: "sh",
        code: "bun add @wyattjoh/organism-alchemy",
      },
    ],
  },
  {
    title: "Write the stack",
    text: [
      "Resources come from Alchemy's Cloudflare package, as usual. Only `providers` and `state` come from Organism.",
      "The first file is `alchemy.run.ts`, the second `worker.ts`.",
    ],
    blocks: [
      {
        label: "alchemy.run.ts",
        lang: "ts",
        code: `import * as Alchemy from "alchemy";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import * as Organism from "@wyattjoh/organism-alchemy";

export default Alchemy.Stack(
  "Hello",
  {
    providers: Organism.providers(),
    state: Organism.state(),
  },
  Effect.gen(function* () {
    const api = yield* Cloudflare.Worker("Api", {
      main: "./worker.ts",
      compatibility: { date: "2026-09-01" },
      env: {
        CACHE: yield* Cloudflare.KV.Namespace("Cache"),
      },
    });
    return { url: api.url };
  }),
);`,
      },
      {
        label: "worker.ts",
        lang: "ts",
        code: `interface Env {
  CACHE: KVNamespace;
}

export default {
  async fetch(_request: Request, env: Env) {
    const visits = Number(await env.CACHE.get("visits")) + 1;
    await env.CACHE.put("visits", String(visits));
    return new Response(\`Visit \${visits}\`);
  },
};`,
      },
    ],
  },
  {
    title: "Connect",
    text: [
      "Save your Organism's address and a token in your Alchemy profile. You do this once, and every stack you deploy from this machine uses it.",
      "The token comes from the host. This one can manage every app, so keep it to machines you trust.",
      "Then run the second command next to your `alchemy.run.ts`. It asks for the API address, such as `https://organism-api.your-tailnet.ts.net`, and the token.",
      "More than one Organism? Run `alchemy profile create work`, then add `--profile work` to these commands.",
      "CI doesn't use profiles. Set `ORGANISM_URL` and `ORGANISM_API_TOKEN` there, with a token made for one stack: `organismctl token create --name hello-ci --stack Hello --stage prod`. If the app doesn't exist yet, add `--allow create`.",
    ],
    blocks: [
      {
        label: "Create a token, on the host",
        lang: "sh",
        code: "organismctl token create --name laptop --admin",
      },
      {
        label: "Add Organism to your profile",
        lang: "sh",
        code: "bunx --bun alchemy profile edit --add Organism",
      },
    ],
  },
  {
    title: "Deploy",
    text: [
      "Look over the plan, then deploy. Alchemy prints the Worker's address: its Tailscale URL, or a local port on the host if you don't use Tailscale.",
    ],
    blocks: [
      {
        label: "Plan and deploy",
        lang: "sh",
        code: `bunx --bun alchemy plan --stage prod
bunx --bun alchemy deploy --stage prod`,
      },
    ],
  },
  {
    title: "Worker options",
    text: ["Add these to a Worker's props. Cloudflare's own provider ignores the `organism` key."],
    options: [
      ["organism: { memoryMb: 256 }", "Caps the app's memory. Without it, the app gets an even share of the host's budget."],
      ['organism: { tailscale: { tags: ["tag:shop"] } }', "Sets the tags on the Worker's Tailscale Service, for your access rules."],
      ['domain: "shop.example.com"', "Serves the Worker publicly through Cloudflare Tunnel, once the host is set up for that domain."],
      ["workersDev: false", "Gives the Worker no address of its own. Other Workers reach it through service bindings."],
    ],
  },
  {
    title: "Good to know",
    text: [
      "Workers joined by service bindings run as one app and share its data. Once deployed, a Worker can't move to another app.",
      "Removing an app's last Worker deletes the app and all its data.",
      "Containers are not supported yet. The plan names most unsupported features before anything is deployed.",
    ],
  },
  {
    title: "Use a coding agent",
    text: [
      "Install the Organism skills, and your agent can set up a project and deploy it. They are the same files as in the repository.",
      "Agents can also read this page at `/docs.md`, and everything at `/llms.txt`.",
    ],
    blocks: [
      { label: "Install the skills", lang: "sh", code: "npx skills add https://organismd.dev" },
    ],
  },
];
