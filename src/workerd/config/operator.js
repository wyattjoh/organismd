// Private HTTP facade over the App Config's bound resources.
import { kv, r2 } from "./operator-storage.js";

export default {
  async fetch(request, env, ctx) {
    // Match before decoding; encoded slashes are part of the identity or key.
    const path = /^https?:\/\/[^/]+\/(d1|kv|r2)\/([^/?#]+)\/([^?#]+)(?:\?([^#]*))?$/.exec(
      request.url,
    );
    if (!path) return notFound();
    const [, kind, encoded, route, query] = path;
    let id;
    try {
      id = decodeURIComponent(encoded);
    } catch {
      return notFound(kind);
    }
    const binding = new Map(env.RESOURCES[kind]).get(id);
    if (!binding) return notFound(kind);
    const params = new URLSearchParams(query);
    if (kind === "kv") return kv(env[binding], request, route, params);
    if (kind === "r2") return r2(env[binding], request, route, params, ctx);
    return d1(env, request, binding, route, query);
  },
};

async function d1(env, request, database, route, search) {
  if (search !== undefined) return notFound("d1");
  const [binding, table] = database;
  const fetcher = env[binding];
  if (route === "query" && request.method === "POST") {
    return fetcher.fetch("http://d1/query", { method: "POST", body: request.body });
  }
  if (route !== "migrations" || request.method !== "GET") return notFound("d1");

  const [check] = await query(fetcher, {
    sql: "SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ? COLLATE NOCASE",
    params: [table],
  });
  if (check.results.length === 0) return Response.json([]);
  // Config construction validates migrations_table as a plain identifier.
  const [list] = await query(fetcher, {
    sql: `SELECT id, name, applied_at FROM "${table}" ORDER BY id`,
  });
  return Response.json(list.results);
}

function notFound(kind) {
  const resource = { d1: "D1 database", kv: "KV namespace", r2: "R2 bucket" }[kind];
  return Response.json(
    { error: resource ? `${resource} is not bound by this Commit` : "unknown Operator route" },
    { status: 404 },
  );
}

async function query(fetcher, statement) {
  const response = await fetcher.fetch("http://d1/query", {
    method: "POST",
    body: JSON.stringify(statement),
  });
  const result = await response.json();
  if (!response.ok || !Array.isArray(result) || result[0]?.success !== true) {
    throw new Error(result.error ?? "D1 query failed");
  }
  return result;
}
