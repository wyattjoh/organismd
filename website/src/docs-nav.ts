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
    title: "Start",
    pages: [
      page("overview", "Overview", "What Organism adds to workerd, what you give up, and who it is for."),
      page("install", "Install a host", "What the host needs, and how to run organismd on it."),
      page("quick-start", "Deploy your first app", "Install the package, write a stack, and deploy it to your own host."),
    ],
  },
  {
    title: "How it works",
    pages: [
      page("architecture", "Architecture", "The parts, the path of a request, and the path of a deploy."),
      page("deploys", "Deploys", "How a new version takes over, and what happens when it fails."),
      page("state-and-recovery", "State and recovery", "What the bucket holds, and how to move to a new host."),
      page("guarantees", "Guarantees", "What Organism promises, under which conditions, and what it does not."),
      page("security", "Security", "What isolates apps from each other and from the host, and where that stops."),
    ],
  },
  {
    title: "Build",
    pages: [
      page("workers", "Workers", "Worker options, service bindings, and how workers become apps."),
      page("durable-objects", "Durable Objects", "Storage, alarms, WebSockets and class changes."),
      page("workflows", "Workflows", "Durable steps, retries and limits."),
      page("queues-and-cron", "Queues and cron", "Background work and scheduled runs."),
      page("kv", "KV", "Key-value storage, and how it differs from Cloudflare's."),
      page("d1", "D1", "SQLite databases and their migrations."),
      page("r2", "R2", "Object storage in your own bucket."),
      page("static-assets", "Static assets", "Sites and front-end builds."),
      page("secrets", "Secrets", "How secret values are passed, sealed and rotated."),
    ],
  },
  {
    title: "Network",
    pages: [
      page("tailscale", "Tailscale", "A private address for each worker, and who can reach it."),
      page("public-hostnames", "Public hostnames", "Put a worker on the internet through Cloudflare Tunnel."),
    ],
  },
  {
    title: "Operate",
    pages: [
      page("configuration", "Configuration", "Every key in the daemon's configuration file."),
      page("api-tokens", "API tokens", "Access for people, CI and dashboards."),
      page("resources", "Memory limits", "How the host's memory is shared between apps."),
      page("observability", "Status and logs", "What you can see of a running Organism, and what you cannot yet."),
      page("maintenance", "Backups and upgrades", "What to back up, and how to upgrade or move."),
      page("macos", "macOS", "Run organismd on a Mac for development."),
      page("troubleshooting", "Troubleshooting", "Error messages, their causes and their fixes."),
      page("cli", "organismctl", "The command-line tool, command by command."),
    ],
  },
  {
    title: "Reference",
    pages: [
      page("compatibility", "Compatibility", "Which Cloudflare features work, and how they differ."),
      page("limitations", "Limitations", "What Organism does not do."),
    ],
  },
];

export const pages: ReadonlyArray<DocPage> = groups.flatMap((group) => group.pages);
/** The page at /docs. */
export const first = pages[0]!;
export const docPath = (slug: string) => (slug === first.slug ? "/docs" : `/docs/${slug}`);
