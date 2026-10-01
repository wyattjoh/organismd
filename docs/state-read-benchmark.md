# State read benchmark

Run the opt-in `tests/state_read_bench.rs` integration test against devenv's local MinIO. It starts organismd via the shared harness, writes State **through the HTTP API** under a Stack lease, measures GET requests over the Unix HTTP API, stops organismd and removes each unique test bucket. It never targets a live Organism. No new endpoint or State storage path is involved.

```sh
# In one terminal, start the checkout's pinned MinIO (stop with devenv down).
devenv up -d
# In another, with an explicit time bound:
timeout 1200 devenv shell -- cargo test --test state_read_bench -- --ignored --nocapture
```

Each case has 16/48/128 accepted Commits and 4/12/24 resources; the oldest resource has status `replaced`, later resources are round-robin updates, and every 16th Commit updates the output. The last Commit updates the output. The benchmark measures an old resource lookup, a recent resource lookup, an output lookup, listing names and reading replaced resources. A warmup followed by five serial samples per operation and profile prints median and worst-of-five (labeled `p95_ms`, nearest-rank p95) of **end-to-end** HTTP latency. Runs with 0 and 10 ms of additional latency *per MinIO HTTP response* through the harness proxy, with that delay switched on only after setup; MinIO's own local latency remains. `bucket_requests_min/max` and `bucket_responses_min/max` count upstream HTTP request lines and response status lines observed by the proxy during each API call (including GETs/listing and any concurrent Bucket-lease renewal), not TCP packets. Responses are delayed at the status line, including on reused keep-alive connections; verify response counts are close to request counts before treating the latency profile as valid. Compare the two profiles and these counts to distinguish latency from round trips and local/JSON/API overhead; `latency - requests * 10 ms` is only a rough upper bound on non-storage cost because listing fans out concurrently and MinIO has its own latency.

Record CPU/OS, available memory, storage and MinIO port, tool versions, cold/warm cache conditions and competing load with the results. Run the same cases again before choosing a numeric regression gate and before accepting a State-layout change. This is a **local MinIO regression signal**, not a production S3 latency guarantee; a production target needs measurements from a qualified bucket and its actual RTT profile. Do not turn this test into a default time-based CI assertion until a maintainer approves the target.
