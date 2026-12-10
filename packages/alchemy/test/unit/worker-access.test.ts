import { describe, expect, test } from "bun:test";
import { compileWorkerAccess, readWorkerAccess } from "../../src/worker-access.ts";

const fqn = "Reports/Worker";
const lists = ["include", "require", "exclude"] as const;
const allow = (rule: unknown) => ({ decision: "allow", include: [rule] });
const compile = (rule: unknown, list: (typeof lists)[number] = "include") =>
  compileWorkerAccess(fqn, { policies: [{ ...allow("everyone"), [list]: [rule] }] });

const supported = [
  ["everyone", { everyone: {} }, { kind: "everyone" }],
  [
    { email: "Sam@EXAMPLE.com" },
    { email: { email: "Sam@example.COM" } },
    { kind: "email", value: "Sam@example.com" },
  ],
  [
    { emailDomain: "Example.COM" },
    { emailDomain: { domain: "EXAMPLE.com" } },
    { kind: "emailDomain", value: "example.com" },
  ],
  [
    { group: "cap-group:finance" },
    { group: { id: "cap-group:finance" } },
    { kind: "capGroup", value: "finance" },
  ],
  [
    { serviceToken: "cap-service:ci" },
    { serviceToken: { tokenId: "cap-service:ci" } },
    { kind: "capService", value: "ci" },
  ],
] as const;

const unsupported = [
  "anyValidServiceToken",
  "serviceTokenTag",
  "authContext",
  "authMethod",
  "azureAD",
  "certificate",
  "commonName",
  "geo",
  "devicePosture",
  "emailList",
  "externalEvaluation",
  "githubOrganization",
  "gsuite",
  "loginMethod",
  "ipList",
  "ip",
  "okta",
  "saml",
  "oidc",
  "linkedAppToken",
  "userRiskScore",
  "cloudflareAccountMember",
];

for (const list of lists) {
  describe(list, () => {
    for (const [shorthand, raw, predicate] of supported) {
      test(`${predicate.kind} accepts both stock spellings`, () => {
        const compiled = compile(shorthand, list);
        if (!compiled) throw new Error("expected a compiled policy");
        expect(compiled.policies[0]?.[list]).toEqual([predicate]);
        expect(compile(raw, list)).toEqual(compiled);
        expect(readWorkerAccess(fqn, JSON.parse(JSON.stringify(compiled)))).toEqual(compiled);
      });
    }
    for (const selector of unsupported) {
      test(`refuses ${selector}`, () => {
        const diagnostic = `Worker ${fqn}: unsupported Access policies[0].${list}[0] '${selector}' on organism`;
        expect(() => compile({ [selector]: {} }, list)).toThrow(diagnostic);
        expect(() => compile({ [selector]: "value" }, list)).toThrow(diagnostic);
        expect(() => compile(selector, list)).toThrow(diagnostic);
      });
    }
  });
}

test("absent Access is distinct from an empty or malformed gate", () => {
  expect(compileWorkerAccess(fqn, undefined)).toBeUndefined();
  for (const input of [
    null,
    false,
    {},
    { policies: [] },
    { policies: [null] },
    { policies: [{ decision: "allow", include: [] }] },
  ]) {
    expect(() => compileWorkerAccess(fqn, input)).toThrow(`Worker ${fqn}: invalid Access`);
  }
  expect(() =>
    compileWorkerAccess(fqn, { policies: [{ ...allow("everyone"), exclude: null }] }),
  ).toThrow("policies[0].exclude");
  expect(() => compileWorkerAccess(fqn, { policies: [allow(undefined)] })).toThrow(
    "policies[0].include[0]",
  );
});

test("rejects unknown selectors and validates complete payloads, even under negation", () => {
  expect(() => compile({ emailDoman: { domain: "example.com" } }, "exclude")).toThrow(
    "exclude[0] 'emailDoman'",
  );
  for (const rule of [
    {},
    { everyone: true },
    { everyone: { extra: true } },
    { everyone: {}, email: "a@example.com" },
    { email: { emali: "a@example.com" } },
    { email: { email: "a@example.com", extra: true } },
    { email: "a@éxample.com" },
    { email: "=?UTF-8?q?A?=@example.com" },
    { email: "a..b@example.com" },
    { email: "a@example.com\n" },
    { email: "a,b@example.com" },
    { emailDomain: "*.example.com" },
    { emailDomain: "not-a-domain." },
    { serviceToken: "ordinary-cloudflare-id" },
    { serviceToken: "cap-service:ci\n" },
    { group: "cap-group:-finance" },
  ]) {
    expect(() => compile(rule, "exclude")).toThrow("exclude[0]");
  }
});

