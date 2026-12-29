# Queues and cron

Queues let a worker hand work to a later invocation. Cron triggers run a worker on a schedule. Both work on Organism without an outside service: workerd supplies the queue and scheduler code, and Organism runs them inside your app and stores their state in its bucket area.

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
        await handleJob(message.body);
        message.ack();
      } catch {
        message.retry();
      }
    }
  },
};
```

`handleJob` stands for your own code. In an Effect-native worker, `Cloudflare.Queues.consumeQueueMessages` declares the consumer and its handler together.

### Keep producer and consumer in one app

A queue belongs to an app, not to an account. The worker that sends and the worker that consumes must be the same worker, or be [joined by service bindings](/docs/workers).

> If they are in separate apps, the consumer watches its own empty queue and never receives the messages. The plan does not currently detect this case.

The same applies to a dead-letter queue: its consumer must be in the same app.

### Delivery and retries

Delivery is **at least once**. A message is removed after your handler finishes and acknowledges it. A crash between the work and the acknowledgement causes another delivery, so handlers must tolerate duplicates. Order is not guaranteed.

| Setting | Default | Notes |
| --- | --- | --- |
| `batchSize` | 10 | At most 100 |
| `maxWaitTimeMs` | 5000 | Rounded up to whole seconds, at most 60 seconds |
| `maxRetries` | 3 | After the first delivery |
| `retryDelay` | 0 seconds | `message.retry({ delaySeconds })` overrides it |
| `maxConcurrency` | No set limit | At most 1024 |

A handler that returns normally acknowledges every message it did not explicitly retry. A handler that throws retries every message it did not explicitly acknowledge.

When retries run out, the message goes to the dead-letter queue. **Without a dead-letter queue, it is deleted.** Give the dead-letter queue a consumer as well, because nothing else reads it.

Messages are deleted after four days, whether or not they were delivered. This also applies to a queue with no consumer and to messages in a dead-letter queue.

### Restarts

Messages are stored in the bucket before `send()` completes, so they survive a deploy, crash or host change. A batch that is running when the process stops counts as a failed attempt and is delivered again. Every deploy of the app can therefore use up one retry for messages in progress. Keep `maxRetries` above zero if you deploy often.

### Size limits

One message can be up to 128 KB. One `sendBatch()` can hold 100 messages and 256 KB in total. These limits come from workerd.

### Differences from Cloudflare

- `messageRetentionPeriod`, `deliveryDelay`, `deliveryPaused` and `jurisdiction` on a queue are refused. You can still delay one message with `send(body, { delaySeconds })`.
- A queue has one consumer, and it must be a worker in the stack. There is no HTTP pull consumer.
- Metrics from the binding describe one internal part of the queue, not all of it, so treat `backlogCount` as a partial figure.
- Removing a consumer stops delivery at the next deploy. Waiting messages stay until they expire.

## Cron triggers

```ts
const api = yield* Cloudflare.Worker("Api", {
  main: "./src/api.ts",
  compatibility: { date: "2026-09-01" },
  crons: ["*/15 * * * *", "0 6 * * 2"],
});
```

```ts
export default {
  async scheduled(controller: ScheduledController) {
    console.log(controller.cron, new Date(controller.scheduledTime));
  },
};
```

Effect-native workers can use `Cloudflare.Workers.cron`. Each worker in an app has its own schedule, and two workers can use the same expression.

Expressions have five fields and use **UTC**, not the host's time zone. They follow Cloudflare's dialect, in which weekdays run from 1 for Sunday to 7 for Saturday. In standard cron, 1 is Monday. The second expression above therefore runs on Monday at 06:00 UTC. Names such as `MON` avoid the confusion. Ranges that run backwards, such as `FRI-MON`, are refused by the scheduler. The plan does not check expressions.

### When a run fails or is missed

Cron is at least once for each scheduled time:

- A handler that throws is retried up to six times. The first retry comes after two seconds, and the delay doubles each time.
- The next scheduled time takes priority. If it arrives before a retry, the retry is dropped. A job that runs every minute therefore gets fewer retries than one that runs daily.
- A run that takes longer than ten minutes counts as failed.
- Runs for one worker do not overlap. A scheduled time that passes during a run is skipped.
- If Organism was stopped, the earliest missed time runs once after it starts, and later missed times are skipped.

Use `controller.scheduledTime` as an idempotency key, since the same time can run twice. For long jobs, have the cron handler start a [workflow](/docs/workflows) or send a queue message.

Removing an expression takes effect at the next deploy.

## Shared resources

Queue and cron handlers run in the same process as the app's requests. They share its thread and memory limit, so a CPU-heavy consumer slows the web traffic of that app. Put heavy background work in an app of its own, with its own queue, and pass work to it over HTTP. See [Architecture](/docs/architecture) and [Limitations](/docs/limitations).
