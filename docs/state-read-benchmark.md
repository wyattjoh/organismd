# State read benchmark

## Rerun

The opt-in `tests/state_read_bench.rs` integration test starts organismd with the shared harness, writes State **through the HTTP API** under a Stack lease, and reads over the Unix HTTP API. Every case gets a separate disposable bucket; organismd stops before its bucket is removed. It never targets a live Organism or changes the State layout.

```sh
# Start this checkout's pinned SeaweedFS; stop afterward with `devenv down`.
devenv up -d
timeout 1200 devenv shell -- cargo test --test state_read_bench -- --ignored --nocapture
```

The approved-gate cases have **16/48/128 accepted State writes**, not App Commits, and 4/12/24 resources. Additional scaling cases use 128 writes / 48 resources and 192 writes / 96 resources (the 24-resource gate is unchanged). The oldest resource has status `replaced`; later resources are updated round-robin; every 16th State write updates the output (including the last). The five reads are an old and a recent resource lookup, output lookup, resource listing and replaced-resource query. Each operation/profile has one unmeasured warmup and five serial HTTP samples. The output pairs each sample's latency with the bucket request and response counts observed during that **same** sample, then prints the median pair and the slowest pair. `worst_of_5_ms` is a nearest-rank p95 **estimate**, exactly the worst of five, not a statistically stable population p95. No time-based assertion runs in CI.

Profiles add either 0 or 10 ms *per bucket HTTP response* at the harness proxy after setup; they include the local store's own latency. Counts are HTTP request/status lines, not packets. Concurrent Bucket-lease renewal can add a request/response. If counts do not approximately agree, do not interpret the injected-latency results as a valid per-response profile.

## Recorded baseline (pre-optimization)

The recorded runs below predate the move from MinIO to SeaweedFS as the test store, so their MinIO figures are historical; rerun for current numbers.

Runs A and B were separate complete invocations at pre-rebase `27e6502`; C is a complete invocation after the sample-pairing and vocabulary corrections, and D ran on the rebased ticket 04 head over integration base `ab83c78`. All passed. A/B printed nearest-rank p95 (worst of five) and request/response *ranges*, not counts paired to a particular latency. C and D print paired counts. These were not isolated from unrelated host activity; MinIO was started in this checkout for D. A/B/C/D are repeat-run evidence, not independent production environments.

| Accepted writes / resources | Extra response delay | A worst-of-five ms: old / recent / output / list / replaced | B worst-of-five ms | C worst-of-five ms | D (rebased) worst-of-five ms |
| --- | --- | --- | --- | --- | --- |
| 16 / 4 | 0 ms | 12 / 1 / 1 / 12 / 24 | 16 / 3 / 2 / 18 / 28 | 8 / 1 / 1 / 11 / 20 | 12 / 2 / 1 / 12 / 22 |
| 16 / 4 | 10 ms | 183 / 23 / 12 / 210 / 395 | 185 / 24 / 12 / 214 / 385 | 204 / 25 / 12 / 219 / 418 | 190 / 23 / 12 / 217 / 419 |
| 48 / 12 | 0 ms | 37 / 2 / 1 / 42 / 80 | 39 / 2 / 1 / 42 / 72 | 33 / 2 / 1 / 51 / 99 | 37 / 2 / 1 / 54 / 98 |
| 48 / 12 | 10 ms | 570 / 25 / 12 / 614 / 1,146 | 538 / 23 / 12 / 558 / 1,113 | 567 / 24 / 12 / 600 / 1,164 | 569 / 27 / 12 / 592 / 1,149 |
| 128 / 24 | 0 ms | 85 / 7 / 4 / 290 / 409 | 70 / 1 / 1 / 216 / 331 | 94 / 2 / 3 / 257 / 396 | 93 / 2 / 1 / 261 / 413 |
| 128 / 24 | 10 ms | 1,617 / 24 / 12 / 2,065 / 3,983 | 1,556 / 23 / 12 / 2,059 / 4,025 | 1,528 / 24 / 12 / 2,067 / 4,044 | 1,498 / 23 / 12 / 2,075 / 4,052 |

An earlier exploratory invocation *before* the proxy was fixed delayed only the first response on each keep-alive connection; those invalid numbers are excluded from this baseline.

For C's **128-write, 10 ms** case, paired *median* latency/requests/responses were: old 1,496 ms / 129 / 129; recent 23 ms / 2 / 2; output 12 ms / 1 / 1; list 2,046 ms / 452 / 452; replaced 4,009 ms / 903 / 903. Paired *worst-of-five* were old 1,528 ms / 128 / 128; recent 24 ms / 2 / 2; output 12 ms / 1 / 1; list 2,067 ms / 452 / 452; replaced 4,044 ms / 902 / 902. C's 0 ms median for old/list/replaced was 90/251/389 ms, with 128/452/902 requests respectively. On D's 128-write, 10 ms slowest samples, old/list/replaced had respectively 129/453/903 requests and matching response counts; recent/output had 2/1. The occasional extra request is consistent with Bucket-lease traffic, not a different State result.

The old lookup walks **128 serial** accepted journal entries; recent resource and output take 2 and 1 serial entries respectively. The 452 total bucket requests for list and 902 for replaced are **aggregate traffic**, not serial critical-path lengths: listing fans resource lookups out with concurrency 16, and replacement reads list then fetch resource states again. Its slow path can revisit the old history twice, but concurrency, listing calls, scheduling, MinIO work and background lease traffic all affect wall time. Do **not** compute `latency - total_requests * 10 ms` as local overhead (or as an upper bound): it double-counts parallel response delays. To estimate non-storage cost, measure the actual dependency critical path and bucket service times, or compare paired end-to-end samples with and without injected delay under controlled conditions; neither is measured precisely here.

