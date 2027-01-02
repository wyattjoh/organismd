---
status: accepted
---

# Instances keep their cluster state through a loopback endpoint

_Amends [ADR 0023](0023-stock-workerd-in-cluster-mode.md): an Instance's workerd no longer talks to the store directly._

Every workerd in cluster mode ([ADR 0023](0023-stock-workerd-in-cluster-mode.md)) writes its own record under `<app>/v1/nodes/` every 3 s, lists that directory every 3 s and reads each record it finds, for as long as it runs. Nothing in its Config changes that. On a store that bills requests, such as R2, an App nobody uses therefore costs about 1.6 million Class A requests in 30 days, half of them listings, and 0.8 million reads.

An App's Prefix has one writer of those records: its own Instances, which organismd starts.

## Decision

- **organismd serves an S3 endpoint on loopback**, on a port the kernel picks outside `portRange`, and gives it to every Instance as its cluster's `aws_endpoint`. It signs each request with the App's own storage credentials, as they are at that moment, and streams it to the store and back. Status, version, `Date` and errors pass unchanged.
- **Listings and reads of `v1/nodes/` are answered from memory.** They are loaded from the store once, then follow every write and delete that passes through. A Roll's two Instances share that copy, and it goes with the App's last Instance.
- **A write with any outcome but success makes its record unknown**, as do two writes of one record that overlap; the next listing goes to the store. A stale copy can't lose a race for good: workerd writes these records with conditions the store checks, so a refused write clears it.
- **Every write still goes to the store**, lease renewals included.
- **Each Instance has a key of its own**, 32 random bytes in `endpoint-credentials` beside `aws-credentials`. It reaches only the App's Prefix and only until the Instance is reaped. The key is the whole proof: the endpoint doesn't check the request's signature, since Workers and other local processes can reach the port but not read the key.
- **The endpoint forwards nothing once organismd has lost the Bucket lease**, by the fence and by the clock, so a daemon that was frozen sends nothing as it wakes.
- `aws_endpoint` is left out of the App Config Version, or every restart of organismd would change every Version.

The R2 proxy Worker ([ADR 0024](0024-r2-via-s3-proxy-worker.md)) still goes straight to the store with `aws-credentials`.

## Considered Options

- **Longer intervals in workerd.** Not possible with the pinned release: they are constants.
- **A patched workerd.** Rejected by ADR 0023.
- **Leave it.** Rejected: the cost grows with the number of Apps, not with their use.

## Consequences

- An idle App lists and reads nothing in the store. Over 18 s, `tests/storage_endpoint.rs` counts 6 listings, 6 reads and 6 writes of `nodes/` without the endpoint, and 0, 0 and 6 with it.
- An Instance depends on organismd for its storage. On Linux it already died with organismd. On macOS, where it does not, it now stops serving within its own lease (16 s), rather than going on until something kills it.
- Every byte of an App's Durable Objects passes through organismd once more. Bodies are streamed; only node records, at most 1 MiB each, are held.
- A record something else changed in the store, such as by hand, goes unnoticed until the App's Instances have all stopped or a write of it is refused.
- Every App Config Version changes once.
