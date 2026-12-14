// An ordinary Worker hosting a Workflow class and binding it under a dotted
// name, as Domain binds its backfill (`<Model>.DomainBackfill`), and reading
// that binding from each place a Worker reads `env`: its handler's
// argument, the importable `env` of `cloudflare:workers`, a Durable
// Object's and the Workflow's own.
import { env as imported, WorkflowEntrypoint } from "cloudflare:workers";

const NAME = "Model.DomainBackfill";

// What one `env` shows: the binding's id and every key it lists.
const seen = (env) => ({
  id: env[NAME]?.id,
  has: NAME in env,
  keys: Object.keys(env).sort(),
});

class Backfill extends WorkflowEntrypoint {
  // workerd calls only `run` on a Workflow instance.
  async run() {
    return seen(this.env);
  }
}

export { Backfill as "Model.DomainBackfill" };

export class Counter {
  constructor(ctx, env) {
    this.ctx = ctx;
    this.env = env;
  }
  async seen() {
    return seen(this.env);
  }
}

export default {
  async fetch(_request, env) {
    return Response.json({ handler: seen(env), imported: seen(imported) });
  },
};
