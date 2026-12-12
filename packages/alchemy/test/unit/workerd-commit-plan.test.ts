import { expect, test } from "bun:test";

const cli = new URL("../../../node_modules/alchemy/bin/cli.js", import.meta.url).pathname;
const fixture = new URL("./fixtures/workerd-commit-stack.ts", import.meta.url).pathname;

for (const { label, capability, supported, aliases = false, moveRefusal } of [
  { label: "legacy Worker Access only", capability: { workerAccessVersion: 1 }, supported: false },
  {
    label: "unsupported workerd Commit version",
    capability: { workerdCommitVersion: 2 },
    supported: false,
  },
  { label: "workerd Commit v1", capability: { workerdCommitVersion: 1 }, supported: true },
  {
    label: "a Durable Object move without replay support",
    capability: { workerdCommitVersion: 1 },
    supported: false,
    moveRefusal: "require a daemon advertising workerdDurableObjectMoves",
  },
  {
    label: "a Durable Object transfer without an existing App",
    capability: { workerdCommitVersion: 1, workerdDurableObjectMoves: true },
    supported: false,
    moveRefusal: "cannot verify a source in its existing App",
  },
  {
    label: "Workflow aliases without the daemon capability",
    capability: { workerdCommitVersion: 1 },
    supported: false,
    aliases: true,
  },
  {
    label: "Workflow aliases with the daemon capability",
    capability: { workerdCommitVersion: 1, workerdWorkflowAliases: true },
    supported: true,
    aliases: true,
  },
]) {
  test(`plan ${supported ? "accepts" : "refuses"} ${label}`, async () => {
    const requests: string[] = [];
    const server = Bun.serve({
      port: 0,
      hostname: "127.0.0.1",
      fetch(request) {
        const path = new URL(request.url).pathname;
        requests.push(`${request.method} ${path}`);
        if (path === "/status") {
          return Response.json({ id: "test-organism", ...capability });
        }
        return Response.json({ error: "not found" }, { status: 404 });
      },
    });
    try {
      const proc = Bun.spawn(
        [process.execPath, cli, "plan", "--config", fixture, "--stage", "unit", "--no-input"],
        {
          env: {
            ...process.env,
            ORGANISM_URL: server.url.href,
            ORGANISM_API_TOKEN: "test-token",
            ORGANISM_TEST_WORKFLOW_ALIASES: aliases ? "1" : "0",
            ORGANISM_TEST_DO_MOVE: moveRefusal === undefined ? "0" : "1",
          },
          stdout: "pipe",
          stderr: "pipe",
          timeout: 15_000,
          killSignal: "SIGKILL",
        },
      );
      const [stdout, stderr, code] = await Promise.all([
        new Response(proc.stdout).text(),
        new Response(proc.stderr).text(),
        proc.exited,
      ]);
      const output = `${stdout}\n${stderr}`;
      if (supported) {
        expect(code, output).toBe(0);
        expect(output).toContain("[Worker] create");
        expect(requests).toContain("GET /status");
        expect(requests.every((request) => request.startsWith("GET "))).toBe(true);
      } else if (moveRefusal !== undefined) {
        expect(code, output).toBe(1);
        expect(output).toContain(moveRefusal);
        expect(requests.every((request) => request.startsWith("GET "))).toBe(true);
      } else if (aliases) {
        expect(code, output).toBe(1);
        expect(output).toContain("requires a daemon advertising workerdWorkflowAliases");
        expect(requests.every((request) => request.startsWith("GET "))).toBe(true);
      } else {
        expect(code, output).toBe(1);
        expect(output).toContain("This provider is workerd-only");
        expect(output).toContain("workerdCommitVersion: 1");
        expect(requests).toEqual(["GET /status"]);
      }
    } finally {
      server.stop(true);
    }
  }, 20_000);
}
