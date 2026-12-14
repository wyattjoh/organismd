// Private workerd R2 HTTP protocol endpoint (r2-api.capnp, r2-rpc.c++).
const encoder = new TextEncoder();
const decoder = new TextDecoder("utf-8", { fatal: true });
const metadataSize = "CF-R2-Metadata-Size";
const metadataHeader = "x-amz-meta-r2";
const httpFields = {
  contentType: "content-type",
  contentLanguage: "content-language",
  contentDisposition: "content-disposition",
  contentEncoding: "content-encoding",
  cacheControl: "cache-control",
};

function r2Error(status, v4code, message, metadata) {
  const headers = { "CF-R2-Error": JSON.stringify({ version: 1, v4code, message }) };
  const bytes = metadata && encoder.encode(JSON.stringify(metadata));
  if (bytes) headers[metadataSize] = String(bytes.length);
  return new Response(bytes ?? null, { status, headers });
}

class InvalidRequest extends Error {}

const awsEncode = (value) =>
  encodeURIComponent(value).replace(
    /[!'()*]/g,
    (c) => `%${c.charCodeAt(0).toString(16).toUpperCase()}`,
  );
const awsPath = (value) => value.split("/").map(awsEncode).join("/");
const hex = (bytes) =>
  Array.from(new Uint8Array(bytes), (byte) => byte.toString(16).padStart(2, "0")).join("");
const quoteEtag = (value) => `"${value}"`;
const bareEtag = (value) => (value ?? "").replace(/^"|"$/g, "");

async function hmac(secret, value) {
  const key = await crypto.subtle.importKey(
    "raw",
    secret,
    { name: "HMAC", hash: "SHA-256" },
    false,
    ["sign"],
  );
  return crypto.subtle.sign("HMAC", key, encoder.encode(value));
}

// No request-controlled authority, redirects, or inherited headers. The Config
// also routes every outbound fetch from this Worker to the one ExternalServer.
async function credentials(env) {
  const response = await env.CREDENTIALS.fetch("http://credentials/aws-credentials");
  if (!response.ok) throw new Error(`storage credentials unreadable: ${response.status}`);
  const values = {};
  for (const line of (await response.text()).split("\n")) {
    const at = line.indexOf("=");
    if (at > 0) values[line.slice(0, at).trim()] = line.slice(at + 1).trim();
  }
  return {
    accessKey: values.AWS_ACCESS_KEY_ID,
    secretKey: values.AWS_SECRET_ACCESS_KEY,
    sessionToken: values.AWS_SESSION_TOKEN,
  };
}

async function s3(env, method, key, params = {}, attributes, body = null) {
  const creds = await credentials(env);
  const headers = new Headers(attributes);
  const path = `/${awsEncode(env.BUCKET)}${key === null ? "" : `/${awsPath(key)}`}`;
  const query = Object.entries(params)
    .map(([k, v]) => [awsEncode(k), awsEncode(String(v))])
    .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))
    .map(([k, v]) => `${k}=${v}`)
    .join("&");
  const timestamp = new Date().toISOString().replace(/[:-]|\.\d{3}/g, "");
  const date = timestamp.slice(0, 8);
  const scope = `${date}/${env.REGION}/s3/aws4_request`;
  headers.set("host", new URL(env.ORIGIN).host);
  headers.set("x-amz-date", timestamp);
  headers.set("x-amz-content-sha256", "UNSIGNED-PAYLOAD");
  if (creds.sessionToken) headers.set("x-amz-security-token", creds.sessionToken);
  const names = [...headers.keys()].sort();
  const canonicalHeaders = names
    .map(
      (name) =>
        `${name}:${headers
          .get(name)
          .trim()
          .replace(/[\t ]+/g, " ")}\n`,
    )
    .join("");
  const signed = names.join(";");
  const canonical = [method, path, query, canonicalHeaders, signed, "UNSIGNED-PAYLOAD"].join("\n");
  const hash = hex(await crypto.subtle.digest("SHA-256", encoder.encode(canonical)));
  const dayKey = await hmac(encoder.encode(`AWS4${creds.secretKey}`), date);
  const regionKey = await hmac(dayKey, env.REGION);
  const serviceKey = await hmac(regionKey, "s3");
  const signingKey = await hmac(serviceKey, "aws4_request");
  const signature = hex(
    await hmac(signingKey, `AWS4-HMAC-SHA256\n${timestamp}\n${scope}\n${hash}`),
  );
  headers.set(
    "authorization",
    `AWS4-HMAC-SHA256 Credential=${creds.accessKey}/${scope}, SignedHeaders=${signed}, Signature=${signature}`,
  );
  const send = (outboundBody) =>
    fetch(`${env.ORIGIN}${path}${query ? `?${query}` : ""}`, {
      method,
      headers,
      body: outboundBody,
      redirect: "manual",
      encodeResponseBody: "manual",
    });
  if (body instanceof ReadableStream) {
    const stream = new FixedLengthStream(Number(headers.get("content-length")));
    const [response] = await Promise.all([send(stream.readable), body.pipeTo(stream.writable)]);
    return response;
  }
  return send(body);
}