Environment for these local runs: Linux 7.2.6 x86_64, AMD Ryzen AI MAX+ 395 (32 logical CPUs), 125 GiB RAM (~85–86 GiB available at inspection), local NVMe filesystem (~99–131 GiB free at inspections), Rust 1.98.0, pinned devenv MinIO `RELEASE.2025-10-15T17-29-55Z` on 127.0.0.1:32686. The first benchmark invocation followed a cold Rust build; the recorded valid runs used a built test binary and a running MinIO process, with each operation warmed once. Host activity and filesystem/cache state were not controlled, explaining variation in 0 ms results. **MinIO is not a celld-qualified backend, and these are not production S3 latency guarantees.** A production S3 target needs measurements on its actual bucket and latency profile.

### Approved numerical regression gate

The user approved this exact gate on 2026-10-01 for **128 accepted State writes / 24 resources with +10 ms per bucket response on local MinIO**: worst-of-five end-to-end latency at most **400 ms old resource lookup, 40 ms recent resource lookup, 25 ms output lookup, 450 ms resource listing, and 800 ms replaced-resource reads**. These are the previously proposed limits, unchanged. They ask history-sensitive reads to stay roughly within twice the short-history measurements, rather than accepting the observed 1.5–4 s at 128 writes; recent and output limits leave margin above the observed ~24 and ~12 ms. Five samples make this a repeatable local regression signal, not a reliable p95 SLO or a production S3 guarantee. The current pre-optimization baseline exceeds the approved old/list/replaced limits; the opt-in benchmark records rather than asserts them until the State read path is improved. Do not silently change the approved numbers when evaluating that work.

### Ticket 06 listing/replacement measurements

On the ticket 06 worktree (local MinIO on 127.0.0.1:29164), the opt-in HTTP benchmark passed with one bucket request and response per measured list and replaced read in every case. These are worst-of-five end-to-end milliseconds; the same single-response delay profile and five serial samples apply. Occasional ~40 ms host scheduling spikes occurred across *all* operations at the larger sizes, including resource/output GETs; this run was not isolated from other host activity.

| Accepted writes / resources | Extra response delay | List worst-of-five ms | Replaced worst-of-five ms | Paired requests/responses each |
| --- | --- | --- | --- | --- |
| 16 / 4 | 0 / 10 ms | 0.99 / 11.99 | 0.86 / 11.94 | 1 / 1 |
| 48 / 12 | 0 / 10 ms | 0.93 / 11.68 | 0.88 / 12.17 | 1 / 1 |
| 128 / 24 | 0 / 10 ms | 1.06 / 12.30 | 0.90 / 12.24 | 1 / 1 |
| 128 / 48 | 0 / 10 ms | 43.99 / 54.08 | 44.04 / 55.88 | 1 / 1 |
| 192 / 96 | 0 / 10 ms | 1.29 / 54.85 | 1.35 / 13.86 | 1 / 1 |

At the approved 128/24 +10 ms gate, worst-of-five old/recent/output/list/replaced were **12.45 / 12.36 / 12.36 / 12.30 / 12.24 ms**, all under the unchanged **400 / 40 / 25 / 450 / 800 ms** limits. For 48 and 96 resources, list and replaced still require one bucket read rather than growing with the number of resources; the recorded worst-of-five values remain below the approved 24-resource list/replaced limits even with host spikes. This demonstrates a request-count and local-latency improvement beyond 24 resources, not a production S3 SLO or a controlled before/after comparison at those larger sizes. Write amplification from materialized snapshots is outside this read benchmark.

The opt-in `mixed_raw_and_snapshot_listing_latency` case (ticket 06 review fix at `a6affa7`) seeded **24 untouched raw JSON resources** directly in a disposable bucket, then committed one additional replacement resource through the HTTP API under a Stack lease. After setup, a serial run on local MinIO at 127.0.0.1:29164 with **+10 ms per bucket response**, one warmup and five HTTP samples per operation measured **130 ms list / 133 ms replaced worst-of-five** (rounded; 129.96 / 132.58 ms unrounded). Each slowest sample had **51 paired requests and responses**: aggregate traffic includes the raw-key fallback, which resolves keys with bounded concurrency rather than 51 serial responses. This is a mixed-stage regression observation, not an extension of the approved fresh-stage gate or a production S3 guarantee.

### Existing State test verification

Before the rebase, head `27e6502` ran `cargo test --test state_service` with 19/21 passing: `a_late_stage_delete_cannot_erase_a_successor_after_restart` failed at `tests/state_service.rs:1131` and `a_late_whole_stack_batch_cannot_erase_recreated_state` failed at `:1286`, both at `assert!(start.elapsed() < Duration::from_secs(2))`. With `RUST_TEST_THREADS=1`, 20/21 passed; the whole-stack test failed at `:1286` again. That same test also failed in an isolated invocation (0/1). Its spawned threads subsequently reported `SendError` because the assertion aborted their receiver. These results are not proof that the proxy caused the failure.

For a comparable check, a disposable **archive of base `360338c`** (original proxy) and head `27e6502` (instrumented proxy) were run sequentially against **the same pinned MinIO process/port**, with no simultaneous tests. The isolated whole-stack test passed on base and head (1/1 each, ~1.88 s test runtime). The complete suite passed base and head both with `RUST_TEST_THREADS=1` (21/21 each, ~95 s) and with default parallelism (21/21 each, ~31 s). No regression reproduced under those comparable conditions. Load during the earlier failures was not recorded, so this bounded check cannot establish that either version always meets the 2 s timing assertion under contention. No State-test timing threshold or shared-proxy hold/refuse behavior was changed for this ticket.
