# Workflows

A workflow is a function made of named steps whose results are saved, so it continues after a restart instead of starting over. Organism runs Cloudflare's Workflows API on the engine that ships with workerd, inside your app's process.

## Declare a workflow

```ts
const api = yield* Cloudflare.Worker("Api", {
  main: "./src/api.ts",
  compatibility: { date: "2026-09-01" },
  env: { ORDERS: Cloudflare.Workflow("Orders", { className: "Orders" }) },
});
```

```ts
// src/api.ts
import { WorkflowEntrypoint } from "cloudflare:workers";

export class Orders extends WorkflowEntrypoint {
  async run(event: any, step: any) {
    const charge = await step.do(
      "charge",
      { retries: { limit: 3, delay: "10 seconds" } },
      () => chargeCard(event.payload.orderId), // your own code
    );
    await step.sleep("cooling-off", "1 hour");
    const approval = await step.waitForEvent("approval", {
      type: "approval",
      timeout: "1 day",
    });
    return { charge, approved: approval.payload.ok };
  }
}

export default {
  async fetch(request: Request, env: any) {
    const id = new URL(request.url).searchParams.get("order")!;
    const instance = await env.ORDERS.create({ id, params: { orderId: id } });
    return Response.json({ id: instance.id });
  },
};
```

Effect-native workflows, declared by extending `Cloudflare.Workflow`, work too.

You can also pause, resume, restart and terminate an instance. Batch creation of up to 100 instances, instance deletion and per-instance retention come from workerd, but Organism's tests do not cover them.

## Write steps that can repeat

When an instance resumes after a restart, `run()` executes **from the beginning**. Completed steps return their saved results, and sleeps and event waits keep their deadlines. Code outside a step runs again, so put side effects and random values inside `step.do()`.

A step runs **at least once**. If the process stops before the result is saved, the step runs again. Give calls such as payments an idempotency key built from the instance ID and step name.

## Defaults

| Setting | Default |
| --- | --- |
| Retries | 5, after the first attempt |
| Delay | 10 seconds, growing exponentially |
| Timeout | 10 minutes for each attempt |
| Steps in one instance | 10,000 |
| Retention after the end | 30 days |

Set `retries` and `timeout` on a step to change them. Throw `NonRetryableError` to stop at once. These defaults come from the bundled engine and can change with an Organism upgrade.

## Deploys and crashes

Every deploy of the app affects its instances:

- **Waiting or sleeping:** the instance keeps its deadline.
- **Running a step:** the step has about one second to finish. After that, the attempt counts as failed and is retried. A step with a retry limit of 0 fails.

An interrupted step can take about ten minutes to resume. Any call to the instance, such as `status()`, wakes it sooner.

After a crash, calls to existing instances can fail for up to 20 seconds, for example with `Network connection lost`. Reading the status again is safe. Be careful when repeating `sendEvent()`, because the first call may have arrived.

A resumed instance uses your **new** code with its **old** saved results, matched by step name and order. If you rename or reorder steps, running instances may repeat work. Add steps instead, or give the new version a new workflow name.

## Remove a workflow

Let running instances finish, or terminate them, before you remove a workflow. Removal does not delete instances: they fail the next time they wake, and their data stays in the app's storage. Destroying the app deletes everything.

Changing `workflowName` has the same effect. Its default is built from the worker and class, so pin `workflowName` if you expect to rename the class.

## Differences from Cloudflare

- `limits`, `schedules` and `jurisdiction` are refused. In place of a schedule, create instances from a [cron trigger](/docs/queues-and-cron).
- A binding to another worker's workflow is refused, including one found with `Workflow.lookup`. Expose an RPC method on the host and call it through a service binding.
- A workflow name has 1 to 64 letters, digits, hyphens or underscores, cannot start with a hyphen, and must be unique in the app.
- Workers with workflows in one app must have compatibility dates on the same side of 2026-05-14, when the reporting of `NonRetryableError` messages changed.
- There is no dashboard for instances. Use the binding's API to inspect them.
