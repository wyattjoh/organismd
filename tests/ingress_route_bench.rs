//! Opt-in real Ingress HTTP characterization; see docs/ingress-route-benchmark.md.
mod harness;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use harness::{Daemon, DaemonConfig, Harness, bucket_exists};
use serde_json::json;

const COUNTS: [usize; 6] = [10, 25, 50, 55, 60, 100];
const HOSTS_PER_APP: usize = 3;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const SETUP_TIMEOUT: Duration = Duration::from_secs(90);
const CASE_TIMEOUT: Duration = Duration::from_secs(60);
const STRESS_TIMEOUT: Duration = Duration::from_secs(180);

// TCP connect and response parsing are deliberately identical for Ingress and
// direct Node traffic. Each request uses a new connection, with no client pool.
fn get(address: &str, host: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(address).expect("connect to HTTP listener");
    stream.set_read_timeout(Some(REQUEST_TIMEOUT)).unwrap();
    stream.set_write_timeout(Some(REQUEST_TIMEOUT)).unwrap();
    write!(
        stream,
        "GET / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .expect("read HTTP response");
    let (headers, body) = response.split_once("\r\n\r\n").expect("HTTP headers");
    let status = headers.split(' ').nth(1).unwrap().parse().unwrap();
    (status, body.to_string())
}

fn create(daemon: &Daemon, index: usize) {
    let name = format!("app-{index:03}");
    let hosts: Vec<String> = (0..HOSTS_PER_APP)
        .map(|n| format!("{name}-{n}.test"))
        .collect();
    let (status, body) = daemon.request(
        "POST",
        "/apps",
        Some(json!({ "name": name, "hosts": hosts, "memoryMb": 128, "placementWeight": 1 })),
    );
    assert_eq!(status, 201, "{name}: {body}\n{}", daemon.logs());
}

fn hosts(daemon: &Daemon, app: &str, hosts: &[&str], nodes: usize) {
    let (status, body) = daemon.request(
        "PATCH",
        &format!("/apps/{app}"),
        Some(json!({ "hosts": hosts, "nodes": nodes })),
    );
    assert_eq!(status, 200, "{app}: {body}\n{}", daemon.logs());
}

fn commit(daemon: &Daemon, app: &str, source: &str) {
    let (status, body) = daemon.request(
        "POST",
        "/artifacts",
        Some(json!({
            "module": { "name": "worker.js", "content": source },
            "config": { "compatibility_date": "2026-09-01" }
        })),
    );
    assert_eq!(status, 201, "stage: {body}");
    let (status, body) = daemon.request(
        "POST",
        &format!("/apps/{app}/commit"),
        Some(json!({ "artifact": body["id"] })),
    );
    assert_eq!(status, 200, "{app}: {body}\n{}", daemon.logs());
}

fn node(daemon: &Daemon, app: &str, index: usize) -> (String, u32) {
    let (status, body) = daemon.request("GET", &format!("/apps/{app}"), None);
    assert_eq!(status, 200, "{body}");
    let node = &body["nodes"][index];
    assert_eq!(node["healthy"], true, "{app}: {body}");
    (
        format!("127.0.0.1:{}", node["publicPort"].as_u64().unwrap()),
        node["pid"].as_u64().unwrap() as u32,
    )
}

fn assert_pair_turns(ingress: &str) {
    let responses: Vec<_> = (0..6).map(|_| get(ingress, "pair.test")).collect();
    assert!(
        responses.iter().all(|(status, _)| *status == 200),
        "{responses:?}"
    );
    for turn in 0..4 {
        assert_ne!(responses[turn].1, responses[turn + 1].1, "{responses:?}");
        assert_eq!(responses[turn].1, responses[turn + 2].1, "{responses:?}");
    }
}

fn all_node_pids(daemon: &Daemon, count: usize) -> Vec<Vec<u32>> {
    (0..count)
        .map(|index| {
            let (status, app) = daemon.request("GET", &format!("/apps/app-{index:03}"), None);
            assert_eq!(status, 200, "{app}");
            app["nodes"]
                .as_array()
                .expect("Node list")
                .iter()
                .map(|node| node["pid"].as_u64().expect("running Node pid") as u32)
                .collect()
        })
        .collect()
}

// /proc/<pid>/stat fields 14+15, after the closing ')' to tolerate spaces in comm.
fn cpu_ticks(pid: u32) -> u64 {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).expect("process CPU stat");
    let fields: Vec<_> = stat
        .rsplit_once(") ")
        .unwrap()
        .1
        .split_whitespace()
        .collect();
    fields[11].parse::<u64>().unwrap() + fields[12].parse::<u64>().unwrap()
}

