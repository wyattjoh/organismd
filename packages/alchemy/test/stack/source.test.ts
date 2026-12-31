import { expect, test } from "bun:test";
import { execFileSync } from "node:child_process";
import {
  DEPLOY_TIMEOUT,
  api,
  appFor,
  expectSuccess,
  pollUntil,
  stack,
  stackSource,
  workerSource,
} from "./harness.ts";

test(
  "records the git commit a deploy was made from, when its checkout is clean",
  async () => {
    // Everything the CLI writes is ignored; the stack's files are added anyway.
    const shop = stack({
      ".gitignore": "*\n",
      "alchemy.run.ts": stackSource({}),
      "worker.ts": workerSource("hello v1"),
    });
    const git = (...args: string[]) =>
      execFileSync("git", ["-c", "user.name=Test", "-c", "user.email=test@example.test", ...args], {
        cwd: shop.dir,
        encoding: "utf8",
        env: { ...process.env, GIT_CONFIG_GLOBAL: "/dev/null", GIT_CONFIG_NOSYSTEM: "1" },
      }).trim();
    const deploys = async (count: number) => {
      const { name } = (await appFor(shop.stage))!;
      // Entries are written after the Commit is acknowledged.
      const found = await pollUntil(
        async () => (await api("GET", `/apps/${name}/deploys`)).body.deploys,
        (entries) => entries.length >= count,
        { timeoutMs: 30_000, intervalMs: 200 },
      );
      expect(found).toHaveLength(count);
      return found;
    };
    try {
      git("init", "--quiet", "--initial-branch=main");
      git("add", "--force", ".gitignore", "alchemy.run.ts", "worker.ts");
      git("commit", "--quiet", "-m", "one");
      git("remote", "add", "origin", "git@example.test:owner/shop.git");
      const commit = git("rev-parse", "HEAD");
      expectSuccess("alchemy deploy", await shop.deploy());
      expect((await deploys(1))[0].source).toEqual({
        commit,
        repository: "https://example.test/owner/shop",
      });
      shop.write("worker.ts", workerSource("hello v2"));
      expectSuccess("alchemy deploy", await shop.deploy());
      expect((await deploys(2))[0].source).toBeUndefined();
    } finally {
      await shop.dispose();
    }
  },
  DEPLOY_TIMEOUT,
);
