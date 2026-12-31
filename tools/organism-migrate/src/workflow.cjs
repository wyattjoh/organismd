// celld 0.6.3 stores ordinary V8 wire v15 values in __wf.*. Workerd
// 1.20261201.1 reads wire v15 in Durable Object KV. Use the base V8 codec,
// NOT node:v8 serialize(), which uses Node-only tags for ArrayBuffer views.
// Only envelope validation and routing cross JSON; user values stay V8.
const { readFileSync } = require("node:fs");
const { Serializer, Deserializer } = require("node:v8");

const terminal = {
  complete: "workflow_completed",
  errored: "workflow_errored",
  terminated: "workflow_terminated",
};
const live = new Set(["queued", "running", "paused", "waitingForPause", "waiting"]);
const keepMax = 30 * 86400000;
const positiveInt = (n) => Number.isSafeInteger(n) && n > 0;
const time = (n) => Number.isFinite(n) && n >= 0 && n <= 8640000000000000;
const plain = (v) =>
  v !== null && typeof v === "object" && Object.getPrototypeOf(v) === Object.prototype;
const shape = (v, allowed) => plain(v) && Object.keys(v).every((k) => allowed.includes(k));
const errorRecord = (v) =>
  shape(v, ["name", "message"]) && typeof v.name === "string" && typeof v.message === "string";
const identifier = (v, max) =>
  typeof v === "string" && v.length <= max && /^[A-Za-z0-9_][A-Za-z0-9_-]*$/.test(v);
const pad = (n) => String(n).padStart(12, "0");
const check = (ok, stage) => {
  if (!ok) throw stage;
};

function decode(encoded) {
  const bytes = Buffer.from(encoded, "base64");
  check(bytes[0] === 255 && bytes[1] === 15, "encoding");
  const reader = new Deserializer(bytes);
  check(reader.readHeader(), "encoding");
  const value = reader.readValue();
  let extra;
  try {
    extra = reader.readRawBytes(1);
  } catch {
    /* end of the value */
  }
  check(extra === undefined, "encoding");
  return value;
}

function encode(value) {
  const writer = new Serializer();
  writer.writeHeader();
  check(writer.writeValue(value), "encoding");
  const bytes = writer.releaseBuffer();
  check(bytes[0] === 255 && bytes[1] === 15, "encoding");
  return bytes.toString("base64");
}