fn measure(
    daemon: &Daemon,
    label: &str,
    target: (&str, &str),
    expected_status: u16,
    expected_bodies: &[&str],
    node_pids: &[u32],
    samples: usize,
) {
    assert!(
        samples >= 100 && samples % 2 == 0,
        "sample count must be even for round-robin"
    );
    let (address, host) = target;
    let deadline = Instant::now() + CASE_TIMEOUT;
    // Warm the listener and Worker before timing. Routing turns are checked
    // separately; celld may reset a Worker's process-local UUID mid-window.
    for _ in 0..20 {
        assert_eq!(get(address, host).0, expected_status, "{label}");
    }
    let before_daemon = cpu_ticks(daemon.pid());
    let before_nodes: u64 = node_pids.iter().map(|pid| cpu_ticks(*pid)).sum();
    let wall_start = Instant::now();
    let mut times = Vec::with_capacity(samples);
    for i in 0..samples {
        assert!(
            Instant::now() < deadline,
            "{label}: request window exceeded {CASE_TIMEOUT:?}"
        );
        let start = Instant::now();
        let (status, body) = get(address, host);
        times.push(start.elapsed().as_secs_f64() * 1_000.0);
        assert_eq!(status, expected_status, "{label}: {body}");
        if !expected_bodies.is_empty() {
            assert_eq!(
                body,
                expected_bodies[i % expected_bodies.len()],
                "{label}: unexpected response"
            );
        } else if expected_status == 200 {
            assert!(!body.is_empty(), "{label}: empty Worker response");
        }
    }
    let wall = wall_start.elapsed();
    let daemon_ticks = cpu_ticks(daemon.pid()) - before_daemon;
    let node_ticks = node_pids.iter().map(|pid| cpu_ticks(*pid)).sum::<u64>() - before_nodes;
    // Health polling, Bucket-lease renewal and other daemon activity also
    // consume CPU without measured requests. Sample an equally long idle
    // interval immediately afterward; report both raw and baseline-adjusted
    // values rather than attributing all daemon CPU to Host routing.
    let idle_start = Instant::now();
    let idle_before = cpu_ticks(daemon.pid());
    std::thread::sleep(wall);
    let idle_ticks = cpu_ticks(daemon.pid()) - idle_before;
    let idle_wall = idle_start.elapsed();
    times.sort_by(f64::total_cmp);
    // SAFETY: sysconf reads the process's clock-tick configuration.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
    assert!(hz > 0.0);
    let us_per_tick = 1_000_000.0 / hz / samples as f64;
    let adjusted =
        daemon_ticks as f64 - idle_ticks as f64 * wall.as_secs_f64() / idle_wall.as_secs_f64();
    println!(
        "{label},{samples},{:.4},{:.4},{:.4},{:.3},{:.2},{:.2},{:.2},{:.2}",
        times[samples / 2],
        times[(samples * 95 / 100).min(samples - 1)],
        times[(samples * 99 / 100).min(samples - 1)],
        wall.as_secs_f64(),
        daemon_ticks as f64 * us_per_tick,
        idle_ticks as f64 * us_per_tick,
        adjusted * us_per_tick,
        node_ticks as f64 * us_per_tick
    );
}

