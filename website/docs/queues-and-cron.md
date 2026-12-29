# Queues and cron

Queues let a worker hand work to a later invocation, and cron triggers run a worker on a schedule. Both run inside your app and need no outside service.

## Send and consume messages

```ts
const jobs = yield* Cloudflare.Queues.Queue("Jobs");
const failed = yield* Cloudflare.Queues.Queue("FailedJobs");

const api = yield* Cloudflare.Worker("Api", {
  main: "./src/api.ts",
  compatibility: { date: "2026-09-01" },
  env: { JOBS: jobs },
});

yield* Cloudflare.Queues.Consumer("JobsConsumer", {
  queueId: jobs.queueId,
  scriptName: api.workerName,
  deadLetterQueue: failed.queueName,
  settings: { batchSize: 10, maxRetries: 3, maxWaitTimeMs: 1000 },
});
```

```ts
// src/api.ts
export default {
  async fetch(request: Request, env: any) {
    await env.JOBS.send({ id: crypto.randomUUID() });
    return new Response("queued", { status: 202 });
  },
  async queue(batch: any) {
    for (const message of batch.messages) {
      try {
        await handleJob(message.body); // your own code
        message.ack();
      } catch {
        message.retry();
      }
    }
  },
};
```

In an Effect-native worker, `Cloudflare.Queues.consumeQueueMessages` declares the consumer and its handler together.

### Keep producer and consumer in one app

The sending and consuming workers must be the same worker, or be [joined by service bindings](/docs/workers). The same applies to the consumer of a dead-letter queue.

> If they are in separate apps, the consumer watches its own empty queue and never receives the messages. The plan does not currently detect this case.

### Delivery and retries

Delivery is **at least once** and order is not guaranteed, so handlers must tolerate duplicates.

| Setting | Default | Notes |
| --- | --- | --- |
| `batchSize` | 10 | At most 100 |
| `maxWaitTimeMs` | 5000 | Rounded up to whole seconds, at most 60 seconds |
| `maxRetries` | 3 | After the first delivery |
| `retryDelay` | 0 seconds | `message.retry({ delaySeconds })` overrides it |
| `maxConcurrency` | No set limit | At most 1024 |

A handler that returns normally acknowledges every message it did not explicitly retry. A handler that throws retries every message it did not explicitly acknowledge.

When retries run out, the message goes to the dead-letter queue. **Without a dead-letter queue, it is deleted.** Give the dead-letter queue a consumer as well.

**Every message is deleted after four days**, delivered or not, including messages in a dead-letter queue.

Sent messages survive deploys and crashes. A batch that is interrupted counts as a failed attempt, so every deploy can use up one retry. Keep `maxRetries` above zero if you deploy often.

One message can be up to 128 KB. One `sendBatch()` can hold 100 messages and 256 KB in total.

### Differences from Cloudflare

- `messageRetentionPeriod`, `deliveryDelay`, `deliveryPaused` and `jurisdiction` on a queue are refused. You can still delay one message with `send(body, { delaySeconds })`.
- A queue has one consumer, which must be a worker in the stack. There is no HTTP pull consumer.
- `backlogCount` covers only part of the queue.
- Removing a consumer stops delivery at the next deploy. Waiting messages stay until they expire.

## Cron triggers

```ts
const api = yield* Cloudflare.Worker("Api", {
  main: "./src/api.ts",
  compatibility: { date: "2026-09-01" },
  crons: ["*/15 * * * *", "0 6 * * 2"], // the second is Monday at 06:00 UTC
});
```

```ts
export default {
  async scheduled(controller: ScheduledController) {
    await runJob(controller.scheduledTime); // your own code
  },
};
```

Effect-native workers can use `Cloudflare.Workers.cron`.

Expressions have five fields and use **UTC**. As on Cloudflare, weekdays run from 1 for Sunday to 7 for Saturday, while in standard cron 1 is Monday. Names such as `MON` avoid the confusion. The plan does not check expressions, and the scheduler refuses ranges that run backwards, such as `FRI-MON`.

### When a run fails or is missed

- The same scheduled time can run twice. Use `controller.scheduledTime` as an idempotency key.
- A handler that throws is retried up to six times. The first retry comes after two seconds, and the delay doubles each time. A retry is dropped if the next scheduled time arrives first.
- A run that takes longer than ten minutes counts as failed. For long jobs, start a [workflow](/docs/workflows) or send a queue message.
- Runs for one worker do not overlap. A scheduled time that passes during a run is skipped.
- If Organism was stopped, only the earliest missed time runs after it starts.

## Shared resources

Queue and cron handlers share the app's thread and memory limit, so a CPU-heavy consumer slows its web traffic. Put heavy background work in an app of its own, with its own queue, and pass work to it [over HTTP](/docs/limitations#data).
