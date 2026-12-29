import { expect, test } from "bun:test";
import { fileURLToPath } from "node:url";

// Only these may name the forge: Renovate runs on it, and past releases link to it.
const forge = "git.trex-neon.ts.net";
const forgeFiles = [
  ".forgejo/workflows/renovate.yml",
  "packages/alchemy/CHANGELOG.md",
  "packages/alchemy/test/unit/tree.test.ts",
];
const placeholderTailnets = ["example", "fake-tailnet", "tailnet", "tailnet-1234", "your-tailnet"];

test("tracked files name no real tailnet host or Tailscale node ID", async () => {
  const grep = Bun.spawn(
    [
      "git",
      "grep",
      "--full-name",
      "-InoE",
      "[A-Za-z0-9.-]+\\.ts\\.net|n[A-Za-z0-9]{6,}CNTRL",
      "--",
      ":/",
    ],
    {
      cwd: fileURLToPath(new URL(".", import.meta.url)),
      stdout: "pipe",
      stderr: "pipe",
      timeout: 10_000,
    },
  );
  const [stdout, stderr, code] = await Promise.all([
    new Response(grep.stdout).text(),
    new Response(grep.stderr).text(),
    grep.exited,
  ]);
  expect(code, stderr).toBe(0);

  const leaks = stdout
    .trimEnd()
    .split("\n")
    .filter((line) => {
      const match = line.slice(line.lastIndexOf(":") + 1);
      if (match === forge) return !forgeFiles.includes(line.slice(0, line.indexOf(":")));
      const labels = match.split(".");
      return labels.length === 1 || !placeholderTailnets.includes(labels.at(-3) ?? "");
    });
  expect(leaks).toEqual([]);
}, 15_000);
