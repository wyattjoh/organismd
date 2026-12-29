# Workflows

A workflow is a function made of named steps whose results are saved. If the process stops, the workflow continues from its saved steps instead of starting over. Organism runs Cloudflare's Workflows API on the engine that ships with workerd, and keeps the instances in the app's own storage.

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
      () => chargeCard(event.payload.orderId),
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

`chargeCard` stands for your own code. Effect-native workflows, declared by extending `Cloudflare.Workflow`, work too.

## What works

These operations are covered by Organism's deployment tests:

- creating an instance and reading its status and output
- steps, step retries, sleeps and waiting for events
- pausing, resuming, restarting and terminating an instance
- reading secrets inside a step
- binding one workflow under two names
- recovering a waiting instance after its process is stopped or killed

The engine also provides batch creation of up to 100 instances, instance deletion and per-instance retention. Those are workerd features that Organism's tests do not cover.

## How it runs

Each instance is a Durable Object in the app's single workerd process. Its steps, received events and history are written to the app's area of the bucket. Workflows therefore share the app's thread, memory limit and restarts with its workers.

When an instance resumes after a restart, `run()` executes **from the beginning**. A completed step returns its saved result without running again. A sleep or event wait keeps its original deadline. Code outside a step runs again each time, so put side effects and random values inside `step.do()`.

A sleep or event wait longer than a minute releases the running function. The instance's alarm wakes it later.

## Retries

These are the engine's defaults for each step:

| Setting | Default |
| --- | --- |
| Retries | 5, after the first attempt |
| Delay | 10 seconds, growing exponentially |
| Timeout | 10 minutes for each attempt |
| Steps in one instance | 10,000 |
| Retention after the end | 30 days |

Set `retries` and `timeout` on the step to change them. Throw `NonRetryableError` to stop at once.

A step runs **at least once**. If the process stops after the step has acted but before its result is saved, the step runs again. Give calls such as payments an idempotency key built from the instance ID and step name.

## Deploys and crashes

Every deploy replaces the app's process, even if you changed something unrelated to the workflow. What happens to an instance depends on its state:

- **Waiting or sleeping:** it moves to the new process and keeps its deadline.
- **Running a step:** the step has about one second to finish before it is cut off. That attempt counts as failed and is retried. A step with a retry limit of 0 fails.

An interrupted step does not always resume immediately. The engine's safety alarm fires within about ten minutes, and any call to the instance, such as `status()`, wakes it sooner.

After a crash, existing instances can be unreachable for up to 20 seconds, while the old process's claim on them expires. Calls in that period can fail with `Network connection lost`. Reading the status again is safe. Be careful when repeating `sendEvent()`, because the first call may have arrived.

A resumed instance uses your **new** code with its **old** saved results, which are matched by step name and order. If you rename or reorder steps, running instances may repeat work. Add steps rather than changing existing ones, or give the new version a new workflow name.

## Remove a workflow

Removing a workflow from the stack does not delete its instances. The plan warns that they fail the next time they wake, and that their data stays in the app's storage. The same applies when you change `workflowName`. The name defaults to one built from the worker and class, so changing `className` can change it as well. Pin `workflowName` if you expect to rename the class.

Let running instances finish, or terminate them, before you remove a workflow. Destroying the app deletes everything.

## Differences from Cloudflare

- `limits`, `schedules` and `jurisdiction` on a workflow are refused at plan time. Use a [cron trigger](/docs/queues-and-cron) that creates an instance in place of a schedule.
- A workflow runs only in the worker that declares it. A binding to another worker's workflow, including one found with `Workflow.lookup`, is refused. Expose an RPC method on the host and call it through a service binding.
- A workflow name has 1 to 64 letters, digits, hyphens or underscores, and cannot start with a hyphen. Within an app, one name means one workflow.
- All workers with workflows in one app must agree on how `NonRetryableError` messages are reported. This behaviour changed at compatibility date 2026-05-14, so keep their dates on the same side of it.
- There is no dashboard for instances. Use the binding's API to inspect them.

Because retention, step limits and defaults come from the bundled engine, they can change with an Organism upgrade. See [Durable Objects](/docs/durable-objects) for the storage underneath and [Guarantees](/docs/guarantees) for the wider picture.
