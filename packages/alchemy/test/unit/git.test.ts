import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { execFileSync } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { readSource, repositoryOf } from "../../src/git.ts";

const root = mkdtempSync(path.join(tmpdir(), "organism-git-"));
const isolated = { GIT_CONFIG_GLOBAL: "/dev/null", GIT_CONFIG_NOSYSTEM: "1" };
const saved = Object.fromEntries(Object.keys(isolated).map((key) => [key, process.env[key]]));

beforeAll(() => {
  Object.assign(process.env, isolated);
});
afterAll(() => {
  for (const [key, value] of Object.entries(saved)) {
    if (value === undefined) delete process.env[key];
    else process.env[key] = value;
  }
  rmSync(root, { recursive: true, force: true });
});

const git = (dir: string, ...args: string[]) =>
  execFileSync("git", ["-c", "user.name=Test", "-c", "user.email=test@example.test", ...args], {
    cwd: dir,
    encoding: "utf8",
  }).trim();

let repositories = 0;
const directory = () => {
  const dir = path.join(root, String((repositories += 1)));
  mkdirSync(dir);
  return dir;
};

const write = (dir: string, file: string, content: string) =>
  writeFileSync(path.join(dir, file), content);

/** A repository on branch `main` with one commit and no remote. */
const repository = () => {
  const dir = directory();
  git(dir, "init", "--quiet", "--initial-branch=main");
  write(dir, "file", "one");
  git(dir, "add", "file");
  git(dir, "commit", "--quiet", "-m", "one");
  return dir;
};

const head = (dir: string) => git(dir, "rev-parse", "HEAD");

describe("readSource", () => {
  test("names the commit of a clean checkout", async () => {
    const dir = repository();
    expect(await readSource(dir)).toEqual({ commit: head(dir) });
  });

  test("names nothing when the checkout has changes", async () => {
    const modified = repository();
    write(modified, "file", "two");
    const staged = repository();
    write(staged, "file", "two");
    git(staged, "add", "file");
    const untracked = repository();
    write(untracked, "other", "new");
    git(untracked, "config", "status.showUntrackedFiles", "no");
    for (const dir of [modified, staged, untracked]) {
      expect(await readSource(dir)).toBeUndefined();
    }
  });

  test("names nothing without a repository, a commit or git", async () => {
    const empty = directory();
    expect(await readSource(empty)).toBeUndefined();
    git(empty, "init", "--quiet");
    expect(await readSource(empty)).toBeUndefined();
    const dir = repository();
    const searched = process.env.PATH;
    process.env.PATH = directory();
    try {
      expect(await readSource(dir)).toBeUndefined();
    } finally {
      process.env.PATH = searched;
    }
  });

  test("prefers the branch's upstream remote to origin, which a detached checkout uses", async () => {
    const dir = repository();
    git(dir, "remote", "add", "origin", "git@example.test:owner/origin.git");
    git(dir, "remote", "add", "fork", "https://user:secret@example.test/owner/fork.git");
    const origin = "https://example.test/owner/origin";
    expect((await readSource(dir))?.repository).toBe(origin);
    git(dir, "config", "branch.main.remote", "fork");
    git(dir, "config", "branch.main.merge", "refs/heads/main");
    expect((await readSource(dir))?.repository).toBe("https://example.test/owner/fork");
    git(dir, "checkout", "--quiet", "--detach");
    expect(await readSource(dir)).toEqual({ commit: head(dir), repository: origin });
  });

  test("takes an upstream given as a URL, and a branch a tag shares its name with", async () => {
    const dir = repository();
    git(dir, "remote", "add", "origin", "git@example.test:owner/origin.git");
    git(dir, "config", "branch.main.remote", "https://example.test/owner/url.git");
    git(dir, "tag", "main");
    expect((await readSource(dir))?.repository).toBe("https://example.test/owner/url");
    git(dir, "config", "branch.main.remote", ".");
    expect((await readSource(dir))?.repository).toBe("https://example.test/owner/origin");
  });

  test("names the commit alone for a local remote", async () => {
    const dir = repository();
    git(dir, "remote", "add", "origin", repository());
    expect(await readSource(dir)).toEqual({ commit: head(dir) });
  });
});

describe("repositoryOf", () => {
  test.each([
    ["git@example.test:owner/repo.git", "https://example.test/owner/repo"],
    ["example.test:owner/repo", "https://example.test/owner/repo"],
    ["git@example.test:/owner/repo.git/", "https://example.test/owner/repo"],
    ["ssh://git@example.test:2222/owner/repo.git", "https://example.test/owner/repo"],
    ["git://example.test/owner/repo.git", "https://example.test/owner/repo"],
    ["https://example.test/owner/repo.git", "https://example.test/owner/repo"],
    ["https://example.test:8443/owner/repo", "https://example.test:8443/owner/repo"],
    ["https://user:secret@example.test/o/r.git?token=secret#x", "https://example.test/o/r"],
  ])("%s", (remote, expected) => {
    expect(repositoryOf(remote)).toBe(expected);
  });

  test.each([
    "/srv/git/repo.git",
    "../repo",
    "file:///srv/git/repo.git",
    "http://example.test/owner/repo",
    "helper::https://example.test/repo",
    "C:/srv/repo",
    "file:srv/repo",
    "https://example.test",
    "not a url",
    "",
  ])("%s names none", (remote) => {
    expect(repositoryOf(remote)).toBeUndefined();
  });
});
