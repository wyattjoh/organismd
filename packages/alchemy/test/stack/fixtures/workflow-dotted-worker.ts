// An ordinary Worker binding its WorkflowEntrypoint under a dotted name, as
// Domain binds its backfill (`<Model>.DomainBackfill`), which organismd can't
// take as a binding name: it starts an instance through its handler's `env`
// and reads it back through the importable `env` of `cloudflare:workers`.
import { env as imported, WorkflowEntrypoint } from "cloudflare:workers";

const NAME = "Model.DomainBackfill";

class Backfill extends WorkflowEntrypoint {
  async run(event, step) {
    return await step.do("fill", async () => `filled ${event.payload.view}`);
  }
}

export { Backfill as "Model.DomainBackfill" };

export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    const id = url.searchParams.get("id");
    try {
      if (url.pathname === "/keys") {
        return Response.json({ handler: Object.keys(env), imported: Object.keys(imported) });
      }
      if (url.pathname === "/start") {
        const instance = await env[NAME].create({ id, params: { view: "v2" } });
        return new Response(instance.id);
      }
      const instance = await imported[NAME].get(id);
      return new Response(JSON.stringify(await instance.status()));
    } catch (error) {
      return new Response(`failed: ${error}`, { status: 500 });
    }
  },
};
