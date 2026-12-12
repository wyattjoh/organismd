// Private HTTP facade over the App Config's bundled D1 service bindings.
export default {
  async fetch(request, env) {
    // Match the escaped segment before decoding it, without normalizing an
    // identity that happens to be a dot segment.
    const path = /^https?:\/\/[^/]+\/d1\/([^/?#]+)\/(query|migrations)$/.exec(request.url);
    if (!path) return notFound();

    let database;
    try {
      database = new Map(env.DATABASES).get(decodeURIComponent(path[1]));
    } catch {
      return notFound();
    }
    if (!database) return notFound();
    const [binding, table] = database;
    const fetcher = env[binding];
    if (path[2] === "query" && request.method === "POST") {
      return fetcher.fetch("http://d1/query", { method: "POST", body: request.body });
    }
    if (path[2] !== "migrations" || request.method !== "GET") return notFound();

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
  },
};

function notFound() {
  return Response.json({ error: "D1 database is not bound by this Commit" }, { status: 404 });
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
