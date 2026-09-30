import { afterAll, expect, test } from "bun:test";
import { expectSuccess, stack, stackSource, unique, websocketExchange } from "./harness.ts";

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

const host = `${unique("ws")}.test`;
const echo = stack({
  "alchemy.run.ts": stackSource({ appProps: `hosts: [${JSON.stringify(host)}]` }),
  "worker.ts": echoWorker,
});
afterAll(() => echo.dispose(), DEPLOY_TIMEOUT);

test(
  "a stock Worker's WebSocket echoes through Ingress",
  async () => {
    expectSuccess("alchemy deploy", await echo.deploy());
    expect(await websocketExchange(host, "/", ["hello", "again"])).toEqual([
      "echo: hello",
      "echo: again",
    ]);
  },
  DEPLOY_TIMEOUT,
);
