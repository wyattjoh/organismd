// Serves the production build the way Cloudflare does: files first, then the
// generated server handler.
process.env.NODE_ENV = "production";
const root = new URL("../dist/", import.meta.url).pathname;
const entry = await import(`${root}server/index.js`);
const handler: (request: Request) => Promise<Response> =
  entry.handler ?? entry.default?.fetch ?? entry.default;

const server = Bun.serve({
  hostname: "127.0.0.1",
  port: Number(process.env.PORT ?? 5301),
  async fetch(request) {
    const path = decodeURIComponent(new URL(request.url).pathname);
    if (!path.includes("..")) {
      const file = Bun.file(`${root}client${path === "/" ? "/index.html" : path}`);
      if (await file.exists()) return new Response(file);
      const page = Bun.file(`${root}client${path}.html`);
      if (await page.exists()) return new Response(page);
    }
    return handler(request);
  },
});
console.log(`http://127.0.0.1:${server.port}/ (process ${process.pid})`);
