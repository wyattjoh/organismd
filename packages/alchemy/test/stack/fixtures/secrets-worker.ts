// An ordinary Worker reading a Brokered secret and a json env value in its
// handler and in Durable Object methods, plus a Durable Object whose
// constructor reads the secret.
import { DurableObject } from "cloudflare:workers";

type Env = {
  API_KEY: string;
  FLAGS: { beta: boolean; limit: number };
  GREETING: string;
  VAULT: DurableObjectNamespace;
  EAGER: DurableObjectNamespace;
};

export class Vault extends DurableObject<Env> {
  async fetch() {
    return new Response(`vault ${this.env.API_KEY} ${this.env.FLAGS.limit}`);
  }

  async key() {
    return this.env.API_KEY;
  }
}

export class Eager extends DurableObject<Env> {
  key: string;

  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env);
    this.key = env.API_KEY;
  }

  async fetch() {
    return new Response(`eager ${this.key}`);
  }
}

export default {
  async fetch(request: Request, env: Env) {
    const { pathname } = new URL(request.url);
    switch (pathname) {
      case "/secret":
        return new Response(env.API_KEY);
      case "/json":
        return Response.json({ flags: env.FLAGS, greeting: env.GREETING });
      case "/do":
        return env.VAULT.get(env.VAULT.idFromName("a")).fetch(request);
      case "/do-rpc":
        return new Response(await (env.VAULT.get(env.VAULT.idFromName("a")) as any).key());
      case "/eager":
        try {
          return await env.EAGER.get(env.EAGER.idFromName("a")).fetch(request);
        } catch (error) {
          return new Response(String((error as Error)?.message ?? error), { status: 500 });
        }
      default:
        return new Response("not found", { status: 404 });
    }
  },
};
