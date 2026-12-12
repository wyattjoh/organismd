// Translate the private Operator's storage routes into the bound services' protocols.
const encoder = new TextEncoder();
const kvMetadata = "CF-KV-Metadata";
const r2MetadataSize = "CF-R2-Metadata-Size";
const problem = (status, error) => Response.json({ error }, { status });

function keyError(key) {
  if (typeof key !== "string" || !key || key === "." || key === "..") {
    return { status: 400, error: "invalid KV key" };
  }
  if (encoder.encode(key).length > 512) return { status: 414, error: "KV key exceeds 512 bytes" };
}

function kvReply(response, mutation = false) {
  if (!response.ok) return problem(response.status, response.statusText || "KV operation failed");
  return mutation ? new Response(null, { status: 204 }) : response;
}

async function kvBulk(fetcher, request, operation) {
  const data = await request.json();
  if (operation === "get") {
    if (!Array.isArray(data?.keys) || data.keys.some((key) => typeof key !== "string")) {
      return problem(400, "expected a keys array of strings");
    }
    return kvReply(
      await fetcher.fetch("http://kv/bulk/get", {
        method: "POST",
        body: JSON.stringify(data),
      }),
    );
  }
  const put = operation === "put";
  const entries = put ? data?.entries : data?.keys;
  if (!Array.isArray(entries) || entries.length < 1 || entries.length > 1000) {
    return problem(400, `expected 1 to 1000 ${put ? "entries" : "keys"}`);
  }
  const results = [];
  for (const item of entries) {
    const key = put ? item?.key : item;
    const result = keyError(key) ?? (await kvMutation(fetcher, key, put, item));
    results.push({ key: typeof key === "string" ? key : null, ...result });
  }
  return Response.json({ results });
}

async function kvMutation(fetcher, key, put, item) {
  let url;
  const headers = new Headers();
  let body;
  try {
    url = new URL(`http://kv/${encodeURIComponent(key)}`);
    if (put) {
      if (
        typeof item.value !== "string" ||
        (item.base64 !== undefined && typeof item.base64 !== "boolean")
      ) {
        throw new TypeError();
      }
      body = item.base64 ? Uint8Array.from(atob(item.value), (c) => c.charCodeAt(0)) : item.value;
      if (item.metadata !== undefined) headers.set(kvMetadata, asciiJson(item.metadata));
      for (const [name, field] of [
        ["expiration", "expiration"],
        ["expiration_ttl", "expirationTtl"],
      ]) {
        if (item[field] === undefined) continue;
        if (!Number.isSafeInteger(item[field])) throw new TypeError();
        url.searchParams.set(name, String(item[field]));
      }
    }
  } catch {
    return { status: 400, error: "invalid KV entry" };
  }
  try {
    const response = await fetcher.fetch(url, { method: put ? "PUT" : "DELETE", headers, body });
    await response.body?.cancel();
    return response.ok
      ? { status: 204 }
      : { status: response.status, error: response.statusText || "KV operation failed" };
  } catch {
    return { status: 502, error: "KV service request failed" };
  }
}

/**
 * Serve an operation using the App Config's namespace-specific KV service binding.
 */
export async function kv(fetcher, request, route, params) {
  if (route === "list" && request.method === "GET") {
    const query = new URLSearchParams();
    for (const [external, internal] of [
      ["prefix", "prefix"],
      ["cursor", "cursor"],
      ["limit", "key_count_limit"],
    ]) {
      if (params.has(external)) query.set(internal, params.get(external));
    }
    return kvReply(await fetcher.fetch(`http://kv/?${query}`));
  }
  const bulk = /^bulk\/(get|put|delete)$/.exec(route);
  if (bulk && request.method === "POST") {
    try {
      return await kvBulk(fetcher, request, bulk[1]);
    } catch (error) {
      if (error instanceof SyntaxError) return problem(400, "invalid KV bulk JSON");
      throw error;
    }
  }
  const match = /^keys\/([^/]+)$/.exec(route);
  if (!match || !["GET", "PUT", "DELETE"].includes(request.method))
    return problem(404, "unknown KV operation");
  const key = decodeURIComponent(match[1]);
  const invalid = keyError(key);
  if (invalid) return problem(invalid.status, invalid.error);
  const url = new URL(`http://kv/${encodeURIComponent(key)}`);
  const headers = new Headers();
  const put = request.method === "PUT";
  if (put && request.headers.has(kvMetadata)) {
    try {
      headers.set(kvMetadata, asciiJson(JSON.parse(request.headers.get(kvMetadata))));
    } catch {
      return problem(400, "invalid KV metadata JSON");
    }
  }
  const options = put ? ["expiration", "expiration_ttl"] : ["cache_ttl"];
  for (const name of options) {
    if (!params.has(name)) continue;
    if (!/^\d+$/.test(params.get(name))) return problem(400, `invalid ${name}`);
    url.searchParams.set(name, params.get(name));
  }
  return kvReply(
    await fetcher.fetch(url, {
      method: request.method,
      headers,
      body: put ? request.body : null,
    }),
    request.method !== "GET",
  );
}

// Protocol JSON carried in an HTTP header must be ASCII, including Unicode keys.
function asciiJson(value) {
  return JSON.stringify(value).replace(
    /[^\x20-\x7e]/g,
    (c) => `\\u${c.charCodeAt(0).toString(16).padStart(4, "0")}`,
  );
}