function objectKey(root, key) {
  // Workerd URL parsing resolves dot segments, and SeaweedFS collapses
  // repeated slashes. Reject rather than operating on an aliased raw key.
  if (
    typeof key !== "string" ||
    key.length === 0 ||
    encoder.encode(key).length > 1024 ||
    key.startsWith("/") ||
    key.includes("//") ||
    /[\x00-\x08\x0b\x0c\x0e-\x1f\ufffe\uffff]/.test(key) ||
    key.split("/").some((part) => part === "." || part === "..")
  ) {
    throw new InvalidRequest();
  }
  return root + key;
}

// Keep the envelope ASCII for HTTP without changing any custom metadata's
// Unicode spelling. This is JSON, not an additional encoding or per-key header.
function asciiJson(value) {
  return JSON.stringify(value).replace(
    /[^\x20-\x7e]/g,
    (c) => `\\u${c.charCodeAt(0).toString(16).padStart(4, "0")}`,
  );
}

function writeMetadata(op) {
  // Stamp the version when its metadata is written. For multipart that is
  // initiation: neither S3's completion HTTP Date nor a later HEAD proves
  // the commit timestamp of this exact version.
  const uploaded = Date.now();
  const envelope = {
    version: crypto.randomUUID(),
    uploaded,
    customMetadata: Object.fromEntries((op.customFields ?? []).map(({ k, v }) => [k, v])),
    cacheExpiry: op.httpFields?.cacheExpiry,
  };
  const headers = new Headers();
  for (const [field, header] of Object.entries(httpFields)) {
    if (op.httpFields?.[field] !== undefined) headers.set(header, op.httpFields[field]);
  }
  if (op.md5) {
    headers.set("content-md5", op.md5);
    envelope.md5 = hex(Uint8Array.from(atob(op.md5), (c) => c.charCodeAt(0)));
  }
  headers.set(metadataHeader, asciiJson(envelope));
  return headers;
}

function objectMetadata(key, headers) {
  const envelope = JSON.parse(headers.get(metadataHeader) ?? "{}");
  const etag = bareEtag(headers.get("etag"));
  const range = /^bytes (\d+)-(\d+)\/(\d+)$/.exec(headers.get("content-range") ?? "");
  const http = Object.fromEntries(
    Object.entries(httpFields).flatMap(([field, header]) =>
      headers.has(header) ? [[field, headers.get(header)]] : [],
    ),
  );
  return {
    name: key,
    version: envelope.version ?? etag,
    etag,
    size: range ? Number(range[3]) : Number(headers.get("content-length")),
    storageClass: "Standard",
    uploaded: envelope.uploaded ?? (Date.parse(headers.get("last-modified")) || 0),
    httpFields: { ...http, cacheExpiry: envelope.cacheExpiry },
    customFields: Object.entries(envelope.customMetadata ?? {}).map(([k, v]) => ({ k, v })),
    ...(envelope.md5 ? { checksums: { 0: envelope.md5 } } : {}),
    ...(range
      ? { range: { offset: Number(range[1]), length: Number(range[2]) - Number(range[1]) + 1 } }
      : {}),
  };
}

