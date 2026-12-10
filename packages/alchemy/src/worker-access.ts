// A closed, JSON-serializable policy. Local Groups are inlined so the router
// never resolves a reference and a Group edit changes each dependent policy.
export const WORKER_ACCESS_VERSION = 1;

export type WorkerAccess = {
  readonly version: typeof WORKER_ACCESS_VERSION;
  readonly policies: readonly AccessClause[];
};

export type AccessClause = {
  readonly include: readonly AccessPredicate[];
  readonly require: readonly AccessPredicate[];
  readonly exclude: readonly AccessPredicate[];
};

export type AccessPredicate =
  | { readonly kind: "everyone" }
  | { readonly kind: "email" | "emailDomain" | "capGroup" | "capService"; readonly value: string }
  | { readonly kind: "group"; readonly clause: AccessClause };

export type LocalAccessResources = {
  readonly policies?: ReadonlyMap<string, unknown>;
  readonly groups?: ReadonlyMap<string, unknown>;
};

type Fields = Record<string, unknown>;

const isFields = (value: unknown): value is Fields => {
  if (typeof value !== "object" || value === null) return false;
  const prototype: unknown = Object.getPrototypeOf(value);
  return prototype === Object.prototype || prototype === null;
};

const DNS_LABEL = /^[a-zA-Z0-9](?:[a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?$/;
const EMAIL_ATOM = /^[a-zA-Z0-9!#$%&'*+/=?^_`{|}~-]+$/;
const ACCESS_SLUG = /^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/;

const normalizeDomain = (domain: string): string | undefined =>
  domain.length <= 253 && domain.split(".").every((label) => DNS_LABEL.test(label))
    ? domain.toLowerCase()
    : undefined;

// V1 deliberately admits only ASCII dot-atom logins, not arbitrary Serve
// profile data, quoted local parts or RFC 2047-encoded identity headers.
export const normalizeAccessEmail = (login: string): string | undefined => {
  if (login.length > 254 || login.startsWith("=?")) return undefined;
  const [local, domain, extra] = login.split("@");
  if (!local || !domain || extra !== undefined || local.length > 64) return undefined;
  if (!local.split(".").every((part) => EMAIL_ATOM.test(part))) return undefined;
  const canonical = normalizeDomain(domain);
  return canonical === undefined ? undefined : `${local}@${canonical}`;
};

export const isAccessSlug = (slug: string): boolean => ACCESS_SLUG.test(slug);

const parameters = {
  email: "email",
  emailDomain: "domain",
  group: "id",
  serviceToken: "tokenId",
} as const;
type Selector = keyof typeof parameters;
const isSelector = (key: string): key is Selector => Object.hasOwn(parameters, key);

const diagnostics = (fqn: string) => {
  const invalid = (path: string, reason: string): never => {
    throw new Error(`Worker ${fqn}: invalid Access ${path}: ${reason} on organism`);
  };
  const unsupported = (path: string, key: string): never => {
    throw new Error(`Worker ${fqn}: unsupported Access ${path} '${key}' on organism`);
  };
  const fields = (value: unknown, path: string, allowed?: readonly string[]): Fields => {
    if (!isFields(value)) return invalid(path, "expected an object");
    if (allowed) {
      for (const key of Object.keys(value)) {
        if (!allowed.includes(key)) unsupported(path, key);
      }
    }
    return value;
  };
  const list = (value: unknown, path: string, nonempty: boolean): unknown[] => {
    if (!Array.isArray(value) || (nonempty && value.length === 0)) {
      return invalid(path, nonempty ? "expected a nonempty list" : "expected a list");
    }
    return Array.from(value);
  };
  const string = (value: unknown, path: string): string =>
    typeof value === "string" && value.length > 0
      ? value
      : invalid(path, "expected a nonempty string");
  return { invalid, unsupported, fields, list, string };
};

type ReadList = (value: unknown, path: string, nonempty: boolean) => unknown[];
const readClause = (
  object: Fields,
  path: string,
  list: ReadList,
  predicate: (value: unknown, path: string) => AccessPredicate,
  optional: boolean,
): AccessClause => {
  const read = (key: keyof AccessClause) => {
    const value = object[key];
    if (optional && key !== "include" && value === undefined) return [];
    return list(value, `${path}.${key}`, key === "include").map((entry, index) =>
      predicate(entry, `${path}.${key}[${index}]`),
    );
  };
  return { include: read("include"), require: read("require"), exclude: read("exclude") };
};

const clauseKeys = ["include", "require", "exclude"];

/** Compile stock Worker Access props without consulting any external service. */
export const compileWorkerAccess = (
  fqn: string,
  input: unknown,
  resources: LocalAccessResources = {},
): WorkerAccess | undefined => {
  if (input === undefined) return undefined;
  const { invalid, unsupported, fields, list, string } = diagnostics(fqn);
  const app = fields(input, "access", ["name", "policies"]);
  if (app.name !== undefined) string(app.name, "name");

  const rule = (input: unknown, path: string, chain: readonly string[]): AccessPredicate => {
    const shorthand = chain.length === 0;
    if (typeof input === "string" && shorthand) {
      return input === "everyone" ? { kind: "everyone" } : unsupported(path, input);
    }
    const object = fields(input, path);
    const keys = Object.keys(object);
    if (keys.length !== 1) return invalid(path, "expected exactly one selector");
    const key = keys[0]!;
    const payload = object[key];
    if (key === "everyone") {
      fields(payload, path, []);
      return { kind: key };
    }
    if (!isSelector(key)) return unsupported(path, key);
    const parameter = parameters[key];
    const raw =
      shorthand && typeof payload === "string"
        ? payload
        : fields(payload, path, [parameter])[parameter];
    const value = string(raw, path);
    switch (key) {
      case "email":
      case "emailDomain": {
        const canonical = key === "email" ? normalizeAccessEmail(value) : normalizeDomain(value);
        return canonical === undefined
          ? invalid(path, `expected an ASCII ${key}`)
          : { kind: key, value: canonical };
      }
      case "serviceToken": {
        const slug = value.slice("cap-service:".length);
        return value.startsWith("cap-service:") && isAccessSlug(slug)
          ? { kind: "capService", value: slug }
          : invalid(path, "expected a cap-service:<slug> ID");
      }
      case "group": {
        if (value.startsWith("cap-group:")) {
          const slug = value.slice("cap-group:".length);
          return isAccessSlug(slug)
            ? { kind: "capGroup", value: slug }
            : invalid(path, "invalid cap-group:<slug> ID");
        }
        const next = [...chain, value];
        const reference = next.join(" -> ");
        if (chain.includes(value)) return invalid(path, `Group cycle ${reference}`);
        if (!resources.groups?.has(value)) return invalid(path, `unknown local Group ${reference}`);
        const groupPath = `${path} (Group ${value})`;
        const group = fields(resources.groups.get(value), groupPath, ["name", ...clauseKeys]);
        if (group.name !== undefined) string(group.name, `${groupPath}.name`);
        return {
          kind: "group",
          clause: readClause(group, groupPath, list, (entry, at) => rule(entry, at, next), true),
        };
      }
    }
  };

  const policy = (value: unknown, path: string): AccessClause => {
    let props: unknown = value;
    let id: string | undefined;
    if (typeof value === "string") {
      id = string(value, path);
    } else {
      const object = fields(value, path);
      if (Object.hasOwn(object, "policyId") || Object.hasOwn(object, "id")) {
        const key = Object.hasOwn(object, "policyId") ? "policyId" : "id";
        fields(object, path, [key]);
        id = string(object[key], path);
      }
    }
    if (id !== undefined) {
      if (!resources.policies?.has(id)) return invalid(path, `unknown local Policy ${id}`);
      props = resources.policies.get(id);
      path = `${path} (Policy ${id})`;
    }
    const object = fields(props, path, ["name", "decision", ...clauseKeys]);
    if (object.name !== undefined) string(object.name, `${path}.name`);
    if (object.decision !== "allow") {
      return typeof object.decision === "string"
        ? unsupported(`${path}.decision`, object.decision)
        : invalid(`${path}.decision`, "expected 'allow'");
    }
    return readClause(object, path, list, (entry, at) => rule(entry, at, []), true);
  };

  return {
    version: WORKER_ACCESS_VERSION,
    policies: list(app.policies, "policies", true).map((entry, index) =>
      policy(entry, `policies[${index}]`),
    ),
  };
};

/** Validate the closed IR after it crosses a serialization boundary. */
export const readWorkerAccess = (fqn: string, input: unknown): WorkerAccess => {
  const { invalid, fields, list, string } = diagnostics(fqn);
  const object = fields(input, "IR", ["version", "policies"]);
  if (object.version !== WORKER_ACCESS_VERSION) return invalid("IR.version", "unsupported version");
  const clause = (value: unknown, path: string): AccessClause =>
    readClause(fields(value, path, clauseKeys), path, list, predicate, false);
  const predicate = (value: unknown, path: string): AccessPredicate => {
    const object = fields(value, path);
    const kind = object.kind;
    switch (kind) {
      case "everyone":
        fields(object, path, ["kind"]);
        return { kind };
      case "group":
        fields(object, path, ["kind", "clause"]);
        return { kind, clause: clause(object.clause, `${path}.clause`) };
      case "email":
      case "emailDomain":
      case "capGroup":
      case "capService": {
        fields(object, path, ["kind", "value"]);
        const value = string(object.value, path);
        const valid =
          kind === "email"
            ? normalizeAccessEmail(value) === value
            : kind === "emailDomain"
              ? normalizeDomain(value) === value
              : isAccessSlug(value);
        return valid ? { kind, value } : invalid(path, `invalid ${kind} value`);
      }
      default:
        return invalid(path, "unknown IR selector");
    }
  };
  return {
    version: WORKER_ACCESS_VERSION,
    policies: list(object.policies, "IR.policies", true).map((entry, index) =>
      clause(entry, `IR.policies[${index}]`),
    ),
  };
};

// The App Router is an import-free Worker. Keep the runtime verifier next
// to the compiler, sharing identity syntax. Nothing downstream evaluates
// Access again, including member Worker service bindings and cron calls.
export const WORKER_ACCESS_RUNTIME = String.raw`
const ACCESS_CAP = "organism.dev/cap/access";
const ACCESS_VERSION = ${WORKER_ACCESS_VERSION};
const ACCESS_SLUG = ${ACCESS_SLUG};
const DNS_LABEL = ${DNS_LABEL};
const EMAIL_ATOM = ${EMAIL_ATOM};
const isObject = (value) => value !== null && typeof value === "object" && !Array.isArray(value);
const hasKeys = (value, ...keys) => isObject(value) && Object.keys(value).length === keys.length
  && keys.every((key) => Object.hasOwn(value, key));
const invalidAccess = () => { throw new Error("invalid Worker Access data"); };
const isSlug = (slug) => typeof slug === "string" && ACCESS_SLUG.test(slug);
const domainOf = (domain) => domain.length <= 253 && domain.split(".").every((label) => DNS_LABEL.test(label))
  ? domain.toLowerCase() : undefined;
const emailOf = (login) => {
  if (login.length > 254 || login.startsWith("=?")) return;
  const [local, domain, extra] = login.split("@");
  if (!local || !domain || extra !== undefined || local.length > 64
    || !local.split(".").every((part) => EMAIL_ATOM.test(part))) return;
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
    case "everyone": return hasKeys(rule, "kind");
    case "group": return hasKeys(rule, "kind", "clause") && validClause(rule.clause);
    case "email": return hasKeys(rule, "kind", "value") && typeof rule.value === "string" && emailOf(rule.value) === rule.value;
    case "emailDomain": return hasKeys(rule, "kind", "value") && typeof rule.value === "string" && domainOf(rule.value) === rule.value;
    case "capGroup":
    case "capService": return hasKeys(rule, "kind", "value") && isSlug(rule.value);
    default: return false;
  }
};
const validClause = (clause) => hasKeys(clause, "include", "require", "exclude")
  && Array.isArray(clause.include) && clause.include.length > 0
  && clause.include.every(validPredicate)
  && Array.isArray(clause.require) && clause.require.every(validPredicate)
  && Array.isArray(clause.exclude) && clause.exclude.every(validPredicate);

const readAccessTable = (raw, routes) => {
  const data = strictJSON(raw);
  if (!hasKeys(data, "version", "app", "bindings") || data.version !== ACCESS_VERSION
    || !isSlug(data.app) || !isObject(data.bindings)) return invalidAccess();
  const bindings = new Map();
  const scripts = new Set();
  for (const [binding, entry] of Object.entries(data.bindings)) {
    if (!hasKeys(entry, "script", "policy") || !isSlug(entry.script) || scripts.has(entry.script)) return invalidAccess();
    scripts.add(entry.script);
    const policy = entry.policy === null ? null : strictJSON(entry.policy);
    if (policy !== null && (!hasKeys(policy, "version", "policies") || policy.version !== ACCESS_VERSION
      || !Array.isArray(policy.policies) || !policy.policies.length || !policy.policies.every(validClause))) return invalidAccess();
    // An encoded string "null" is not an explicit ungated entry.
    if (policy === null && entry.policy !== null) return invalidAccess();
    bindings.set(binding, { script: entry.script, policy });
  }
  if (!isObject(routes) || !bindings.has(routes.defaultScript) || !isObject(routes.services)
    || (routes.hostnames !== undefined && !isObject(routes.hostnames))
    || [...Object.values(routes.services), ...Object.values(routes.hostnames ?? {})].some((binding) => !bindings.has(binding))) return invalidAccess();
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
        if ((!group && !service) || grant.v !== ACCESS_VERSION || !isSlug(grant.app) || !isSlug(grant.worker)) return;
        if (grant.app !== app || grant.worker !== script) continue;
        if (group) groups.add(grant.group);
        else services.add(grant.service);
      }
    }
  }
  return email === undefined && services.size === 0 ? undefined : { login, email, groups, services };
};

const matches = (clause, principal) => {
  const match = (rule) => {
    switch (rule.kind) {
      case "everyone": return true;
      case "email": return principal.email === rule.value;
      case "emailDomain": return principal.email?.split("@")[1] === rule.value;
      case "capGroup": return principal.groups.has(rule.value);
      case "capService": return principal.services.has(rule.value);
      case "group": return matches(rule.clause, principal);
      default: return invalidAccess();
    }
  };
  return clause.include.some(match) && clause.require.every(match) && !clause.exclude.some(match);
};
`;
