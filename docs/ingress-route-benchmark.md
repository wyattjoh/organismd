# Ingress Host-routing benchmark (ticket 08)

## Reproduce

`tests/ingress_route_bench.rs` is opt-in and changes no production routing. Run alone, without other tests/builds. It starts one real organismd on a disposable MinIO bucket, adds 10, 25 and 50 Apps incrementally (**default**); set `ORGANISM_INGRESS_BENCH_MAX_APPS=100` for the optional stress case. Each App has three Hosts, one Node except the newer claimant's two; an older claimant, an uncontested single-Node App and the newer two-Node claimant have committed minimal Workers. All other Apps have uncommitted Nodes and claim distinct Hosts. Each scale measures HTTP/1.1 requests on fresh TCP connections: unknown Host (404), uncommitted App (503), single live App (200), contested Host (200), healthy multi-Node App (200), and direct-to-Node HTTP Worker baselines. It checks the contested winner is the newest App and both healthy Nodes alternate, and rejects a scale if **any** Node changes PID, including uncommitted Nodes. No WebSockets or concurrent clients are sampled.

```sh
# Choose a free even MinIO API port (console uses the next port); never assume it is free.
ORGANISM_MINIO_PORT=29174 devenv up -d
# Bounded release-mode run (after compiling the release binary); no concurrent tests.
timeout 600 env ORGANISM_MINIO_PORT=29174 devenv shell -- cargo test --release --test ingress_route_bench -- --ignored --nocapture --test-threads=1
ORGANISM_MINIO_PORT=29174 devenv down
```

Use `ORGANISM_INGRESS_BENCH_SAMPLES` to change the default **2,000** requests per case after 20 warmups (minimum 100, even). For stress only: `ORGANISM_INGRESS_BENCH_MAX_APPS=100` and a separate explicit timeout; do not make stress part of CI. Setup prints progress every ten Apps to stderr. organismd and MinIO are stopped before leaving the test (unless an external timeout kills the test process; check for orphaned daemon/Node processes in that case). The reported `p50/p95/p99` are ordered-sample estimates, not SLOs; latency includes TCP connect, HTTP handling, and complete response. CPU uses `/proc/<pid>/stat` user+system ticks converted using `_SC_CLK_TCK`, divided by requests; `node_cpu_us_per_request` is only for the **selected committed Node(s)**, not all Nodes. For each measurement, an immediately following equal-duration idle interval estimates organismd's background CPU (Node health checks, Bucket-lease renewal); `adjusted_daemon_cpu_us_per_request` subtracts the idle rate and can be negative. CPU attribution has coarse 10-ms ticks and the idle rate can change rapidly with Node count. It is **not** a measurement of Host lookup CPU alone.

Unknown Host never calls a Worker or opens a Node connection, but includes Ingress HTTP parsing/response and concurrent daemon health work. For live traffic, **Ingress minus direct Node** latency includes Host lookup **plus** a second TCP connection, HTTP forwarding, and scheduling. It is an approximate aggregate Ingress increment, *not* isolated scan cost or a rigorous upper bound on every request: different sequential windows see different scheduling. Direct Node traffic still leaves the daemon's background tasks active. Node CPU and direct Worker latency are reported separately so their time is not mistaken for lookup time. The local MinIO service is not a celld-qualified backend and these results are not production S3 or high-concurrency guarantees.

## Environment and recorded runs

Linux 7.2.6 x86_64, AMD Ryzen AI MAX+ 395 (32 logical CPUs), 125 GiB RAM (~88 GiB available at inspection), local NVMe, Rust 1.98.1, pinned celld 0.6.0, MinIO `RELEASE.2025-10-15T17-29-55Z` at 127.0.0.1:29174, one organismd with 16,384-MB memory and 128 placement-weight budget (128 MB / weight 1 per Node). Release-optimized test + daemon binary, serial client, 2,000 samples/case; one disposable bucket per invocation. The CPU governor, caches, other *background* host activity and frequency were not pinned. Both isolated release invocations ran before the rebase from integration head `994d464`; production Ingress behavior was unchanged by the rebase to `26ddca0`. Both completed all 10–50 App scales with all Node PIDs stable. `A` was the run that subsequently attempted 100 Apps; `B` was the bounded default run, completed in 43 s. CPU figures below are µs of **aggregate CPU time** per request (so may exceed request wall time with parallel daemon work). Exact output for all cases:

