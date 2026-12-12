// Keep the Access V1 verifier in sync with the celld-only Alchemy router
// until that provider is retired. Neither runtime resolves policy references.
const ACCESS_CAP = "organism.dev/cap/access";
const ACCESS_VERSION = 1;
const ACCESS_SLUG = /^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/;
const DNS_LABEL = /^[a-zA-Z0-9](?:[a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?$/;
const EMAIL_ATOM = /^[a-zA-Z0-9!#$%&'*+/=?^_`{|}~-]+$/;
const isObject = (value) => value !== null && typeof value === "object" && !Array.isArray(value);
const hasKeys = (value, ...keys) =>
  isObject(value) &&
  Object.keys(value).length === keys.length &&
  keys.every((key) => Object.hasOwn(value, key));
const invalidAccess = () => {
  throw new Error("invalid Worker Access data");
};
const isSlug = (slug) => typeof slug === "string" && ACCESS_SLUG.test(slug);
const domainOf = (domain) =>
  domain.length <= 253 && domain.split(".").every((label) => DNS_LABEL.test(label))
    ? domain.toLowerCase()
    : undefined;
const emailOf = (login) => {
  if (login.length > 254 || login.startsWith("=?")) return;
  const [local, domain, extra] = login.split("@");
  if (
    !local ||
    !domain ||
    extra !== undefined ||
    local.length > 64 ||
    !local.split(".").every((part) => EMAIL_ATOM.test(part))
  )
    return;
  const canonical = domainOf(domain);
  if (canonical !== undefined) return local + "@" + canonical;
};

// JSON.parse checks the grammar. Check object keys separately; otherwise it
// would silently take the last value of a duplicated grant or predicate key.
const strictJSON = (raw) => {
  if (typeof raw !== "string") return invalidAccess();
  const data = JSON.parse(raw);
  const tokens = raw.match(/"(?:\\[\s\S]|[^"\\])*"|[{}\[\]:]/g) ?? [];
  const objects = [];
  for (let i = 0; i < tokens.length; i++) {
    const token = tokens[i];
    if (token === "{") objects.push(new Set());
    else if (token === "}") objects.pop();
    else if (token[0] === '"' && tokens[i + 1] === ":") {
      const key = JSON.parse(token);
      const keys = objects.at(-1);
      if (keys.has(key)) return invalidAccess();
      keys.add(key);
    }
  }
  return data;
};

const validPredicate = (rule) => {
  switch (rule?.kind) {
    case "everyone":
      return hasKeys(rule, "kind");
    case "group":
      return hasKeys(rule, "kind", "clause") && validClause(rule.clause);
    case "email":
      return (
        hasKeys(rule, "kind", "value") &&
        typeof rule.value === "string" &&
        emailOf(rule.value) === rule.value
      );
    case "emailDomain":
      return (
        hasKeys(rule, "kind", "value") &&
        typeof rule.value === "string" &&
        domainOf(rule.value) === rule.value
      );
    case "capGroup":
    case "capService":
      return hasKeys(rule, "kind", "value") && isSlug(rule.value);
    default:
      return false;
  }
};
const validClause = (clause) =>
  hasKeys(clause, "include", "require", "exclude") &&
  Array.isArray(clause.include) &&
  clause.include.length > 0 &&
  clause.include.every(validPredicate) &&
  Array.isArray(clause.require) &&
  clause.require.every(validPredicate) &&
  Array.isArray(clause.exclude) &&
  clause.exclude.every(validPredicate);

const readAccessTable = (raw, routes) => {
  const data = strictJSON(raw);
  if (
    !hasKeys(data, "version", "app", "bindings") ||
    data.version !== ACCESS_VERSION ||
    !isSlug(data.app) ||
    !isObject(data.bindings)
  )
    return invalidAccess();
  const bindings = new Map();
  const scripts = new Set();
  for (const [binding, entry] of Object.entries(data.bindings)) {
    if (!hasKeys(entry, "script", "policy") || !isSlug(entry.script) || scripts.has(entry.script))
      return invalidAccess();
    scripts.add(entry.script);
    const policy = entry.policy === null ? null : strictJSON(entry.policy);
    if (
      policy !== null &&
      (!hasKeys(policy, "version", "policies") ||
        policy.version !== ACCESS_VERSION ||
        !Array.isArray(policy.policies) ||
        !policy.policies.length ||
        !policy.policies.every(validClause))
    )
      return invalidAccess();
    // An encoded string "null" is not an explicit ungated entry.
    if (policy === null && entry.policy !== null) return invalidAccess();
    bindings.set(binding, { script: entry.script, policy });
  }
  if (
    !isObject(routes) ||
    !bindings.has(routes.defaultScript) ||
    !isObject(routes.services) ||
    (routes.hostnames !== undefined && !isObject(routes.hostnames)) ||
    [...Object.values(routes.services), ...Object.values(routes.hostnames ?? {})].some(
      (binding) => !bindings.has(binding),
    )
  )
    return invalidAccess();
  return { app: data.app, bindings };
};

const principalOf = (headers, app, script) => {
  if (headers.has("Tailscale-Funnel-Request")) return;
  const login = headers.get("Tailscale-User-Login");
  const email = login === null ? undefined : emailOf(login);
  if (login !== null && email === undefined) return;
  const groups = new Set();
  const services = new Set();
  const raw = headers.get("Tailscale-App-Capabilities");
  if (raw !== null) {
    if (raw.length > 8192 || !/^[\x20-\x7e]+$/.test(raw)) return;
    const caps = strictJSON(raw);
    if (!isObject(caps)) return;
    if (Object.keys(caps).length > 0) {
      if (!hasKeys(caps, ACCESS_CAP) || !Array.isArray(caps[ACCESS_CAP])) return;
      for (const grant of caps[ACCESS_CAP]) {
        const group = hasKeys(grant, "v", "app", "worker", "group") && isSlug(grant.group);
        const service = hasKeys(grant, "v", "app", "worker", "service") && isSlug(grant.service);
        if (
          (!group && !service) ||
          grant.v !== ACCESS_VERSION ||
          !isSlug(grant.app) ||
          !isSlug(grant.worker)
        )
          return;
        if (grant.app !== app || grant.worker !== script) continue;
        if (group) groups.add(grant.group);
        else services.add(grant.service);
      }
    }
  }
  return email === undefined && services.size === 0
    ? undefined
    : { login, email, groups, services };
};

const matches = (clause, principal) => {
  const match = (rule) => {
    switch (rule.kind) {
      case "everyone":
        return true;
      case "email":
        return principal.email === rule.value;
      case "emailDomain":
        return principal.email?.split("@")[1] === rule.value;
      case "capGroup":
        return principal.groups.has(rule.value);
      case "capService":
        return principal.services.has(rule.value);
      case "group":
        return matches(rule.clause, principal);
      default:
        return invalidAccess();
    }
  };
  return clause.include.some(match) && clause.require.every(match) && !clause.exclude.some(match);
};

const hostOf = (request) =>
  (request.headers.get("Host") ?? new URL(request.url).host)
    .toLowerCase()
    .replace(/:[0-9]*$/, "")
    .replace(/\.$/, "");

const denied = () => new Response(null, { status: 403, headers: { "Cache-Control": "no-store" } });
const tooLarge = () => new Response(null, { status: 413 });
const emailHeader = "Cf-Access-Authenticated-User-Email";
const jwtHeader = "Cf-Access-Jwt-Assertion";

// workerd's HTTP framing bounds a Content-Length body; without a length we
// must count to EOF before dispatch, even if the destination ignores its body.
// Retain chunks only up to the limit and replay without a second full copy.
const countBody = async (body, limit) => {
  const reader = body.getReader();
  const chunks = [];
  let remaining = limit;
  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      remaining -= value.byteLength;
      if (remaining < 0) {
        await reader.cancel().catch(() => {});
        return null;
      }
      chunks.push(value);
    }
  } finally {
    reader.releaseLock();
  }
  let index = 0;
  return new ReadableStream({
    pull(controller) {
      if (index === chunks.length) return controller.close();
      controller.enqueue(chunks[index]);
      chunks[index++] = undefined;
    },
  });
};

