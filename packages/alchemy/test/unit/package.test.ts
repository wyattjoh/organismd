import { expect, test } from "bun:test";
import { fileURLToPath } from "node:url";
import manifest from "../../package.json";

test("packs the Bun-source entrypoint and generated Worker's runtime", async () => {
  expect(manifest.version).toMatch(/^\d+\.\d+\.\d+$/);
  expect(manifest).not.toHaveProperty("private", true);
  expect(manifest.exports["."]).toBe("./src/index.ts");
  expect(manifest.publishConfig.registry).toBe(
    "https://git.trex-neon.ts.net/api/packages/wyattjoh/npm/",
  );

  const process = Bun.spawn([Bun.argv[0]!, "pm", "pack", "--dry-run", "--ignore-scripts"], {
    cwd: fileURLToPath(new URL("../..", import.meta.url)),
    stdout: "pipe",
    stderr: "pipe",
    timeout: 10_000,
  });
  const [stdout, stderr, code] = await Promise.all([
    new Response(process.stdout).text(),
    new Response(process.stderr).text(),
    process.exited,
  ]);
  expect(code, stderr).toBe(0);
  expect(stdout).toContain("src/index.ts");
  expect(stdout).toContain("src/build.ts");
  expect(stdout).toContain("src/runtime.ts");
  expect(stdout).not.toContain("test/unit");
  expect(stdout).not.toContain(".alchemy/");
}, 15_000);
