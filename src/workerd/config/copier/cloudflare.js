// Stands in for a whole Worker on Cloudflare while one of its Durable Object classes is exported. It
// has every class of the Worker, so that none loses an alarm, and none of the Worker's code. Nothing
// but that alarm is written to an object. It logs nothing.
import { DurableObject } from "cloudflare:workers";
import { Copier } from "./copier.js";

// How long after an alarm is due it is set again.
const LATER = 20_000;
// An object on Cloudflare has 128 MB of memory, in which a page is held several times over.
const PAGE_BYTES = 1 << 20;
const MAX_BODY = 1 << 20;
const MAX_NAMES = 1000;
const OBJECT_OPERATIONS = ["inspect", "export"];

const SIGNATURE = /^[0-9a-f]{128}$/;
const utf8 = new TextEncoder();
const hex = (bytes) =>
  Array.from(new Uint8Array(bytes), (byte) => byte.toString(16).padStart(2, "0")).join("");
const unhex = (text) => Uint8Array.from(text.match(/../g), (digits) => parseInt(digits, 16));
const failure = (status, error) => Response.json({ error }, { status });
const unavailable = () =>
  new Response("down for a copy\n", { status: 503, headers: { "retry-after": "30" } });

export class CloudflareCopier extends DurableObject {
  constructor(ctx, env) {
    super(ctx, env);
    // Only a class with SQLite is exported.
    this.copier = new Copier(ctx, { SQLITE: true, PAGE_BYTES });
  }

  // Keeps the Worker's alarm: it is set again until its own code is back to take it. The export reports the
  // time it was first seen at, for as long as the object stays in memory.
  async alarm(info) {
    this.copier.held ??= info.scheduledTime;
    await this.ctx.storage.setAlarm(Date.now() + LATER);
  }

  // The only way in from the Worker, by a name no Worker has: an object that still runs the Worker's
  // own code fails the call and runs none of its handlers. Any Worker with a binding to the class can
  // call it too, and the run is no secret, so the object checks the signed request itself.
  async __organismCopy(path, signature, body) {
    const run = this.env.ORGANISM_RUN;
    // A copier of another run does nothing here.
    if (!String(path).startsWith(`/__organism/${run}/`)) return { run };
    if (!(await verified(this.env, path, signature, body))) {
      return { run, response: failure(403, "the request isn't signed") };
    }
    const operation = path.slice(`/__organism/${run}/`.length);
    const { id, as } = JSON.parse(new TextDecoder().decode(body));
    if (!OBJECT_OPERATIONS.includes(operation) || id !== this.ctx.id.toString()) {
      return { run, response: failure(422, "the request is for another object") };
    }
    const request = new Request(`https://copier/${operation}/`);
    return { run, response: await this.copier.fetch(request, as) };
  }
}

export default {
  async fetch(request, env) {
    let response;
    try {
      response = await serve(request, env);
    } catch {
      // Whatever it was may pass, and an error of ours would be logged.
      response = unavailable();
    }
    response = new Response(response.body, response);
    response.headers.set("organism-copier", env.ORGANISM_RUN);
    return response;
  },
  queue(batch) {
    batch.retryAll({ delaySeconds: 300 });
  },
  scheduled() {},
};

/** The body of a request that the run's private key signed, or nothing. */
async function signed(request, env, path, signature) {
  if (request.method !== "POST" || !SIGNATURE.test(signature)) return null;
  if (!path.startsWith(`/__organism/${env.ORGANISM_RUN}/`)) return null;
  const body = await limited(request.body);
  return body && (await verified(env, path, signature, body)) ? body : null;
}

/** Whether the run's private key made `signature` of `path` and `body`, which may be anything. */
async function verified(env, path, signature, body) {
  if (typeof path !== "string" || typeof signature !== "string") return false;
  if (!SIGNATURE.test(signature) || !(body instanceof Uint8Array)) return false;
  const key = await crypto.subtle.importKey("raw", unhex(env.ORGANISM_KEY), "Ed25519", false, [
    "verify",
  ]);
  const signs = utf8.encode(`${path}\n${hex(await crypto.subtle.digest("SHA-256", body))}`);
  return crypto.subtle.verify("Ed25519", key, unhex(signature), signs);
}

/** All of a body, or nothing if it is over the limit. */
async function limited(stream) {
  const chunks = [];
  let size = 0;
  const reader = stream?.getReader();
  while (reader) {
    const { done, value } = await reader.read();
    if (done) break;
    size += value.byteLength;
    if (size > MAX_BODY) return null;
    chunks.push(value);
  }
  return new Uint8Array(await new Blob(chunks).arrayBuffer());
}

async function serve(request, env) {
  const { pathname } = new URL(request.url);
  const signature = request.headers.get("organism-signature") ?? "";
  const body = await signed(request, env, pathname, signature);
  if (!body) return unavailable();
  const operation = pathname.slice(`/__organism/${env.ORGANISM_RUN}/`.length);
  let input;
  try {
    input = JSON.parse(new TextDecoder().decode(body));
  } catch {
    return failure(422, "the body is no JSON");
  }
  const objects = env.ORGANISM_OBJECTS;
  if (operation === "ids") {
    const names = input?.names;
    const taken =
      Array.isArray(names) &&
      names.length <= MAX_NAMES &&
      names.every((name) => typeof name === "string");
    if (!taken) return failure(422, `names must be at most ${MAX_NAMES} strings`);
    return Response.json({ ids: names.map((name) => objects.idFromName(name).toString()) });
  }
  if (!OBJECT_OPERATIONS.includes(operation)) {
    return failure(422, "unknown copier route");
  }
  if (operation === "export" && !(typeof input?.as === "string" && /^[0-9a-f]{64}$/.test(input.as))) {
    return failure(422, "as must be 64 digits of lowercase hex");
  }
  let id;
  try {
    id = objects.idFromString(input?.id);
  } catch {
    return failure(422, "id is none of the class's objects");
  }
  return ask(objects.get(id), env.ORGANISM_RUN, pathname, signature, body);
}

async function ask(object, run, path, signature, body) {
  let answer;
  try {
    answer = await object.__organismCopy(path, signature, body);
  } catch (error) {
    // It couldn't be opened, or it still runs the Worker's own code.
    return failure(503, `the object can't be reached: ${error.message}`);
  }
  if (answer.run !== run) return failure(503, "the object doesn't run this copier yet");
  const { response } = answer;
  // Only a refusal is for good.
  if (response.status !== 500) return response;
  return new Response(response.body, { status: 503, headers: response.headers });
}