let routes, accessTable;
export default {
  async fetch(request, env) {
    let target, login;
    try {
      routes ??= strictJSON(env.ROUTES);
      accessTable ??= readAccessTable(env.ACCESS, routes);
      const host = hostOf(request);
      const label = host.split(".")[0];
      const binding = Object.hasOwn(routes.hostnames, host)
        ? routes.hostnames[host]
        : Object.hasOwn(routes.services, label)
          ? routes.services[label]
          : routes.defaultScript;
      target = env[binding];
      const entry = accessTable.bindings.get(binding);
      if (entry === undefined || typeof target?.fetch !== "function") return denied();
      if (entry.policy !== null) {
        const principal = principalOf(request.headers, accessTable.app, entry.script);
        if (
          principal === undefined ||
          !entry.policy.policies.some((clause) => matches(clause, principal))
        ) {
          return denied();
        }
        login = principal.login;
      }
    } catch {
      return denied();
    }

    const length = request.headers.get("Content-Length");
    if (length !== null && (!/^\d+$/.test(length) || Number(length) > env.MAX_REQUEST_BODY_BYTES)) {
      return tooLarge();
    }

    let forwarded = request;
    if (length === null && request.body !== null) {
      let body;
      try {
        body = await countBody(request.body, env.MAX_REQUEST_BODY_BYTES);
      } catch {
        return new Response(null, { status: 400 });
      }
      if (body === null) return tooLarge();
      forwarded = new Request(request, { body });
    } else if (
      login != null ||
      request.headers.has(emailHeader) ||
      request.headers.has(jwtHeader)
    ) {
      forwarded = new Request(request);
    }
    if (forwarded !== request) {
      forwarded.headers.delete(emailHeader);
      forwarded.headers.delete(jwtHeader);
      if (login != null) forwarded.headers.set(emailHeader, login);
    }
    return target.fetch(forwarded);
  },
};
