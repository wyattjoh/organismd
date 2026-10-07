# Ingress Host-routing benchmark (ticket 08)

## Reproduce

`tests/ingress_route_bench.rs` is opt-in and changes no production routing. Run alone, without other tests/builds. It starts one real organismd on a disposable MinIO bucket, adds 10, 25 and 50 Apps incrementally (**default**); set `ORGANISM_INGRESS_BENCH_MAX_APPS=55`, `60` or `100` for optional stress cases. Each App has three Hosts and one Node; an older claimant, an uncontested App and the newer claimant have committed minimal Workers. (The measurements below predate one Node per App and include a two-Node claimant.) All other Apps have uncommitted Nodes and claim distinct Hosts. Each scale measures HTTP/1.1 requests on fresh TCP connections: unknown Host (404), uncommitted App (503), single live App (200), contested Host (200), healthy multi-Node App (200), and direct-to-Node HTTP Worker baselines. It checks the contested winner is the newest App and both healthy Nodes alternate before and after timed windows, and rejects a completed scale if **any** Node changes PID, including uncommitted Nodes. A Worker's module-global random ID can reset independently of the Node PID; the alternating-response check may therefore invalidate a run even without a Node restart. No WebSockets or concurrent clients are sampled.

```sh
# Choose a free even MinIO API port (console uses the next port); never assume it is free.
ORGANISM_MINIO_PORT=29174 devenv up -d
# Bounded release-mode run (after compiling the release binary); no concurrent tests.
timeout 600 env ORGANISM_MINIO_PORT=29174 devenv shell -- cargo test --release --test ingress_route_bench -- --ignored --nocapture --test-threads=1
ORGANISM_MINIO_PORT=29174 devenv down
```

Use `ORGANISM_INGRESS_BENCH_SAMPLES` to change the default **2,000** requests per other case after 20 warmups (minimum 100, even); unknown-Host CPU windows (including a **zero-App, zero-Node** control) use `ORGANISM_INGRESS_BENCH_CPU_SAMPLES` (default 10,000; 2,000 in bounded stress attempts below). The zero-App control has no Worker or Node health checks, but *also no App Host claims to scan*: its CPU is HTTP handling plus an empty lookup, **not** 10–55 App scan CPU. The App model requires at least one Node per App, so a many-App/no-Node comparison cannot be made through the existing API. For stress, choose a max count and a separate external timeout; do not make stress part of CI. Setup prints the **exact disposable bucket name**, each App before creation, and readiness after each scale to stderr. Benchmark API reads time out after 10 s; a setup stage has a 90 s internal deadline, each request window 60 s, and a >50-App stage 180 s (checked between windows). A panicking test normally drops organismd and the bucket; a completed test additionally verifies the bucket is absent. **An external timeout can bypass Drop**: check for orphaned daemon/Node processes, then use the logged bucket name *only*, on the same MinIO port, to clean up and verify:

```sh
# Replace with the *exact* name printed by this run as benchmark_bucket=... .
BENCH_BUCKET='organism-test-REPLACE-WITH-EXACT-LOGGED-NAME'
# Inspect the value and the MinIO port before executing either command.
timeout 30 env ORGANISM_MINIO_PORT=29174 devenv shell -- mc rb --force "local/$BENCH_BUCKET"
timeout 30 env ORGANISM_MINIO_PORT=29174 devenv shell -- mc stat "local/$BENCH_BUCKET" # must fail: absent
```

Stop MinIO with `ORGANISM_MINIO_PORT=29174 devenv down` after checking cleanup. The previous 100-App timeout did not log its bucket name; its bucket cleanup was **not verified**. No unrelated bucket was deleted. The reported `p50/p95/p99` are ordered-sample estimates, not SLOs; latency includes TCP connect, HTTP handling, and complete response. CPU uses `/proc/<pid>/stat` user+system ticks converted using `_SC_CLK_TCK`, divided by requests; `node_cpu_us_per_request` is only for the **selected committed Node(s)**, not all Nodes. For each measurement, an immediately following equal-duration idle interval estimates organismd's background CPU (Node health checks, Bucket-lease renewal); `adjusted_daemon_cpu_us_per_request` subtracts the idle rate and can be negative. CPU attribution has coarse 10-ms ticks and the idle rate can change rapidly with Node count. Raw CPU divided by requests is a conservative **whole-daemon CPU-in-window** figure that includes background work, not a scan-only figure; adjusted CPU is only a noisy estimate and is **not** a measurement of Host lookup CPU alone. Isolating scan CPU at 10–50 Apps would require a profiler sampling `Supervisor::route`/`claimants` or scoped CPU instrumentation at that seam, plus matched background/forwarding controls. Neither was added in this measurement-only ticket.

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

**Go/no-go for an index is deferred: there is no evidence here that isolates material Host-scan latency or CPU, and no completed >50-App stress result. Do not implement an index on this evidence.** At the intended 10–50 App scale in A/B, the Worker-free unknown route stayed sub-0.1 ms at p95; this is not proof that scan CPU is immaterial under saturation or that the larger tails are harmless. An index cannot remove forwarding or health/scheduling work, and the data cannot assign the tails to Host lookup. The additional attempted stress measurements below show markedly worse *whole-daemon* load. If a quantitative CPU/materiality threshold or a concurrent-load SLO is required, stop here and obtain an isolated route/claimants CPU profile with stable health background before deciding. Keep the existing scan pending a separate decision; any future index must retain newest *live* claim wins during Replacement/deletion and round-robin across healthy Nodes.

