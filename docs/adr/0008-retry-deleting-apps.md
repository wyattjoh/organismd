---
status: accepted
---

# Retry cleanup of a deleting App while organismd holds the Bucket lease

ADR 0007 makes destroying an App delete its Prefix and data. A durable delete tombstone already makes interrupted cleanup resumable after organismd restarts, but a failure while organismd stays running currently needs another DELETE. Once the tombstone is confirmed durable, organismd should also retry cleanup with capped backoff while it holds the Bucket lease. This favors eventual removal over requiring an operator to repeatedly retry a delete that has already become irreversible.

## Considered Options

- **Operator retries only.** Keeps the current behavior but leaves a deleting App stuck until another request or restart.
- **Bounded automatic attempts.** Limits retry work but still requires intervention after a persistent failure; choose ongoing, rate-limited retries instead.
- **Acknowledge the tombstone as a completed DELETE.** Refused: the API and Alchemy client should not report success until the Prefix and other App data are gone.

## Consequences

- An incomplete DELETE still returns an error, even though organismd may finish it later. Callers must check the App's state before interpreting the error as meaning that nothing was deleted.
- Only a confirmed durable tombstone authorizes background cleanup. A retry must not act on a new App that later takes the same name, overlap an operator's retry, or continue after organismd loses its Bucket lease or stops.
- `GET /apps/{name}` and status should expose the latest cleanup failure and next retry alongside the App's existing `deleting` flag; logs should report failures without flooding. On restart, tombstone restoration continues to resume cleanup, in the background once the live Apps are restored, since a slow store can hold a cleanup up for minutes; until it finishes, creating the App again is refused.

Automatic cleanup retry and its App and Organism status diagnostics are implemented. `cleanupError`, `nextCleanupRetry` (estimated Unix milliseconds), and `cleanupRetryRemainingMs` are ephemeral, reset for a recreated App, and never grant cleanup authority; the Registry tombstone remains authoritative. The retry deadline is monotonic: status projects its remaining time onto wall time for `nextCleanupRetry`, while organismctl uses the monotonic remaining time. Repeated failures with the same root cause are logged on power-of-two attempts; a changed cause is logged immediately, and status always carries the latest full reason.