// Read only the metadata prefix of a write, forwarding the remaining bytes as
// a known-length stream. Workerd requires a known size for its upload stream.
async function readOperation(request) {
  if (request.method === "GET") {
    return { op: JSON.parse(request.headers.get("CF-R2-Request")), length: 0, body: null };
  }
  if (request.method !== "PUT") throw new InvalidRequest();
  const size = Number(request.headers.get(metadataSize));
  const total = Number(request.headers.get("content-length"));
  if (
    !Number.isSafeInteger(size) ||
    size < 1 ||
    // 1,000 keys of up to 1 KiB can exceed 1 MiB when escaped as protocol JSON.
    size > 8 * 1024 * 1024 ||
    !Number.isSafeInteger(total) ||
    size > total ||
    !request.body
  ) {
    throw new InvalidRequest();
  }
  const reader = request.body.getReader();
  const bytes = new Uint8Array(size);
  let offset = 0;
  let remainder;
  while (offset < size) {
    const { done, value } = await reader.read();
    if (done) throw new InvalidRequest();
    const count = Math.min(size - offset, value.length);
    bytes.set(value.subarray(0, count), offset);
    offset += count;
    remainder = value.subarray(count);
  }
  const op = JSON.parse(decoder.decode(bytes));
  const length = total - size;
  return { op, length, body: length ? streamWithPrefix(remainder, reader) : null };
}

function streamWithPrefix(prefix, reader) {
  return new ReadableStream({
    async pull(controller) {
      const first = prefix;
      prefix = null;
      if (first?.length) {
        controller.enqueue(first);
        return;
      }
      const { done, value } = await reader.read();
      if (done) controller.close();
      else controller.enqueue(value);
    },
    cancel(reason) {
      return reader.cancel(reason);
    },
  });
}

function framed(metadata, response, ctx) {
  const bytes = encoder.encode(JSON.stringify(metadata));
  if (bytes.length > 1024 * 1024) throw new Error();
  const headers = { [metadataSize]: String(bytes.length) };
  if (!response?.body) return new Response(bytes, { headers });
  const body = streamWithPrefix(bytes, response.body.getReader());
  const length = Number(response.headers.get("content-length") ?? NaN);
  if (!Number.isSafeInteger(length) || length < 0 || !Number.isSafeInteger(length + bytes.length)) {
    return new Response(body, { headers });
  }
  // A fixed wire length lets workerd preserve the length of R2ObjectBody.body,
  // including when it is handed directly to another R2.put or uploadPart.
  const stream = new FixedLengthStream(bytes.length + length);
  ctx.waitUntil(body.pipeTo(stream.writable).catch(() => {}));
  return new Response(stream.readable, { headers });
}

function rangeHeader(op) {
  if (op.rangeHeader !== undefined) {
    const header = /^bytes=(\d*)-(\d*)$/i.exec(op.rangeHeader);
    if (
      !header ||
      (!header[1] && !header[2]) ||
      (header[1] && header[2] && BigInt(header[1]) > BigInt(header[2]))
    )
      return undefined;
    return `bytes=${header[1]}-${header[2]}`;
  }
  if (!op.range) return undefined;
  const number = (value) => {
    const n = Number(value);
    if (!Number.isSafeInteger(n) || n < 0) throw new InvalidRequest();
    return n;
  };
  if (op.range.suffix !== undefined) return `bytes=-${number(op.range.suffix)}`;
  const offset = number(op.range.offset ?? 0);
  if (op.range.length === undefined) return `bytes=${offset}-`;
  const length = number(op.range.length);
  const end = offset + length - 1;
  if (!length || !Number.isSafeInteger(end)) throw new InvalidRequest();
  return `bytes=${offset}-${end}`;
}

function meets(conditional, object) {
  const match = (tag) =>
    object !== null && (tag.type === "wildcard" || bareEtag(tag.value) === object.etag);
  const ifMatch = conditional.etagMatches?.length > 0;
  const ifNoneMatch = conditional.etagDoesNotMatch?.length > 0;
  if (ifMatch && !conditional.etagMatches.some((tag) => tag.type !== "weak" && match(tag)))
    return false;
  if (ifNoneMatch && conditional.etagDoesNotMatch.some(match)) return false;
  if (object === null) return true;
  if (conditional.secondsGranularity) {
    const time = Math.floor(object.uploaded / 1000) * 1000;
    // HTTP preconditions specify validator precedence and inclusive If-Unmodified-Since.
    return (
      (ifMatch ||
        conditional.uploadedBefore === undefined ||
        time <= Number(conditional.uploadedBefore)) &&
      (ifNoneMatch ||
        conditional.uploadedAfter === undefined ||
        time > Number(conditional.uploadedAfter))
    );
  }
  return (
    (conditional.uploadedBefore === undefined ||
      object.uploaded < Number(conditional.uploadedBefore)) &&
    (conditional.uploadedAfter === undefined || object.uploaded > Number(conditional.uploadedAfter))
  );
}