async function r2Write(fetcher, op, body, length, ctx) {
  const prefix = encoder.encode(JSON.stringify(op));
  const headers = { [r2MetadataSize]: String(prefix.length) };
  if (!length) return fetcher.fetch("http://r2/", { method: "PUT", headers, body: prefix });
  const stream = new FixedLengthStream(prefix.length + length);
  const writer = stream.writable.getWriter();
  // Drive the prefix and the caller's bytes concurrently with the proxy fetch.
  ctx.waitUntil(
    (async () => {
      try {
        await writer.write(prefix);
      } finally {
        writer.releaseLock();
      }
      await body.pipeTo(stream.writable);
    })().catch(() => {}),
  );
  return fetcher.fetch("http://r2/", { method: "PUT", headers, body: stream.readable });
}

// Strip the R2 metadata prefix without collecting the object payload.
async function r2ReadObject(response, head) {
  const size = Number(response.headers.get(r2MetadataSize));
  if (!response.body || !Number.isSafeInteger(size) || size < 1 || size > 1024 * 1024) {
    return problem(502, "invalid R2 metadata frame");
  }
  const reader = response.body.getReader();
  const prefix = new Uint8Array(size);
  let offset = 0;
  let remainder;
  while (offset < size) {
    const { value, done } = await reader.read();
    if (done) return problem(502, "truncated R2 metadata frame");
    const count = Math.min(value.length, size - offset);
    prefix.set(value.subarray(0, count), offset);
    offset += count;
    remainder = value.subarray(count);
  }
  const metadata = JSON.parse(new TextDecoder().decode(prefix));
  const headers = new Headers();
  headers.set("etag", `"${metadata.etag}"`);
  headers.set("last-modified", new Date(metadata.uploaded).toUTCString());
  headers.set("content-length", String(metadata.range?.length ?? metadata.size));
  for (const [field, header] of [
    ["contentType", "content-type"],
    ["contentLanguage", "content-language"],
    ["contentDisposition", "content-disposition"],
    ["contentEncoding", "content-encoding"],
    ["cacheControl", "cache-control"],
  ]) {
    if (metadata.httpFields?.[field] !== undefined) headers.set(header, metadata.httpFields[field]);
  }
  if (metadata.range) {
    const { offset, length } = metadata.range;
    headers.set("content-range", `bytes ${offset}-${offset + length - 1}/${metadata.size}`);
  }
  if (head) {
    await reader.cancel();
    return new Response(null, { headers });
  }
  const body = new ReadableStream({
    async pull(controller) {
      if (remainder?.length) {
        controller.enqueue(remainder);
        remainder = null;
        return;
      }
      const { value, done } = await reader.read();
      if (done) controller.close();
      else controller.enqueue(value);
    },
    cancel(reason) {
      return reader.cancel(reason);
    },
  });
  return new Response(body, {
    headers,
    status: metadata.range ? 206 : 200,
    encodeBody: "manual",
  });
}

/**
 * Serve an operation using the App Config's bucket-specific R2 proxy binding.
 */
export async function r2(fetcher, request, route, params, ctx) {
  const op = { version: 1 };
  let response;
  const object = /^objects\/([^/]+)$/.exec(route);
  if (object && ["GET", "HEAD", "PUT", "DELETE"].includes(request.method)) {
    op.method = request.method.toLowerCase();
    op.object = decodeURIComponent(object[1]);
    if (op.method === "get" && request.headers.has("range"))
      op.rangeHeader = request.headers.get("range");
    if (op.method === "put" && request.headers.has("content-type")) {
      op.httpFields = { contentType: request.headers.get("content-type") };
    }
  } else if (route === "list" && request.method === "GET") {
    op.method = "list";
    for (const key of ["prefix", "cursor", "delimiter", "startAfter"]) {
      if (params.has(key)) op[key] = params.get(key);
    }
    if (params.has("limit")) {
      op.limit = Number(params.get("limit"));
      if (!Number.isSafeInteger(op.limit) || op.limit < 1)
        return problem(400, "invalid list limit");
    }
  } else if (route === "multi-delete" && request.method === "POST") {
    op.method = "delete";
    let keys;
    try {
      keys = (await request.json())?.keys;
    } catch {
      return problem(400, "invalid R2 multi-delete JSON");
    }
    if (
      !Array.isArray(keys) ||
      keys.length < 1 ||
      keys.length > 1000 ||
      keys.some((key) => typeof key !== "string")
    ) {
      return problem(400, "expected a keys array with 1 to 1000 strings");
    }
    op.objects = keys;
  } else {
    return problem(404, "unknown R2 operation");
  }
  if (op.method === "put" || op.method === "delete") {
    const length = op.method === "put" ? Number(request.headers.get("content-length")) : 0;
    response = await r2Write(fetcher, op, request.body, length, ctx);
  } else {
    response = await fetcher.fetch("http://r2/", { headers: { "CF-R2-Request": asciiJson(op) } });
  }
  if (!response.ok) {
    await response.body?.cancel();
    const detail = JSON.parse(response.headers.get("CF-R2-Error") ?? "null");
    return problem(response.status, detail?.message ?? "R2 operation failed");
  }
  if (op.method === "get" || op.method === "head")
    return r2ReadObject(response, op.method === "head");
  if (op.method === "list")
    return new Response(response.body, { headers: { "content-type": "application/json" } });
  return response;
}
