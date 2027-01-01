import { describe, expect, test } from "bun:test";
import { UNRESOLVED } from "../../src/bindings.ts";
import { outboundPropsRefusal, outboundRefusal } from "../../src/outbound.ts";

describe("outboundPropsRefusal", () => {
  test("accepts Workers, machines with ports, and what isn't known yet", () => {
    expect(outboundPropsRefusal(undefined)).toBeUndefined();
    expect(outboundPropsRefusal([])).toBeUndefined();
    expect(outboundPropsRefusal(UNRESOLVED)).toBeUndefined();
    expect(
      outboundPropsRefusal([
        { worker: "reports" },
        { worker: UNRESOLVED },
        { machine: "db", ports: [5432, 6379] },
        { machine: "db", ports: UNRESOLVED },
        UNRESOLVED,
      ]),
    ).toBeUndefined();
  });

  test.each([
    [{ worker: "reports" }, "must be a list"],
    [["reports"], "outbound[0]`: must be"],
    [[{}], "either a `worker` or a `machine`"],
    [
      [{ worker: "a" }, { worker: "a", machine: "b", ports: [1] }],
      "outbound[1]`: must name either",
    ],
    [[{ worker: "svc:reports" }], '"svc:reports" is not a name'],
    [[{ worker: "reports.example.ts.net" }], "is not a name"],
    [[{ worker: "Reports" }], "is not a name"],
    [[{ worker: "reports", ports: [443] }], "leave out `ports`"],
    [[{ machine: "db" }], "at least one TCP port"],
    [[{ machine: "db", ports: [] }], "at least one TCP port"],
    [[{ machine: "db", ports: [0] }], "from 1 to 65535"],
    [[{ machine: "db", ports: [65536] }], "from 1 to 65535"],
    [[{ machine: "db", ports: ["5432"] }], "from 1 to 65535"],
    [[{ machine: "db", ports: Array.from({ length: 129 }, (_, i) => i + 1) }], "at most 128 ports"],
    [[{ tag: "tag:db", ports: [5432] }], "`tag` is not a field"],
    [Array.from({ length: 129 }, () => ({ worker: "a" })), "at most 128 destinations"],
  ])("refuses %j", (outbound, why) => {
    expect(outboundPropsRefusal(outbound)).toContain(why);
  });
});

describe("outboundRefusal", () => {
  test("needs an organismd that can hold the App to it", () => {
    const outbound = [{ worker: "reports" }];
    expect(outboundRefusal(outbound, { workerdCommitOutbound: true })).toBeUndefined();
    expect(outboundRefusal(outbound, { workerdCommitOutbound: false })).toContain("appMachines");
    expect(outboundRefusal(outbound, {})).toContain("appMachines");
    expect(outboundRefusal([], {})).toBeUndefined();
    expect(outboundRefusal(undefined, {})).toBeUndefined();
  });
});