const precondition = (object) =>
  r2Error(412, 10031, "The precondition failed", object ?? undefined);

const xmlEntities = {
  "&": "&amp;",
  "<": "&lt;",
  ">": "&gt;",
  '"': "&quot;",
  "'": "&apos;",
  "\r": "&#13;",
};
const escapeXml = (value) => value.replace(/[&<>"'\r]/g, (char) => xmlEntities[char]);
const unescapeXml = (value) =>
  value.replace(/&(#x[\da-f]+|#\d+|amp|lt|gt|quot|apos);/gi, (entity, name) => {
    if (name.startsWith("#x")) return String.fromCodePoint(parseInt(name.slice(2), 16));
    if (name.startsWith("#")) return String.fromCodePoint(Number(name.slice(1)));
    return Object.keys(xmlEntities).find((char) => xmlEntities[char] === entity) ?? entity;
  });
// Only parse fixed S3 response tags; never expand declarations or entities.
const elements = (xml, tag) =>
  [...xml.matchAll(new RegExp(`<${tag}>([\\s\\S]*?)</${tag}>`, "g"))].map((m) => m[1]);
const element = (xml, tag) => {
  const [value] = elements(xml, tag);
  return value === undefined ? undefined : unescapeXml(value);
};

async function readLimited(response, limit) {
  const reader = response.body?.getReader();
  if (!reader) throw new Error();
  const decoder = new TextDecoder("utf-8", { fatal: true });
  let xml = "";
  let length = 0;
  while (true) {
    const { done, value } = await reader.read();
    if (done) break;
    length += value.length;
    if (length > limit) {
      await reader.cancel();
      throw new Error();
    }
    xml += decoder.decode(value, { stream: true });
  }
  return xml + decoder.decode();
}

async function xmlResponse(response, rootTag) {
  const xml = await readLimited(response, 2 * 1024 * 1024);
  if (!new RegExp(`<${rootTag}(?:[ >])`).test(xml) || /<Error(?:[ >])/.test(xml)) throw new Error();
  return xml;
}

async function list(env, root, op) {
  // The R2 protocol caps metadata at 1 MiB (keys and user metadata both count).
  const limit = Math.min(op.limit ?? 100, 100);
  if (limit < 1) throw new InvalidRequest();
  const prefix = root + (op.prefix ?? "");
  const query = { "list-type": 2, "max-keys": limit, "encoding-type": "url", prefix };
  if (op.delimiter) query.delimiter = op.delimiter;
  if (op.cursor) query["continuation-token"] = op.cursor;
  else if (op.startAfter) query["start-after"] = root + op.startAfter;
  const response = await s3(env, "GET", null, query);
  if (!response.ok) return objectError(response);
  const xml = await xmlResponse(response, "ListBucketResult");
  const encodedKeys = element(xml, "EncodingType") === "url";
  // SeaweedFS URL-encodes spaces as '+' and a literal plus as '%2B'.
  const decodeKey = (value) =>
    encodedKeys ? decodeURIComponent(value.replace(/\+/g, "%20")) : value;
  const scoped = (value) => {
    const key = decodeKey(value);
    if (!key.startsWith(prefix)) throw new Error();
    return key.slice(root.length);
  };
  const keys = elements(xml, "Contents").map((entry) => scoped(element(entry, "Key")));
  const delimitedPrefixes = elements(xml, "CommonPrefixes").map((entry) =>
    scoped(element(entry, "Prefix")),
  );
  const objects = [];
  for (let i = 0; i < keys.length; i += 16) {
    const batch = await Promise.all(
      keys.slice(i, i + 16).map(async (name) => {
        const head = await s3(env, "HEAD", objectKey(root, name));
        if (head.status === 404) return null; // Deleted since ListObjectsV2.
        if (!head.ok) throw new Error();
        const object = objectMetadata(name, head.headers);
        if (op.newRuntime && !op.include?.includes(0)) delete object.httpFields;
        if (op.newRuntime && !op.include?.includes(1)) delete object.customFields;
        return object;
      }),
    );
    objects.push(...batch.filter(Boolean));
  }
  const truncated = element(xml, "IsTruncated") === "true";
  const cursor = element(xml, "NextContinuationToken");
  if (truncated && !cursor) throw new Error();
  return framed({ objects, delimitedPrefixes, truncated, cursor });
}

async function deleteObjects(env, root, op) {
  if (!op.objects) {
    const response = await s3(env, "DELETE", objectKey(root, op.object));
    if (!response.ok && response.status !== 404) return objectError(response);
    return new Response(null, { status: 204 });
  }
  if (op.objects.length > 1000) throw new InvalidRequest();
  await deleteKeys(
    env,
    op.objects.map((key) => objectKey(root, key)),
  );
  return new Response(null, { status: 204 });
}

async function deleteKeys(env, keys) {
  const send = async (entries) => {
    const body = encoder.encode(
      `<Delete xmlns="http://s3.amazonaws.com/doc/2006-03-01/">${entries.join("")}<Quiet>true</Quiet></Delete>`,
    );
    const md5 = await crypto.subtle.digest("MD5", body);
    const headers = new Headers({
      "content-type": "application/xml",
      "content-md5": btoa(String.fromCharCode(...new Uint8Array(md5))),
    });
    const response = await s3(env, "POST", null, { delete: "" }, headers, body);
    if (!response.ok) {
      await response.body?.cancel();
      throw new Error();
    }
    await xmlResponse(response, "DeleteResult");
  };
  let entries = [];
  let bytes = 0;
  for (const key of keys) {
    const entry = `<Object><Key>${escapeXml(key)}</Key></Object>`;
    const size = encoder.encode(entry).length;
    if (entries.length >= 1000 || bytes + size > 512 * 1024) {
      await send(entries);
      entries = [];
      bytes = 0;
    }
    entries.push(entry);
    bytes += size;
  }
  if (entries.length) await send(entries);
}

// CompleteMultipartUpload returns an ETag, not the object size or metadata.
// Store receipts outside logical buckets, with the upload in the same App's
// Prefix. Rebuilding from a HEAD on the latest key loses races with writes
// and deletes. Receipts survive Instance restarts and storage-key rotation.
const receiptHash = async (value) =>
  hex(await crypto.subtle.digest("SHA-256", encoder.encode(value)));
const receiptRoot = async (env, key, uploadId) =>
  `${env.APP}/r2-multipart/${await receiptHash(JSON.stringify([key, uploadId]))}/`;
const partReceipt = async (root, part, etag) => `${root}${part}-${await receiptHash(etag)}`;

async function storeReceipt(env, key, value) {
  const response = await s3(
    env,
    "PUT",
    key,
    {},
    new Headers({ "content-type": "application/json" }),
    encoder.encode(JSON.stringify(value)),
  );
  await response.body?.cancel();
  if (!response.ok) throw new Error();
}

async function readReceipt(env, key) {
  const response = await s3(env, "GET", key);
  if (!response.ok) {
    await response.body?.cancel();
    throw new Error();
  }
  return JSON.parse(await readLimited(response, 64 * 1024));
}

async function cleanupReceipts(env, prefix) {
  // Re-list the first page instead of using a cursor into keys we just removed.
  // Cleanup is best-effort; any remaining receipts are confined to the App Prefix.
  for (let page = 0; page < 16; page++) {
    const response = await s3(env, "GET", null, { "list-type": 2, "max-keys": 1000, prefix });
    if (!response.ok) {
      await response.body?.cancel();
      return;
    }
    const xml = await xmlResponse(response, "ListBucketResult");
    const keys = elements(xml, "Contents").map((entry) => element(entry, "Key"));
    if (keys.some((key) => !key?.startsWith(prefix))) return;
    await deleteKeys(env, keys);
    if (element(xml, "IsTruncated") !== "true") return;
  }
}

async function multipart(env, key, op, length, body, ctx) {
  if (op.method === "createMultipartUpload") {
    const metadata = writeMetadata(op);
    const response = await s3(env, "POST", key, { uploads: "" }, metadata);
    if (!response.ok) return objectError(response);
    const xml = await xmlResponse(response, "InitiateMultipartUploadResult");
    const uploadId = element(xml, "UploadId");
    if (!uploadId) throw new Error();
    try {
      const root = await receiptRoot(env, key, uploadId);
      await storeReceipt(env, `${root}metadata`, objectMetadata(op.object, metadata));
    } catch (error) {
      ctx.waitUntil(
        s3(env, "DELETE", key, { uploadId })
          .then((response) => response.body?.cancel())
          .catch(() => {}),
      );
      throw error;
    }
    return Response.json({ uploadId });
  }
  if (typeof op.uploadId !== "string" || !op.uploadId || op.uploadId.length > 4096)
    throw new InvalidRequest();
  const query = { uploadId: op.uploadId };
  const root = await receiptRoot(env, key, op.uploadId);
  if (op.method === "uploadPart") {
    if (!Number.isInteger(op.partNumber) || op.partNumber < 1 || op.partNumber > 10_000) {
      throw new InvalidRequest();
    }
    const response = await s3(
      env,
      "PUT",
      key,
      { ...query, partNumber: op.partNumber },
      new Headers({ "content-length": String(length) }),
      body,
    );
    if (!response.ok) return objectError(response);
    const etag = bareEtag(response.headers.get("etag"));
    if (!etag) throw new Error();
    await storeReceipt(env, await partReceipt(root, op.partNumber, etag), length);
    return Response.json({ etag });
  }
  if (op.method === "abortMultipartUpload") {
    const response = await s3(env, "DELETE", key, query);
    if (!response.ok && response.status !== 404) return objectError(response);
    await response.body?.cancel();
    ctx.waitUntil(cleanupReceipts(env, root).catch(() => {}));
    return new Response(null, { status: 204 });
  }
  if (!op.parts?.length || op.parts.length > 10_000) throw new InvalidRequest();
  const parts = [...op.parts].sort((a, b) => a.part - b.part);
  const entries = parts.map(({ part, etag }, index) => {
    if (
      !Number.isInteger(part) ||
      part < 1 ||
      part > 10_000 ||
      typeof etag !== "string" ||
      !etag ||
      etag.length > 256 ||
      parts[index - 1]?.part === part
    ) {
      throw new InvalidRequest();
    }
    return `<Part><PartNumber>${part}</PartNumber><ETag>${escapeXml(quoteEtag(bareEtag(etag)))}</ETag></Part>`;
  });
  const metadata = await readReceipt(env, `${root}metadata`);
  let size = 0;
  for (let i = 0; i < parts.length; i += 16) {
    const lengths = await Promise.all(
      parts
        .slice(i, i + 16)
        .map(async ({ part, etag }) =>
          readReceipt(env, await partReceipt(root, part, bareEtag(etag))),
        ),
    );
    for (const length of lengths) {
      if (!Number.isSafeInteger(length) || length < 0) throw new Error();
      size += length;
    }
  }
  if (!Number.isSafeInteger(size)) throw new Error();
  const request = encoder.encode(
    `<CompleteMultipartUpload>${entries.join("")}</CompleteMultipartUpload>`,
  );
  const response = await s3(
    env,
    "POST",
    key,
    query,
    new Headers({ "content-type": "application/xml" }),
    request,
  );
  if (!response.ok) return objectError(response);
  const xml = await xmlResponse(response, "CompleteMultipartUploadResult");
  const etag = element(xml, "ETag");
  if (!etag) throw new Error();
  ctx.waitUntil(cleanupReceipts(env, root).catch(() => {}));
  return Response.json({ ...metadata, etag: bareEtag(etag), size });
}

async function dispatch(env, root, { op, length, body }, ctx) {
  if (
    !op ||
    op.version !== 1 ||
    op.ssec ||
    op.storageClass ||
    op.sha1 ||
    op.sha256 ||
    op.sha384 ||
    op.sha512
  ) {
    throw new InvalidRequest();
  }
  if (op.method === "list") return list(env, root, op);
  if (op.method === "delete") return deleteObjects(env, root, op);
  const key = objectKey(root, op.object);
  switch (op.method) {
    case "head":
    case "get": {
      const headers = new Headers();
      const range = rangeHeader(op);
      if (range) headers.set("range", range);
      const checkFirst = op.onlyIf && range;
      for (let attempt = 0; attempt < 4; attempt++) {
        if (checkFirst) {
          // Evaluate the caller's condition before attempting an unsatisfiable range.
          const head = await s3(env, "HEAD", key);
          if (!head.ok) return objectError(head);
          const previous = objectMetadata(op.object, head.headers);
          if (!meets(op.onlyIf, previous)) return precondition(previous);
          headers.set("if-match", quoteEtag(previous.etag));
        }
        const response = await s3(env, op.method === "head" ? "HEAD" : "GET", key, {}, headers);
        if (response.status === 412 && checkFirst) {
          await response.body?.cancel();
          // Our exact ETag guard changed, not necessarily the caller's predicate.
          continue;
        }
        if (!response.ok) return objectError(response);
        const object = objectMetadata(op.object, response.headers);
        if (op.onlyIf && !meets(op.onlyIf, object)) {
          await response.body?.cancel();
          delete object.range;
          return precondition(object);
        }
        return framed(object, response, ctx);
      }
      return r2Error(503, 10001, "The object changed during the read");
    }
    case "put": {
      const headers = writeMetadata(op);
      if (op.onlyIf) {
        const head = await s3(env, "HEAD", key);
        if (!head.ok && head.status !== 404) {
          await body?.pipeTo(new WritableStream());
          return objectError(head);
        }
        const previous = head.ok ? objectMetadata(op.object, head.headers) : null;
        if (!meets(op.onlyIf, previous)) {
          // workerd sends its complete input before it reads the reply.
          await body?.pipeTo(new WritableStream());
          return precondition();
        }
        // Commit against the exact S3 ETag we checked, or create only if still missing.
        if (previous) headers.set("if-match", quoteEtag(previous.etag));
        else headers.set("if-none-match", "*");
      }
      headers.set("content-length", String(length));
      const response = await s3(env, "PUT", key, {}, headers, body);
      if (op.onlyIf && (response.status === 412 || response.status === 409)) {
        await response.body?.cancel();
        const head = await s3(env, "HEAD", key);
        if (!head.ok && head.status !== 404) return objectError(head);
        const latest = head.ok ? objectMetadata(op.object, head.headers) : null;
        // We cannot replay a consumed streaming PUT. Do not claim onlyIf was
        // false if just our internal concurrency guard failed.
        if (!meets(op.onlyIf, latest)) return precondition();
        return r2Error(503, 10001, "The object changed during the write");
      }
      if (!response.ok) return objectError(response);
      headers.set("etag", response.headers.get("etag") ?? "");
      return Response.json(objectMetadata(op.object, headers));
    }
    case "createMultipartUpload":
    case "uploadPart":
    case "completeMultipartUpload":
    case "abortMultipartUpload":
      return multipart(env, key, op, length, body, ctx);
    default:
      throw new InvalidRequest();
  }
}

async function objectError(response) {
  await response.body?.cancel();
  if (response.status === 404) return r2Error(404, 10007, "The object does not exist");
  if (response.status === 416) return r2Error(416, 10039, "The requested range is not satisfiable");
  return r2Error(502, 10001, "The object store refused the operation");
}

/**
 * Handle framed workerd R2 requests for the bucket selected by this binding.
 */
export default {
  async fetch(request, env, ctx) {
    let operation;
    try {
      const bucket = ctx.props?.bucket_name;
      if (
        typeof bucket !== "string" ||
        !bucket ||
        bucket.includes("/") ||
        bucket.includes("\\") ||
        bucket === "." ||
        bucket === ".."
      ) {
        throw new InvalidRequest();
      }
      operation = await readOperation(request);
      return await dispatch(env, `${env.APP}/buckets/${bucket}/`, operation, ctx);
    } catch (error) {
      if (operation?.body && !operation.body.locked) {
        await operation.body.pipeTo(new WritableStream()).catch(() => {});
      }
      // Never surface a store URL, Authorization header, body, or exception.
      return error instanceof InvalidRequest || error instanceof SyntaxError
        ? r2Error(400, 10001, "Invalid or unsupported R2 request")
        : r2Error(502, 10001, "The object store operation failed");
    }
  },
};
