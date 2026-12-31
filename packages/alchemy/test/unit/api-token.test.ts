import { afterEach, describe, expect, spyOn, test } from "bun:test";
import * as Provider from "alchemy/Provider";
import { ResourceContext } from "alchemy/ResourceContext";
import { Stack } from "alchemy/Stack";
import { Stage } from "alchemy/Stage";
import * as ConfigProvider from "effect/ConfigProvider";
import * as Effect from "effect/Effect";
import * as Redacted from "effect/Redacted";
import { type ApiTokenAttributes, ApiTokenLive, ApiTokenLocal } from "../../src/api-token.ts";

const instanceId = "00112233445566778899aabbccddeeff";

/**
 * An organismd that keeps API tokens in memory, answering an admin or, with
 * `admin` false, a token it refuses.
 */
const organismd = ({ admin = true } = {}) => {
  const tokens = new Map<string, { id: string; name: string; role: string }>();
  const calls: string[] = [];
  const answer = (...[input, init]: Parameters<typeof fetch>) => {
    const { pathname } = new URL(String(input));
    const method = init?.method ?? "GET";
    calls.push(`${method} ${pathname}`);
    if (!admin) {
      return Promise.resolve(Response.json({ error: "an admin's alone" }, { status: 403 }));
    }
    if (method === "GET") return Promise.resolve(Response.json([...tokens.values()]));
    if (method === "POST") {
      const id = `id-${calls.length}`;
      const view = { id, ...JSON.parse(String(init?.body)) };
      tokens.set(id, view);
      return Promise.resolve(Response.json({ ...view, token: `value-${id}` }, { status: 201 }));
    }
    const removed = tokens.delete(pathname.split("/").at(-1)!);
    return Promise.resolve(new Response(null, { status: removed ? 204 : 404 }));
  };
  spy = spyOn(globalThis, "fetch").mockImplementation(
    Object.assign(answer, { preconnect: fetch.preconnect }),
  );
  return { tokens, calls };
};
let spy: { mockRestore: () => void } | undefined;
afterEach(() => spy?.mockRestore());

const call = <A>(
  phase: "read" | "diff" | "reconcile" | "delete",
  output?: ApiTokenAttributes,
  layer = ApiTokenLive(),
) =>
  Effect.gen(function* () {
    const provider = yield* Provider.Provider("Organism.ApiToken");
    const props = { role: "observer" };
    return yield* provider[phase]!({
      id: "Token",
      fqn: "Token",
      instanceId,
      olds: props,
      news: props,
      output,
    } as any);
  }).pipe(
    Effect.provide(layer as any),
    Effect.provideService(
      ConfigProvider.ConfigProvider,
      ConfigProvider.fromUnknown({
        ORGANISM_URL: "http://127.0.0.1:1",
        ORGANISM_API_TOKEN: "synthetic-unused",
      }),
    ),
    Effect.provideService(Stack, { name: "Console", stage: "prod" } as any),
    Effect.provideService(Stage, "prod"),
    Effect.provideService(ResourceContext, { instanceId } as any),
    (effect) => Effect.runPromise(effect as Effect.Effect<A>),
  );

const mint = () => call<ApiTokenAttributes>("reconcile");

describe("an ApiToken", () => {
  test("is minted once as an observer and then kept", async () => {
    const { tokens, calls } = organismd();
    expect(await call<undefined>("read")).toBeUndefined();
    const minted = await mint();
    expect([...tokens.values()]).toEqual([
      { id: minted.tokenId, name: minted.tokenName, role: "observer" },
    ]);
    expect(minted.tokenName).toStartWith("Console-Token-prod-");
    expect(Redacted.value(minted.value)).toBe(`value-${minted.tokenId}`);
    expect(JSON.stringify(minted)).not.toContain(Redacted.value(minted.value));

    expect(await call<undefined>("diff", minted)).toBeUndefined();
    expect(await call<ApiTokenAttributes>("reconcile", minted)).toBe(minted);
    expect(calls.filter((each) => each.startsWith("POST"))).toHaveLength(1);
  });

  test("is minted again once someone revokes it", async () => {
    const { tokens } = organismd();
    const first = await mint();
    tokens.clear();
    expect(await call<unknown>("diff", first)).toEqual({ action: "update" });
    const second = await call<ApiTokenAttributes>("reconcile", first);
    expect(second.tokenId).not.toBe(first.tokenId);
    expect(second.tokenName).toBe(first.tokenName);
    expect([...tokens.keys()]).toEqual([second.tokenId]);
  });

  test("replaces one a deploy minted but never recorded, and no other", async () => {
    const { tokens } = organismd();
    const lost = await mint();
    tokens.set("other", { id: "other", name: "console", role: "observer" });
    const kept = await mint();
    expect([...tokens.keys()].sort()).toEqual(["other", kept.tokenId].sort());
    expect(kept.tokenId).not.toBe(lost.tokenId);
  });

  test("is revoked with the stack, even when State never recorded it", async () => {
    const { tokens } = organismd();
    tokens.set("other", { id: "other", name: "console", role: "observer" });
    await call("delete", await mint());
    expect([...tokens.keys()]).toEqual(["other"]);
    await mint();
    await call("delete");
    expect([...tokens.keys()]).toEqual(["other"]);
  });

  test("needs an admin's token to create, and none to keep", async () => {
    organismd();
    const minted = await mint();
    spy?.mockRestore();
    const { calls } = organismd({ admin: false });
    expect(await call<undefined>("diff", minted)).toBeUndefined();
    expect(await call<ApiTokenAttributes>("reconcile", minted)).toBe(minted);
    for (const phase of ["read", "reconcile"] as const) {
      await expect(call(phase)).rejects.toThrow(
        "Creating or revoking ApiToken Token takes an admin's API token",
      );
    }
    expect(calls.every((each) => each === "GET /api-tokens")).toBe(true);
  });

  test("can't be made under alchemy dev", async () => {
    await expect(call("reconcile", undefined, ApiTokenLocal() as any)).rejects.toThrow(
      "`alchemy dev` runs without an Organism",
    );
  });
});
