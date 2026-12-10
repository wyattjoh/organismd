import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Alchemy from "alchemy";
import * as Namespace from "alchemy/Namespace";
import * as Output from "alchemy/Output";
import { inMemoryState } from "alchemy/State";
import * as Effect from "effect/Effect";
import { providers } from "../../../src/providers.ts";

export const accessStack = (domain: string, withWorkers = true) =>
  Alchemy.Stack(
    "AccessFixture",
    { providers: providers(), state: inMemoryState() },
    Effect.gen(function* () {
      const team = yield* Cloudflare.Access.Group("Team", {
        name: "Team display name",
        include: [{ emailDomain: { domain } }],
      }).pipe(Namespace.push("Directory"));
      const staff = yield* Cloudflare.Access.Group("Staff", {
        include: [{ group: { id: team.groupId } }],
      });
      const policyProps = { decision: "allow" as const, include: [{ group: staff.groupId }] };
      const policy = yield* Cloudflare.Access.Policy("Policy", policyProps);
      if (withWorkers) {
        const referenced = yield* Cloudflare.Worker("Referenced", {
          main: "./worker.ts",
          access: {
            policies: [policy, policy.policyId.pipe(Output.map((policyId) => ({ policyId })))],
          },
        });
        yield* Cloudflare.Worker("Inline", {
          main: "./worker.ts",
          access: { policies: [policyProps, policyProps] },
        });
        yield* Cloudflare.Worker("Independent", {
          main: "./worker.ts",
          access: { policies: [{ decision: "allow", include: ["everyone"] }] },
        });
        yield* Cloudflare.Worker("Open", { main: "./worker.ts" });
        return { team, staff, policy, referenced };
      }
      return { team, staff, policy };
    }),
  );