| Run | Apps | Case | p50 / p95 / p99 ms | daemon CPU raw / idle / adjusted µs/req | selected Node CPU µs/req |
| --- | ---: | --- | --- | --- | ---: |
| A | 10 | unknown | 0.0474 / 0.0640 / 0.1199 | 315 / 100 / 215 | 0 |
| A | 10 | unavailable | 0.0390 / 0.0515 / 0.0996 | 270 / 20 / 250 | 0 |
| A | 10 | single direct | 0.0626 / 0.0981 / 0.2169 | 10 / 210 / -200 | 50 |
| A | 10 | single Ingress | 0.1035 / 0.1330 / 0.1823 | 760 / 295 / 465 | 60 |
| A | 10 | pair direct | 0.0700 / 0.1033 / 0.1920 | 10 / 280 / -270 | 55 |
| A | 10 | contested | 0.1271 / 0.2193 / 0.3482 | 975 / 175 / 800 | 80 |
| A | 10 | pair Ingress | 0.1199 / 0.1834 / 0.2822 | 945 / 570 / 376 | 70 |
| A | 25 | unknown | 0.0361 / 0.0485 / 0.0737 | 165 / 140 / 25 | 0 |
| A | 25 | unavailable | 0.0510 / 0.0709 / 0.1397 | 1,195 / 1,230 / -34 | 0 |
| A | 25 | single direct | 0.0676 / 0.0767 / 0.1190 | 1,305 / 765 / 541 | 45 |
| A | 25 | single Ingress | 0.1010 / 0.1593 / 0.3004 | 1,285 / 2,085 / -799 | 55 |
| A | 25 | pair direct | 0.0656 / 0.1030 / 0.2014 | 795 / 615 / 180 | 45 |
| A | 25 | contested | 0.1137 / 0.1820 / 0.4048 | 1,660 / 2,390 / -729 | 65 |
| A | 25 | pair Ingress | 0.1186 / 0.1763 / 0.2691 | 2,835 / 505 / 2,331 | 70 |
| A | 50 | unknown | 0.0623 / 0.0939 / 1.0487 | 5,180 / 5,020 / 170 | 0 |
| A | 50 | unavailable | 0.0679 / 0.1032 / 2.3119 | 5,075 / 5,110 / -26 | 0 |
| A | 50 | single direct | 0.1155 / 0.1502 / 1.6588 | 4,585 / 3,795 / 803 | 60 |
| A | 50 | single Ingress | 0.1520 / 0.8832 / 16.1846 | 19,445 / 19,490 / -44 | 90 |
| A | 50 | pair direct | 0.0842 / 0.1310 / 0.1886 | 2,415 / 2,205 / 211 | 50 |
| A | 50 | contested | 0.2556 / 1.4844 / 27.7728 | 33,700 / 32,655 / 1,054 | 135 |
| A | 50 | pair Ingress | 0.2642 / 1.4573 / 28.7060 | 32,175 / 32,175 / 6 | 140 |
| B | 10 | unknown | 0.0432 / 0.0519 / 0.0716 | 290 / 95 / 195 | 0 |
| B | 10 | unavailable | 0.0407 / 0.0514 / 0.0638 | 295 / 105 / 190 | 0 |
| B | 10 | single direct | 0.0643 / 0.1005 / 0.2023 | 465 / 15 / 450 | 55 |
| B | 10 | single Ingress | 0.1028 / 0.1710 / 0.3480 | 615 / 415 / 200 | 60 |
| B | 10 | pair direct | 0.0674 / 0.0991 / 0.1655 | 360 / 70 / 290 | 50 |
| B | 10 | contested | 0.1182 / 0.1813 / 0.3125 | 650 / 540 / 110 | 75 |
| B | 10 | pair Ingress | 0.1200 / 0.1731 / 0.2883 | 925 / 160 / 765 | 75 |
| B | 25 | unknown | 0.0494 / 0.0737 / 0.1431 | 540 / 445 / 95 | 0 |
| B | 25 | unavailable | 0.0519 / 0.0732 / 0.1294 | 1,235 / 840 / 396 | 0 |
| B | 25 | single direct | 0.0519 / 0.0763 / 0.1395 | 650 / 935 / -284 | 45 |
| B | 25 | single Ingress | 0.0890 / 0.1415 / 0.2355 | 1,275 / 1,395 / -119 | 45 |
| B | 25 | pair direct | 0.0656 / 0.0754 / 0.1334 | 1,255 / 885 / 371 | 50 |
| B | 25 | contested | 0.1224 / 0.1762 / 0.2962 | 2,775 / 1,290 / 1,486 | 70 |
| B | 25 | pair Ingress | 0.1213 / 0.1604 / 0.2311 | 2,590 / 1,755 / 836 | 65 |
| B | 50 | unknown | 0.0631 / 0.0948 / 7.6043 | 10,930 / 9,735 / 1,206 | 0 |
| B | 50 | unavailable | 0.0613 / 0.0915 / 0.9079 | 2,755 / 3,375 / -614 | 0 |
| B | 50 | single direct | 0.1113 / 0.3716 / 1.8558 | 5,175 / 3,540 / 1,636 | 60 |
| B | 50 | single Ingress | 0.1911 / 0.7596 / 12.9787 | 22,500 / 21,740 / 773 | 95 |
| B | 50 | pair direct | 0.1174 / 0.8964 / 2.0119 | 5,930 / 5,315 / 617 | 65 |
| B | 50 | contested | 0.2952 / 6.1953 / 40.1551 | 55,355 / 55,795 / -438 | 190 |
| B | 50 | pair Ingress | 0.2790 / 3.7578 / 44.7319 | 52,365 / 51,495 / 872 | 180 |