function convert(input) {
  const meta = decode(input.find(([key]) => key === "__wf.meta")?.[1] ?? "");
  check(plain(meta) && typeof meta.status === "string", "metadata");
  if (live.has(meta.status)) return { refused: meta.status };
  check(Object.hasOwn(terminal, meta.status), "metadata");
  check(
    shape(meta, [
      "workflowName",
      "instanceId",
      "params",
      "retention",
      "locationHint",
      "generation",
      "createdMs",
      "endedMs",
      "expiresMs",
      "pausedMs",
      "status",
      "output",
      "error",
    ]) &&
      identifier(meta.workflowName, 64) &&
      identifier(meta.instanceId, 100) &&
      typeof meta.generation === "string" &&
      /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/.test(meta.generation) &&
      time(meta.createdMs) &&
      time(meta.endedMs) &&
      time(meta.expiresMs) &&
      (meta.pausedMs === undefined || time(meta.pausedMs)) &&
      (meta.locationHint === undefined || typeof meta.locationHint === "string") &&
      (meta.status === "errored" ? errorRecord(meta.error) : meta.error === undefined) &&
      (meta.status === "complete" || meta.output === undefined) &&
      shape(meta.retention, ["successMs", "errorMs"]),
    "metadata",
  );
  const retention = {
    success: meta.retention.successMs ?? keepMax,
    error: meta.retention.errorMs ?? keepMax,
  };
  check(
    Object.values(retention).every((n) => Number.isFinite(n) && n >= 0 && n <= keepMax) &&
      meta.expiresMs ===
        meta.endedMs + (meta.status === "complete" ? retention.success : retention.error),
    "retention",
  );

  const { instanceId, workflowName, generation, status, output, error } = meta;
  const prefix = `__wf.${generation}.`;
  const steps = [];
  const events = [];
  let sequence = 0;
  for (const [key, bytes] of input) {
    if (key === "__wf.meta") continue;
    check(key.startsWith(prefix), "ledger key");
    const suffix = key.slice(prefix.length);
    const value = decode(bytes);
    if (suffix === "eventSeq") {
      check(positiveInt(value), "event sequence");
      sequence = value;
    } else if (suffix.startsWith("event.")) {
      const seq = Number(suffix.slice(6));
      check(
        Number.isSafeInteger(seq) &&
          seq >= 0 &&
          suffix === `event.${String(seq).padStart(9, "0")}` &&
          shape(value, ["type", "payload", "timestampMs"]) &&
          identifier(value.type, 100) &&
          time(value.timestampMs),
        "buffered event",
      );
      events.push([
        seq,
        { type: value.type, payload: value.payload, timestamp: new Date(value.timestampMs) },
      ]);
    } else {
      const parts = /^step\.([1-9][0-9]*)\.([^\x00-\x1f]*)$/.exec(suffix);
      check(
        parts &&
          positiveInt(Number(parts[1])) &&
          parts[2].length <= 256 &&
          plain(value) &&
          positiveInt(value.ordinal),
        "step",
      );
      steps.push([parts[2], Number(parts[1]), value]);
    }
  }

  const target = [];
  const put = (key, value) => target.push([key, encode(value)]);
  const started = steps.length !== 0 || status !== "terminated";
  put("meta", {
    id: instanceId,
    params: meta.params,
    created: meta.createdMs,
    generation,
    status,
    retention,
    expires: meta.expiresMs,
    pausedAt: meta.pausedMs,
    locationHint: meta.locationHint,
    started,
    output,
    error,
  });
  let logId = 0;
  const log = (type, timestamp, fields) => {
    const eventId = ++logId;
    put(`l:${pad(eventId)}`, { type, instanceId, eventId, timestamp, ...fields });
  };
  log("workflow_queued", meta.createdMs);
  if (started) log("workflow_started", meta.createdMs, { params: meta.params });

  // celld counts occurrences across kinds; workerd counts per (kind, name).
  // Rebase the occurrence within each kind using the stored per-name count.
  // A failed call can consume a legacy occurrence without persisting its kind.
  // With such a gap we cannot know which workerd replay slot to populate.
  const occurrences = new Map();
  const counts = new Map();
  const counted = steps
    .toSorted((a, b) => a[1] - b[1])
    .map(([name, occurrence, step]) => {
      check(occurrence === (occurrences.get(name) ?? 0) + 1, "sparse step occurrences");
      occurrences.set(name, occurrence);
      const { kind } = step;
      check(kind === "do" || kind === "sleep" || kind === "event", "step kind");
      const type = kind === "event" ? "waitForEvent" : kind;
      const key = `${type}:${name}`;
      const count = (counts.get(key) ?? 0) + 1;
      counts.set(key, count);
      return { name, count, type, step };
    });
  // When ordinals coincide, keep celld's ordered KV iteration tiebreaker.
  const byStep = new Map(counted.map((item) => [item.step, item]));
  steps.sort((a, b) => a[2].ordinal - b[2].ordinal);
  for (const [index, [, , step]] of steps.entries()) {
    const { name, count, type } = byStep.get(step);
    const stepName = `${name}-${count}`;
    const record = { ord: index + 1, name, count, type };
    const fields = { stepName };
    // celld does not store wall times for steps or attempt history after a
    // step settles. Emit summary events with a deterministic timestamp.
    const stepLog = (kind, extra) => log(kind, meta.endedMs, { ...fields, ...extra });
    const allowed = ["kind", "status", "ordinal"];
    if (type === "do") {
      stepLog("step_started");
      if (step.status === "completed") {
        check(shape(step, [...allowed, "value"]) && Object.hasOwn(step, "value"), "step output");
        Object.assign(record, { done: true, value: step.value });
        stepLog("step_completed", step.value === undefined ? {} : { output: step.value });
      } else if (step.status === "failed") {
        check(shape(step, [...allowed, "error"]) && errorRecord(step.error), "step error");
        record.error = step.error;
        stepLog("step_errored", { error: step.error });
      } else {
        const retrying = step.status === "retrying";
        check(
          (retrying || step.status === "running") &&
            shape(step, [...allowed, "attempt", ...(retrying ? ["nextAt"] : [])]) &&
            Number.isSafeInteger(step.attempt) &&
            step.attempt >= (retrying ? 1 : 0) &&
            (!retrying || (typeof step.nextAt === "number" && step.nextAt >= 0)),
          "step attempt",
        );
        // A legacy running record counts only prior attempts. On selected
        // restart the interrupted attempt is eligible immediately, not a
        // failed attempt that stock workerd should charge to the retry limit.
        record.attempts = step.attempt;
        record.retryAt = retrying ? step.nextAt : 0;
      }
    } else if (type === "sleep") {
      // The original duration is not available, even for a stored deadline.
      if (step.status === "completed") {
        check(shape(step, allowed), "sleep");
        record.done = true;
        stepLog("sleep_completed");
      } else {
        check(
          step.status === "sleeping" &&
            shape(step, [...allowed, "deadline"]) &&
            time(step.deadline),
          "sleep",
        );
        record.deadline = step.deadline;
      }
    } else {
      if (step.status === "completed") {
        const value = step.value;
        check(
          shape(step, [...allowed, "value"]) &&
            shape(value, ["payload", "timestamp", "type"]) &&
            value.timestamp instanceof Date &&
            time(+value.timestamp) &&
            identifier(value.type, 100),
          "received event",
        );
        Object.assign(record, { done: true, value });
        stepLog("wait_started", { eventType: value.type });
        stepLog("wait_completed");
      } else if (step.status === "failed") {
        check(shape(step, [...allowed, "error"]) && errorRecord(step.error), "wait error");
        // celld replaces the waiting record with an error, which still names
        // the original event type using a JSON-encoded string.
        const prefix = `waitForEvent ${JSON.stringify(name)} timed out waiting for an event of type `;
        check(step.error.message.startsWith(prefix), "wait error");
        const eventType = JSON.parse(step.error.message.slice(prefix.length));
        check(identifier(eventType, 100), "wait error");
        record.error = step.error;
        stepLog("wait_started", { eventType });
        stepLog("wait_timed_out", { error: step.error });
      } else {
        check(
          step.status === "waiting" &&
            shape(step, [...allowed, "deadline", "type"]) &&
            time(step.deadline) &&
            identifier(step.type, 100),
          "live wait",
        );
        Object.assign(record, { deadline: step.deadline, legacyEventType: step.type });
        stepLog("wait_started", { eventType: step.type });
      }
    }
    put(`s:${type}:${count}:${name}`, record);
  }
  if (steps.length) put("ord", steps.length);
  for (const [seq, event] of events) {
    check(seq < sequence && seq < 999999999999, "event sequence");
    put(`e:${pad(seq + 1)}`, event);
  }
  if (sequence) put("events", sequence);
  log(
    terminal[status],
    meta.endedMs,
    status === "complete" ? { output } : status === "errored" ? { error } : {},
  );
  put("logs", logId);
  return {
    workflow: workflowName,
    id: instanceId,
    expires: Math.trunc(meta.expiresMs),
    rows: target,
  };
}

try {
  // No error text from native deserialization or user values leaves the helper.
  process.stdout.write(JSON.stringify(convert(JSON.parse(readFileSync(0, "utf8")))));
} catch (reason) {
  process.stdout.write(
    JSON.stringify({ invalid: typeof reason === "string" ? reason : "encoding" }),
  );
}