test("allows display names but refuses unsupported options and decisions", () => {
  const policy = allow("everyone");
  expect(
    compileWorkerAccess(fqn, { name: "App", policies: [{ ...policy, name: "Policy" }] }),
  ).toEqual(compile("everyone"));
  for (const key of [
    "sessionDuration",
    "allowedIdps",
    "autoRedirectToIdentity",
    "appLauncherVisible",
    "previews",
    "application",
    "unknown",
  ]) {
    expect(() => compileWorkerAccess(fqn, { policies: [policy], [key]: false })).toThrow(
      `unsupported Access access '${key}'`,
    );
  }
  for (const key of [
    "precedence",
    "approvalRequired",
    "isolationRequired",
    "purposeJustificationRequired",
    "sessionDuration",
    "connectionRules",
  ]) {
    expect(() => compileWorkerAccess(fqn, { policies: [{ ...policy, [key]: false }] })).toThrow(
      `policies[0] '${key}'`,
    );
    expect(() => compileWorkerAccess(fqn, { policies: [{ id: "policy", [key]: false }] })).toThrow(
      `policies[0] '${key}'`,
    );
  }
  for (const decision of ["deny", "bypass", "non_identity", "unknown"]) {
    expect(() => compileWorkerAccess(fqn, { policies: [{ ...policy, decision }] })).toThrow(
      `policies[0].decision '${decision}'`,
    );
  }
});

test("resolves only declared, acyclic local references", () => {
  const policy = allow({ group: "staff" });
  const staff = { include: [{ group: { id: "team" } }] };
  const team = {
    include: [{ emailDomain: { domain: "example.com" } }],
    exclude: [{ email: { email: "a@example.com" } }],
  };
  const resources = {
    policies: new Map([["policy", policy]]),
    groups: new Map<string, unknown>([
      ["staff", staff],
      ["team", team],
    ]),
  };
  const inline = compileWorkerAccess(fqn, { policies: [policy] }, resources);
  expect(inline?.policies[0]?.include).toEqual([
    {
      kind: "group",
      clause: {
        include: [
          {
            kind: "group",
            clause: {
              include: [{ kind: "emailDomain", value: "example.com" }],
              exclude: [{ kind: "email", value: "a@example.com" }],
              require: [],
            },
          },
        ],
        exclude: [],
        require: [],
      },
    },
  ]);
  for (const ref of ["policy", { id: "policy" }, { policyId: "policy" }]) {
    expect(compileWorkerAccess(fqn, { policies: [ref] }, resources)).toEqual(inline);
    expect(() => compileWorkerAccess(fqn, { policies: [ref] })).toThrow(
      "unknown local Policy policy",
    );
  }
  expect(() => compileWorkerAccess(fqn, { policies: [policy] })).toThrow(
    "unknown local Group staff",
  );
  expect(() =>
    compileWorkerAccess(
      fqn,
      { policies: [policy] },
      {
        groups: new Map([["staff", { include: ["everyone"] }]]),
      },
    ),
  ).toThrow("Group staff).include[0]");
  expect(() =>
    compileWorkerAccess(
      fqn,
      { policies: [policy] },
      {
        groups: new Map([
          ["staff", staff],
          ["team", { include: [{ group: { id: "staff" } }] }],
        ]),
      },
    ),
  ).toThrow("Group cycle staff -> team -> staff");
});

test("fails closed on an incomplete or unknown IR", () => {
  expect(() => readWorkerAccess(fqn, { version: 2, policies: [] })).toThrow(
    "IR.version: unsupported version",
  );
  expect(() => readWorkerAccess(fqn, { version: 1, policies: [] })).toThrow("IR.policies");
  expect(() =>
    readWorkerAccess(fqn, {
      version: 1,
      policies: [{ include: [{ kind: "everyone" }], require: [] }],
    }),
  ).toThrow("IR.policies[0].exclude");
  expect(() =>
    readWorkerAccess(fqn, {
      version: 1,
      policies: [{ include: [{ kind: "everyone", value: "extra" }], require: [], exclude: [] }],
    }),
  ).toThrow("IR.policies[0].include[0] 'value'");
});