### Interpretation and decision

Unknown Host p50 increased from 0.043–0.047 ms at 10 Apps to 0.062–0.063 ms at 50; p95 was **0.094–0.095 ms at 50 Apps**. This path has **zero Worker time**, but still includes HTTP and scheduling; its ~15–20 µs p50 growth is *not* a pure scan slope. Single-live Ingress minus direct-Node **p50** was ~0.038–0.041 ms at 10, ~0.033–0.038 ms at 25, and ~0.037–0.080 ms at 50. That is the **entire extra Ingress path** in sequential samples, not lookup alone. The 50-App p95 for single live was 0.760–0.883 ms (direct baseline 0.150–0.372 ms). Contested/pair p95 at 50 varied widely (1.46–6.20 ms) while direct Worker p95 also ranged 0.131–0.896 ms; the differences are not evidence that an index removes those tails. All route outcomes and round-robin checks passed with stable Node identities in both isolated runs.

CPU **cannot** be attributed reliably to lookup here: at 50 Apps organismd idle CPU during the paired windows ranged from ~2,205 to ~55,795 µs *per measured request*, comparable to or larger than active CPU. Adjusted unknown-Host CPU was 170 vs 1,206 µs/request in A/B, whereas at 10 it was 215 vs 195; adjusted direct and routed samples sometimes went negative. With 50 Node health checks and variable scheduling, subtracting adjacent idle intervals is too noisy to establish a scan-specific CPU cost. High p99 at 50 also appears on direct Node requests (1.66–2.01 ms), so the tails are not wholly routing. Neither time subtraction nor CPU subtraction here constitutes a controlled indexed-vs-scan experiment.

**No-go for implementing a Host index from these data.** At the intended 10–50 App scale, the Worker-free unknown route stays sub-0.1 ms at p95 in both isolated release runs; the incremental single-live Ingress path at p50 remains tens of µs. An index cannot remove the rest of Ingress forwarding or the observed background health/scheduling load. **This is not proof that scan CPU is immaterial under saturation or that the large tail is harmless**: the data cannot isolate scan CPU or assign the 50-App tail to Host lookup. If a quantitative CPU/materiality threshold or a concurrent-load SLO is required, stop at this measurement and get a better isolated profile before approving a change. Keep the existing scan; any future index needs a separate decision and must retain newest *live* claim wins during Replacement/deletion and round-robin across healthy Nodes.

### Stress and excluded debug run

A, invoked with 100-App stress enabled, completed all 50-App cases but hit the **1,200-second hard timeout (exit 124)** before printing any 100-App result. The draft had no setup progress markers, so the last observed case was `50_pair`; the hang could be in 51–100 App creation, 100-App measurements, or cleanup. After timeout, inspection found **no remaining benchmark test process or child organismd/celld process**; MinIO on 29174 was still running and was reused for B. No claim about stress throughput is possible. The default now stops at 50; optional stress prints setup progress to help localize a bounded follow-up, but **was not rerun**.

After fetching `origin` and rebasing the clean branch onto local integration head `26ddca0`, `cargo fmt --all -- --check`, focused Clippy with `-D warnings`, release compilation and a **10-App / 200-sample release smoke run** all passed (404/503/200 outcomes, newest claimant and alternating Nodes checked). Its unknown/single-direct/single-Ingress p50 were 0.0397 / 0.0578 / 0.1020 ms; with only 200 samples, CPU ticks are coarse and this smoke run is not included in A/B's materiality assessment.

An earlier *debug* test run, while ticket 03 focused tests ran on another port, failed at `50_pair_direct` after a Node identity changed. Its 50-App unknown-Host p95 was **259.686 ms**, single-Ingress p95 **239.935 ms**, with raw daemon CPU near a second/request; those numbers were not isolated, did not subtract idle CPU and are excluded from the release decision. Do not interpret the debug run as evidence for an index.
