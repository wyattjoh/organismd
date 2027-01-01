// An origin for the Outbound filter's tests: the same routes over HTTP and
// HTTPS, WebSockets included. Its arguments are the HTTP port, the HTTPS port,
// and the certificate and key files. It prints a line once it listens.

const [http, https, cert, key] = process.argv.slice(2);

let open: () => void = () => {};

const routes = async (request: Request, server: Bun.Server<undefined>) => {
  const { pathname, protocol, searchParams } = new URL(request.url);
  switch (pathname) {
    case "/hello":
      return Response.json({
        scheme: protocol,
        host: request.headers.get("host"),
        custom: request.headers.get("x-custom"),
      });
    // Who it is told the caller is.
    case "/identity":
      return Response.json({
        host: request.headers.get("host"),
        forged: [...request.headers.keys()].filter((name) =>
          /^(tailscale-|cf-access-|x-forwarded-)/.test(name),
        ),
        custom: request.headers.get("x-custom"),
      });
    case "/ws":
      return server.upgrade(request) ? undefined : new Response("no upgrade", { status: 400 });
    case "/redirect":
      return Response.redirect(searchParams.get("to") ?? "", 302);
    case "/upload": {
      let bytes = 0;
      for await (const chunk of request.body ?? []) bytes += chunk.byteLength;
      return new Response(String(bytes));
    }
    // Ends only once another request asks for /open.
    case "/gated": {
      const opened = new Promise<void>((resolve) => (open = resolve));
      return new Response(
        new ReadableStream({
          async start(controller) {
            controller.enqueue(new TextEncoder().encode("first"));
            await opened;
            controller.enqueue(new TextEncoder().encode("second"));
            controller.close();
          },
        }),
      );
    }
    case "/open":
      open();
      return new Response("opened");
    // A server that claims a refusal the filter didn't make.
    case "/pretend":
      return new Response("mine", { headers: { "organism-outbound-refused": "tailnet" } });
    default:
      return new Response("not found", { status: 404 });
  }
};

const options = {
  hostname: "127.0.0.1",
  idleTimeout: 0,
  fetch: routes,
  websocket: {
    message(socket: Bun.ServerWebSocket<undefined>, message: string | Buffer) {
      socket.send(`echo ${message}`);
    },
  },
};
Bun.serve({ ...options, port: Number(http) });
Bun.serve({
  ...options,
  port: Number(https),
  tls: { cert: Bun.file(cert), key: Bun.file(key) },
});
console.log("listening");
