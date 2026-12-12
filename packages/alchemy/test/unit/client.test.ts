import { describe, expect, test } from "bun:test";
import * as Cause from "effect/Cause";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import { make, OrganismScopeError } from "../../src/client.ts";

/**
 * Serves every request with `status` and an organismd-style error body.
 */
const refusing = (status: number) =>
  Bun.serve({
    port: 0,
    fetch: () =>
      Response.json({ error: "App shop is outside the deploy token's Scope" }, { status }),
  });

describe("client", () => {
  test("a 403 stops the deploy with organismd's reason, as a user-facing error", async () => {
    const server = refusing(403);
    try {
      const client = make(server.url.href.replace(/\/$/, ""), "token");
      const exit = await Effect.runPromiseExit(client.getApp("shop"));
      expect(Exit.isFailure(exit)).toBe(true);
      if (!Exit.isFailure(exit)) return;
      const defect = exit.cause.reasons.find(Cause.isDieReason)?.defect;
      expect(defect).toBeInstanceOf(OrganismScopeError);
      expect(Reflect.get(defect as object, Symbol.for("alchemy/UserFacingError"))).toBe(true);
      expect((defect as OrganismScopeError).message).toBe(
        "Organism: GET /apps/shop was refused to this API token: App shop is outside the deploy token's Scope",
      );
    } finally {
      server.stop(true);
    }
  });

  test("other refusals stay OrganismApiError failures", async () => {
    const server = refusing(409);
    try {
      const client = make(server.url.href.replace(/\/$/, ""), "token");
      const exit = await Effect.runPromiseExit(client.commit("shop", [], undefined, "shop"));
      expect(Exit.isFailure(exit)).toBe(true);
      if (!Exit.isFailure(exit)) return;
      const error = exit.cause.reasons.find(Cause.isFailReason)?.error;
      expect(error).toMatchObject({ _tag: "OrganismApiError", status: 409 });
    } finally {
      server.stop(true);
    }
  });
});