#[test]
#[ignore = "run explicitly with devenv MinIO; optionally starts up to 101 celld Nodes"]
fn ingress_host_routing() {
    let max_apps = std::env::var("ORGANISM_INGRESS_BENCH_MAX_APPS")
        .map(|value| value.parse::<usize>().expect("integer max App count"))
        .unwrap_or(50);
    assert!(
        COUNTS.contains(&max_apps),
        "max App count must be 10, 25, 50, 55, 60 or 100"
    );
    let samples = std::env::var("ORGANISM_INGRESS_BENCH_SAMPLES")
        .map(|value| value.parse::<usize>().expect("integer sample count"))
        .unwrap_or(2000);
    let cpu_samples = std::env::var("ORGANISM_INGRESS_BENCH_CPU_SAMPLES")
        .map(|value| value.parse::<usize>().expect("integer CPU sample count"))
        .unwrap_or(10_000);
    let harness = Harness::start();
    let bucket = harness.bucket();
    eprintln!(
        "benchmark_bucket={} endpoint={}",
        bucket.name, harness.minio.endpoint
    );
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            budget_memory_mb: Some(16384),
            budget_placement_weight: Some(128),
            request_timeout: Some(Duration::from_secs(10)),
            ..DaemonConfig::default()
        },
    );
    let ingress = daemon.ingress_address();
    println!(
        "case,samples,p50_ms,p95_ms,p99_ms,wall_s,daemon_cpu_us_per_request,idle_daemon_cpu_us_per_request,adjusted_daemon_cpu_us_per_request,node_cpu_us_per_request"
    );
    // No Apps means no Nodes and no Worker. This is only the HTTP + unknown
    // route CPU control; configured Apps necessarily spawn Nodes.
    measure(
        &daemon,
        "0_unknown_control",
        (&ingress, "unknown.test"),
        404,
        &[],
        &[],
        cpu_samples,
    );
    let mut start = 0;
    for count in COUNTS.into_iter().take_while(|count| *count <= max_apps) {
        let setup_deadline = Instant::now() + SETUP_TIMEOUT;
        let stress_deadline = Instant::now() + STRESS_TIMEOUT;
        for index in start..count {
            assert!(
                Instant::now() < setup_deadline,
                "{count} Apps: setup exceeded {SETUP_TIMEOUT:?}"
            );
            eprintln!("setup: creating App {}/{}", index + 1, count);
            create(&daemon, index);
            assert!(
                Instant::now() < setup_deadline,
                "{count} Apps: setup exceeded {SETUP_TIMEOUT:?}"
            );
        }
        eprintln!("setup: {count} Apps ready");
        // An older healthy App remains live after the newer App claims its Host.
        if count == COUNTS[0] {
            hosts(
                &daemon,
                "app-000",
                &["old.test", "contested.test", "app-000-2.test"],
                1,
            );
            commit(
                &daemon,
                "app-000",
                "export default { fetch() { return new Response('old'); } };",
            );
            hosts(
                &daemon,
                "app-001",
                &["single.test", "app-001-1.test", "app-001-2.test"],
                1,
            );
            commit(
                &daemon,
                "app-001",
                "export default { fetch() { return new Response('single'); } };",
            );
            // Update a later App's claim (without changing its creation order).
            hosts(
                &daemon,
                "app-009",
                &["contested.test", "pair.test", "app-009-2.test"],
                2,
            );
            commit(
                &daemon,
                "app-009",
                "let id; export default { fetch() { id ??= crypto.randomUUID(); return new Response(id); } };",
            );
        }
        let starting_pids = all_node_pids(&daemon, count);
        let (single_addr, single_pid) = node(&daemon, "app-001", 0);
        let (old_addr, _) = node(&daemon, "app-000", 0);
        let (pair_a, pid_a) = node(&daemon, "app-009", 0);
        let (pair_b, pid_b) = node(&daemon, "app-009", 1);
        let a = get(&pair_a, "pair.test").1;
        let b = get(&pair_b, "pair.test").1;
        assert_ne!(a, b);
        assert_eq!(get(&old_addr, "contested.test"), (200, "old".into()));
        let (status, body) = get(&ingress, "contested.test");
        assert_eq!(status, 200);
        assert!(
            [a.as_str(), b.as_str()].contains(&body.as_str()),
            "newest App must win: {body}"
        );
        // Worker isolates may reset a module-global UUID without a Node
        // restart. Check routing turns around each timed window rather than
        // mistaking that reset for a change to the selected Node.
        assert_pair_turns(&ingress);
        let tag = |case: &str| format!("{count}_{case}");
        assert!(
            count <= 50 || Instant::now() < stress_deadline,
            "{count} Apps: stress stage exceeded {STRESS_TIMEOUT:?}"
        );
        measure(
            &daemon,
            &tag("unknown"),
            (&ingress, "unknown.test"),
            404,
            &[],
            &[],
            cpu_samples,
        );
        measure(
            &daemon,
            &tag("unavailable"),
            (&ingress, &format!("app-{:03}-0.test", count - 2)),
            503,
            &[],
            &[],
            samples,
        );
        measure(
            &daemon,
            &tag("single_direct"),
            (&single_addr, "single.test"),
            200,
            &["single"],
            &[single_pid],
            samples,
        );
        measure(
            &daemon,
            &tag("single_ingress"),
            (&ingress, "single.test"),
            200,
            &["single"],
            &[single_pid],
            samples,
        );
        // Direct Node requests are a Worker + HTTP baseline with no Ingress.
        measure(
            &daemon,
            &tag("pair_direct"),
            (&pair_a, "pair.test"),
            200,
            &[],
            &[pid_a],
            samples,
        );
        assert_pair_turns(&ingress);
        measure(
            &daemon,
            &tag("contested"),
            (&ingress, "contested.test"),
            200,
            &[],
            &[pid_a, pid_b],
            samples,
        );
        measure(
            &daemon,
            &tag("pair"),
            (&ingress, "pair.test"),
            200,
            &[],
            &[pid_a, pid_b],
            samples,
        );
        assert!(
            count <= 50 || Instant::now() < stress_deadline,
            "{count} Apps: stress stage exceeded {STRESS_TIMEOUT:?}"
        );
        assert_pair_turns(&ingress);
        let (status, winner) = get(&ingress, "contested.test");
        assert_eq!(status, 200);
        assert_ne!(winner, "old", "newest live claimant lost the Host");
        assert_eq!(
            all_node_pids(&daemon, count),
            starting_pids,
            "{count} Apps: a Node restarted during measurement; discard this scale"
        );
        start = count;
    }
    drop(daemon);
    let name = bucket.name.clone();
    drop(bucket);
    assert!(
        !bucket_exists(&name),
        "benchmark bucket {name} remains after cleanup"
    );
    eprintln!("benchmark_bucket_removed={name}");
}
