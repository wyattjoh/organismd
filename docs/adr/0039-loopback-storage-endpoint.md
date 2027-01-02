---
status: accepted
---

# Instances keep their cluster state through a loopback endpoint

_Amends [ADR 0023](0023-stock-workerd-in-cluster-mode.md): an Instance's workerd no longer talks to the store directly._

Every workerd in cluster mode ([ADR 0023](0023-stock-workerd-in-cluster-mode.md)) writes its own record under `<app>/v1/nodes/` every 3 s, lists that directory every 3 s and reads each record it finds, for as long as it runs. Nothing in its Config changes that. On a store that bills requests, such as R2, an App nobody uses therefore costs about 1.6 million Class A requests in 30 days, half of them listings, and 0.8 million reads.

An App's Prefix has one writer of those records: its own Instances, which organismd starts.

## Decision

- **organismd serves an S3 endpoint on loopback**, on a port the kernel picks outside `portRange` and the ports of its other listeners, and gives it to every Instance as its cluster's `aws_endpoint`. It signs each request with the App's own storage credentials, as they are at that moment, and streams it to the store and back. Status, version, `Date` and errors pass unchanged.
- **Listings and reads of `v1/nodes/` are answered from memory.** They are loaded from the store once, then follow every write and delete that passes through. A Roll's two Instances share that copy, and it goes with the App's last Instance, but for the leases granted to it that still run.
- **A write with any outcome but success makes its record unknown**, as do two writes of one record that overlap; the next listing goes to the store. A stale copy can't lose a race for good: workerd writes these records with conditions the store checks, so a refused write clears it.
- **A lease renewal is answered here**, with the version the store holds, when it changes nothing but the lease's end and the count of writes. Any other write of a record goes to the store before it is answered: the first, one that starts draining or leaves, and one with a field organismd doesn't know.
- **Only while no other organismd can take the bucket first.** An Instance serves up to 16 s after a renewal. organismd renews a lease itself only if its own Bucket lease lasts longer than that from now, less a sixth of `lease.ttlSeconds` for another host's clock. It doesn't count on the margin the next organismd waits out, which goes by that one's own TTL. At the default of 30 s, renewed every 10 s, that holds but for the last second before each renewal, so about one renewal in ten goes to the store. From a TTL of 36 s on it always holds; with one too short for it, or while the Bucket lease can't be renewed, all go to the store as before.
- **A lease granted here counts over the store's word.** What the store holds of a running node may have run out long ago, and a peer that read it would take the node's objects or delete its record. So a record read back from the store gets the end that was last granted, also for an Instance started after one whose end is unsure. So does a record sent to the store: a renewal answered here leaves the store's version as it was, so an older one sent again would otherwise replace the record and shorten the lease.
- **Each Instance has a key of its own**, 32 random bytes in `endpoint-credentials` beside `aws-credentials`. It reaches only the App's Prefix and only until the Instance is reaped. The key is the whole proof: the endpoint doesn't check the request's signature, since Workers and other local processes can reach the port but not read the key.
- **The endpoint forwards nothing once organismd has lost the Bucket lease**, by the fence and by the clock, so a daemon that was frozen, or whose host was suspended, sends nothing as it wakes. The Bucket lease therefore ends by the wall clock too, a margin before its expiry as by the monotonic one, which stands still during a suspend. organismd looks at it ten times a second, and each time a write goes on.
- `aws_endpoint` is left out of the App Config Version, or every restart of organismd would change every Version.
- **An Instance behind an Outbound filter** ([ADR 0035](0035-app-machines.md)) may connect to the endpoint's port beside the store's.

The R2 proxy Worker ([ADR 0024](0024-r2-via-s3-proxy-worker.md)) still goes straight to the store with `aws-credentials`. So does a copier ([ADR 0038](0038-copier-instance.md)), which starts only once the App's own Instances are reaped, and whose lease in the store tells the next organismd of it.

## Considered Options

- **Longer intervals in workerd.** Not possible with the pinned release: they are constants.
- **A patched workerd.** Rejected by ADR 0023.
- **Answer listings and reads only.** Halves the cost and keeps each lease in the store. It was built first, and is what remains when the Bucket lease is too short.
- **Leave it.** Rejected: the cost grows with the number of Apps, not with their use.

## Consequences

- An idle App sends the store one lease renewal in ten at the default TTL, about 86,000 in 30 days, and nothing else; from 36 s on, nothing. Over 18 s, `tests/storage_endpoint.rs` counts at most 2 writes at 30 s and no request at 40 s; without the endpoint it made 6 listings, 6 reads and 6 writes.
- `v1/nodes/` in the store no longer tells whether an Instance runs. Only the holder of the Bucket lease may read it, once the lease was free for it to take, as `layout::wait_for_leases` does.
- workerd no longer stops when its host's clock is more than 2 s off the store's: the lease thread compares them by the answers to its renewals, which now come from organismd. The peers that judge its lease run on the same host. Between hosts only the Bucket lease's margin, a sixth of its TTL, allows for a difference, so hosts must keep their time synchronized, as they had to already.
- An Instance depends on organismd for its storage. On Linux it already died with organismd. On macOS, where it does not, it now stops serving within its own lease (16 s), rather than going on until something kills it.
- Every byte of an App's Durable Objects passes through organismd once more. Bodies are streamed; only node records, at most 1 MiB each, are held.
- A record something else changed in the store, such as by hand, goes unnoticed until the App's Instances have all stopped or a write of it is refused.
- Every App Config Version changes once.