### Stress and excluded debug run

A, invoked with 100-App stress enabled, completed all 50-App cases but hit the **1,200-second hard timeout (exit 124)** before printing any 100-App result. The draft had no setup progress markers, so the last observed case was `50_pair`; the hang could be in 51–100 App creation, 100-App measurements, or cleanup. After timeout, inspection found **no remaining benchmark test process or child organismd/celld process**; MinIO on 29174 was still running and was reused for B. No claim about stress throughput is possible. The default now stops at 50; optional stress prints setup progress to help localize a bounded follow-up, but **was not rerun**.

After fetching `origin` and rebasing the clean branch onto local integration head `26ddca0`, `cargo fmt --all -- --check`, focused Clippy with `-D warnings`, release compilation and a **10-App / 200-sample release smoke run** all passed (404/503/200 outcomes, newest claimant and alternating Nodes checked). Its unknown/single-direct/single-Ingress p50 were 0.0397 / 0.0578 / 0.1020 ms; with only 200 samples, CPU ticks are coarse and this smoke run is not included in A/B's materiality assessment.

An earlier *debug* test run, while ticket 03 focused tests ran on another port, failed at `50_pair_direct` after a Worker UUID changed. Its 50-App unknown-Host p95 was **259.686 ms**, single-Ingress p95 **239.935 ms**, with raw daemon CPU near a second/request; those numbers were not isolated, did not subtract idle CPU and are excluded from the release decision. Do not interpret the debug run as evidence for an index.

### Reviewer follow-up: bounded stress and CPU control (no completed stress scale)

On the same otherwise test-idle host and release toolchain, the revised benchmark logged its exact bucket and sampled unknown Host without any Apps/Nodes before setup. It also enforced per-request/setup/stress deadlines, printed progress before each App create, and checked cleanup. These were three **bounded attempts**, not successful full runs; all used three Hosts per App and the same Worker/Node fixture as A/B. The first used 10,000 unknown-Host requests at each scale; the last two used 2,000 to avoid prolonging load at >50 Apps. Every other case used 2,000 requests. Failed cases **must not** be interpreted as completed scales:

| Attempt / bucket | Last completed cases | Failure / cleanup |
| --- | --- | --- |
| C / `organism-test-2589285-0-1790901452051801967` | 0/10/25 unknown + other cases, 50 unknown through contested; 50 unknown p50/p95/p99 **0.0576/0.1062/2.3962 ms**, daemon CPU raw/idle/adjusted **6,305/6,378/-71 µs/request** | `50_pair` Worker UUID changed mid-window; test failed in 44.78 s. No >50 setup. Post-run `mc stat` found **bucket absent**. |
| D / `organism-test-2596449-0-1790901595037431008` | 60 setup completed; 60 unknown **0.0743/43.7752/85.1700 ms** (p50/p95/p99), unavailable p95 **46.8952 ms**, single direct p95 **1.0147 ms**, single Ingress p95 **68.7517 ms** | `60_pair_direct` Worker UUID changed mid-window; test failed in 109.99 s. No complete 60-App case set or post-window PID comparison. Post-run `mc stat` found **bucket absent**. |
| E / `organism-test-2619699-0-1790902399054777167` | 55 setup completed; 55 unknown **0.0744/0.3942/36.8802 ms**, unavailable p95 **2.2611 ms**, single direct p95 **0.1554 ms**, single Ingress p95 **48.5583 ms**, pair direct p95 **0.1578 ms** | Six-request alternation check after `55_pair_direct` found first response UUID differing from later replies on that turn; test failed in 73.88 s. No complete 55-App case set or post-window PID comparison. Post-run `mc stat` found **bucket absent**. |

D's 60-App unknown-Host daemon CPU raw/idle/adjusted was **116,950/116,610/342 µs/request**; E's 55-App unknown was **26,660/26,465/200 µs/request**. These raw numbers bound **all daemon CPU in the window per request**, including health work, not Host routing alone. Idle nearly equals active and the adjusted estimates are dwarfed by background variation. At zero Apps/Nodes, the no-Worker unknown-Host control's daemon raw/idle CPU was **20/0 µs/request** for C's 10,000-request window (p50/p95 **0.0490/0.0610 ms**); for D/E's 2,000-request windows it was **15/0 µs/request** (p50/p95 **0.0354/0.0435** and **0.0349/0.0534 ms**). Zero-App CPU covers HTTP and an empty lookup but does **not** estimate how much scanning 55 or 60 App claims costs. No matched *many-App/no-Node* condition is possible because each App must have a Node. The huge 55/60-App Ingress tails alongside elevated idle CPU and much smaller direct Worker tails warrant capacity/supervision profiling; these runs do not prove an index would help.

The random Worker UUID is an isolate-local value, **not** a Node PID. In D the timed direct-to-Node case failed its UUID assertion; in E six replies looked like `[a, b, c, b, c, b]` (which can occur if the first Node's Worker isolate resets), but no Node PID comparison ran after either panic. A/B's completed scales did check stable PIDs and turns. The revised timed windows no longer mistake a UUID reset for a Node restart; they check round-robin and newest claimant around the windows and compare all Node PIDs only for a fully completed scale. At 55 the surrounding round-robin check itself failed, so **there is no completed >50-App result and no verified stable-PID stress scale**. Do not loosen this invariant or extrapolate partial measurements to a pass. Further stress work needs a stable per-Node externally observable identity or a health/capacity investigation before another bounded run; neither belongs in a speculative Host-index change. After these three attempts, stop rather than rerun indefinitely.
