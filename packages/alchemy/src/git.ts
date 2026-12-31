// The git commit a deploy was made from, read from the checkout Alchemy runs
// in. It only labels the deploy history, so every failure means no answer.

import { execFile } from "node:child_process";
import type { CommitSource } from "./client.ts";

/** How long all of git's reading may take. */
const TIMEOUT_MS = 3_000;
const MAX_REPOSITORY_BYTES = 2048;

/** What `git <args>` prints in `cwd`, or `undefined` when it fails. */
const git = (cwd: string, deadline: AbortSignal, ...args: string[]) =>
  new Promise<string | undefined>((resolve) => {
    execFile(
      "git",
      args,
      {
        cwd,
        signal: deadline,
        killSignal: "SIGKILL",
        env: { ...process.env, GIT_OPTIONAL_LOCKS: "0", GIT_TERMINAL_PROMPT: "0" },
      },
      (error, stdout) => resolve(error ? undefined : stdout.trim()),
    );
  });

/**
 * The https address of the repository the remote URL `remote` names, without
 * anything that could hold a credential, or `undefined` when it names none,
 * such as a local path.
 */
export const repositoryOf = (remote: string): string | undefined => {
  // `host:path`, git's scp form. `helper::address` is something else.
  // Nor is a drive letter or `file:` a host.
  const scp = remote.includes("://")
    ? null
    : /^(?:[^/]*@)?(?!file:)([^/:@]{2,}):(?!:)([^?#]*)/.exec(remote);
  const address = scp ? `ssh://${scp[1]}/${scp[2].replace(/^\/+/, "")}` : remote;
  if (!URL.canParse(address)) return undefined;
  const { protocol, hostname, port, pathname } = new URL(address);
  if (!["https:", "ssh:", "git:"].includes(protocol) || hostname === "") return undefined;
  // A name without a dot is an alias from the user's SSH config, and GitHub's
  // SSH endpoint on port 443 isn't where its web answers.
  if (protocol === "ssh:" && !hostname.includes(".")) return undefined;
  const web =
    protocol === "ssh:" && hostname.toLowerCase() === "ssh.github.com" ? "github.com" : hostname;
  const path = pathname
    .replace(/\/+$/, "")
    .replace(/\.git$/, "")
    .replace(/\/+$/, "");
  if (path === "") return undefined;
  // Only an https remote's port is where the web answers.
  const host = protocol === "https:" && port !== "" ? `${hostname}:${port}` : web;
  const url = `https://${host}${path}`;
  return URL.canParse(url) && url.length <= MAX_REPOSITORY_BYTES ? new URL(url).href : undefined;
};

/**
 * The URL of the current branch's upstream remote, else of `origin`. A branch
 * can name its upstream by URL instead of as a remote; one tracking a local
 * branch (`.`) has none.
 */
const remoteUrl = async (cwd: string, deadline: AbortSignal) => {
  const url = (remote: string) => git(cwd, deadline, "remote", "get-url", "--", remote);
  // Not `--short`, which answers `heads/main` when a tag is also `main`.
  const ref = await git(cwd, deadline, "symbolic-ref", "--quiet", "HEAD");
  const branch = ref?.replace(/^refs\/heads\//, "");
  const upstream =
    branch && (await git(cwd, deadline, "config", "--get", `branch.${branch}.remote`));
  if (!upstream || upstream === ".") return url("origin");
  const found = await url(upstream);
  if (found !== undefined) return found;
  return /[:/]/.test(upstream) ? upstream : url("origin");
};

/**
 * The commit checked out in `cwd` and its repository, or `undefined` when
 * there is no commit to name: no git, repository or commit, or a checkout with
 * changes, which the commit would not describe.
 */
export const readSource = async (cwd = process.cwd()): Promise<CommitSource | undefined> => {
  const deadline = AbortSignal.timeout(TIMEOUT_MS);
  const commit = await git(cwd, deadline, "rev-parse", "--verify", "HEAD");
  if (commit === undefined || !/^(?:[0-9a-f]{40}|[0-9a-f]{64})$/.test(commit)) return undefined;
  const changes = await git(
    cwd,
    deadline,
    "status",
    "--porcelain",
    "--untracked-files=normal",
    "--ignore-submodules=none",
  );
  if (changes !== "") return undefined;
  const remote = await remoteUrl(cwd, deadline);
  // Out of time, the remote found may not be the one the branch names.
  const repository = remote === undefined || deadline.aborted ? undefined : repositoryOf(remote);
  return repository === undefined ? { commit } : { commit, repository };
};

/**
 * Reads the checkout now, before anything is built, and returns what names the
 * source of each Commit: it reads again, and answers only when both reads found
 * the same clean commit, since what was built may otherwise not be from it.
 */
export const sourceSince = (read: () => Promise<CommitSource | undefined> = readSource) => {
  const first = read().catch(() => undefined);
  return async (): Promise<CommitSource | undefined> => {
    const before = await first;
    if (before === undefined) return undefined;
    const now = await read().catch(() => undefined);
    return now?.commit === before.commit ? now : undefined;
  };
};
