import { afterAll, expect, test } from "bun:test";
import { appFor, expectSuccess, stack, stackSource, websocketExchange } from "./harness.ts";

// A deploy starts Nodes and waits for every one to serve the new Version.
const DEPLOY_TIMEOUT = 240_000;

const echoWorker = `
export default {
  fetch(request) {
    if (request.headers.get("Upgrade")?.toLowerCase() !== "websocket") {
      return new Response("websocket upgrade required", { status: 426 });
    }
    const [client, server] = Object.values(new WebSocketPair());
    server.accept();
    server.addEventListener("message", (event) => server.send(\`echo: \${event.data}\`));
    server.addEventListener("close", (event) => server.close(event.code, event.reason));
    return new Response(null, { status: 101, webSocket: client });
  },
};
`;

const echo = stack({
  "alchemy.run.ts": stackSource({}),
  "worker.ts": echoWorker,
});
afterAll(() => echo.dispose(), DEPLOY_TIMEOUT);

test(
  "a stock Worker's WebSocket echoes on its Node's port",
  async () => {
    expectSuccess("alchemy deploy", await echo.deploy());
    const app = await appFor(echo.stage);
    expect(await websocketExchange(app!.name, "/", ["hello", "again"])).toEqual([
      "echo: hello",
      "echo: again",
    ]);
  },
  DEPLOY_TIMEOUT,
);
