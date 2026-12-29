import { expect, test } from "bun:test";
import { copyFile, mkdir, mkdtemp, rm } from "node:fs/promises";
import { join } from "node:path";

// Validate an isolated copy of the deployment schema, never resolving an
// operator's local environment files or invoking 1Password.
const load = async (values: Record<string, string>) => {
  const env = { ...process.env };
  for (const key of Object.keys(env)) {
    if (key.startsWith("ORGANISM_")) delete env[key];
  }
  const scratch = new URL("../../../.scratch", import.meta.url).pathname;
  await mkdir(scratch, { recursive: true });
  const dir = await mkdtemp(join(scratch, "console-env-"));
  try {
    await copyFile(new URL("../.env.schema", import.meta.url), join(dir, ".env.schema"));
    const child = Bun.spawn(
      ["bun", "x", "--no-install", "varlock", "load", "--agent", "--path", dir],
      {
        cwd: new URL("..", import.meta.url).pathname,
        env: { ...env, ...values },
        stdout: "pipe",
        stderr: "pipe",
        timeout: 15_000,
      },
    );
    const [stdout, stderr, code] = await Promise.all([
      new Response(child.stdout).text(),
      new Response(child.stderr).text(),
      child.exited,
    ]);
    return { stdout, stderr, code };
  } finally {
    await rm(dir, { recursive: true });
  }
};

test("the profile deployment path leaves unset environment values absent", async () => {
  const result = await load({});
  expect(result.code).toBe(0);
  expect(JSON.parse(result.stdout)).toEqual({});
});

test("explicit deployment URLs validate and the API token is redacted", async () => {
  const token = "fixture-only-deploy-token";
  const runtimeToken = "fixture-only-console-token";
  const result = await load({
    ORGANISM_URL: "https://deploy.example.test",
    ORGANISM_API_TOKEN: token,
    ORGANISM_RUNTIME_URL: "http://127.0.0.1:9000",
    ORGANISM_RUNTIME_TOKEN: runtimeToken,
  });
  expect(result.code).toBe(0);
  const values = JSON.parse(result.stdout);
  expect(values.ORGANISM_URL).toBe("https://deploy.example.test");
  expect(values.ORGANISM_RUNTIME_URL).toBe("http://127.0.0.1:9000");
  expect(values.ORGANISM_API_TOKEN).not.toBe(token);
  expect(result.stdout + result.stderr).not.toContain(token);
  expect(values.ORGANISM_RUNTIME_TOKEN).not.toBe(runtimeToken);
  expect(result.stdout + result.stderr).not.toContain(runtimeToken);
});

test("malformed deployment URLs are refused", async () => {
  const result = await load({ ORGANISM_URL: "not-a-url" });
  expect(result.code).not.toBe(0);
});
