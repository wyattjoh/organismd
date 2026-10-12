//! Apps whose Durable Objects supervise containers on the host's container
//! engine. The tests that start containers need a reachable Docker or
//! Podman daemon and skip, saying so, without one.

mod harness;

use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use harness::{Daemon, DaemonConfig, Harness, only_worker, wait_until};
use serde_json::{Value, json};

const IMAGE: &str = "docker.io/library/busybox:1.37";
const CONTAINER_TIMEOUT: Duration = Duration::from_secs(60);
const ENGINE_TIMEOUT: Duration = Duration::from_secs(10);

/// Whether the docker CLI reaches a container engine; prints why a test
/// skips when it doesn't.
fn engine_reachable(test: &str) -> bool {
    let child = Command::new("docker")
        .args(["info", "--format", "{{.ServerVersion}}"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn();
    let reason = match child {
        Err(error) => format!("the docker CLI can't run: {error}"),
        Ok(mut child) => {
            let status = wait_until("docker info", ENGINE_TIMEOUT, || {
                child.try_wait().ok().flatten()
            });
            if status.success() {
                return true;
            }
            let mut stderr = String::new();
            std::io::Read::read_to_string(child.stderr.as_mut().unwrap(), &mut stderr).ok();
            format!("docker info failed: {}", stderr.trim())
        }
    };
    eprintln!("SKIPPED {test}: no container engine is reachable ({reason})");
    false
}

/// celld's warning when a Node can't fence its container bridges, after
/// which no container starts on it.
const UNFENCED: &str = "the container bridges are not fenced";

/// Classifies the fence failures App `app`'s Nodes logged. `Ok(Some(line))`
/// when every one is the known host problem, celld 0.6.0's `alpine:3.20`
/// fence image (nftables 1.0.9) segfaulting on the host's existing nftables
/// ruleset, so the test can't run here; `Ok(None)` when there is none; and
/// `Err(line)` for any other fence failure (a missing or unloadable image,
/// a network or engine error), which is a real failure.
fn host_cannot_fence(logs: &str, app: &str) -> Result<Option<String>, String> {
    let node = format!("[{app}/");
    let mut known = None;
    for line in logs
        .lines()
        .filter(|line| line.starts_with(&node) && line.contains(UNFENCED))
    {
        let segfault = line.contains("the fence container exited with 139")
            && line.contains("Segmentation fault");
        if !segfault {
            return Err(line.to_string());
        }
        known.get_or_insert_with(|| line.to_string());
    }
    Ok(known)
}

/// App names no other run on this host's engine shares, since celld names
/// and reaps containers by Node id (`<app>.<n>`).
fn unique(name: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    format!("{name}-{}-{nanos}", std::process::id())
}

/// The ids of the running containers of the App's Nodes.
fn containers(app: &str) -> Vec<String> {
    let output = Command::new("docker")
        .args(["ps", "-q", "--filter", &format!("label=celld.node={app}.0")])
        .output()
        .expect("run docker ps");
    assert!(output.status.success(), "docker ps: {output:?}");
    String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .map(str::to_string)
        .collect()
}

/// A Worker whose `Box` Durable Object runs a busybox HTTP server serving
/// `message`, and forwards every request to it.
fn boxed(message: &str, container: Value) -> Value {
    let worker = r#"
import { DurableObject } from "cloudflare:workers";

export class Box extends DurableObject {
  async fetch(request) {
    const container = this.ctx.container;
    if (!container.running) {
      container.start({
        entrypoint: ["sh", "-c", 'mkdir -p /www && echo "$MESSAGE" > /www/index.html && exec httpd -f -p 8080 -h /www'],
        env: { MESSAGE: this.env.MESSAGE },
      });
    }
    const port = container.getTcpPort(8080);
    let failure;
    for (let attempt = 0; attempt < 150; attempt++) {
      try {
        return await port.fetch("http://container/index.html");
      } catch (error) {
        failure = error;
        await new Promise((resolve) => setTimeout(resolve, 200));
      }
    }
    return new Response(`the container never answered: ${failure}`, { status: 502 });
  }
}

export default {
  fetch(request, env) {
    return env.BOX.get(env.BOX.idFromName("one")).fetch(request);
  },
};
"#;
    json!({
        "module": { "name": "worker.js", "content": worker },
        "config": {
            "compatibility_date": "2026-09-01",
            "vars": { "MESSAGE": message },
            "durable_objects": { "bindings": [{ "name": "BOX", "class_name": "Box" }] },
            "migrations": [{ "tag": "v1", "new_sqlite_classes": ["Box"] }],
            "containers": [container],
        },
    })
}

/// A daemon whose Nodes run unconfined, as container Apps need until the
/// sandbox grants them the engine.
fn unconfined() -> DaemonConfig {
    DaemonConfig {
        sandbox: Some("none".into()),
        ..DaemonConfig::default()
    }
}

#[test]
fn a_sandboxed_organism_refuses_containers() {
    if !harness::landlock_abi().is_some_and(|abi| abi >= 9) {
        println!("SKIPPED a_sandboxed_organism_refuses_containers: no Landlock ABI 9 here");
        return;
    }
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            sandbox: Some("landlock".into()),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("boxed");
    let artifact = daemon.stage(boxed(
        "x",
        json!({ "class_name": "Box", "image": IMAGE, "instance_type": "lite" }),
    ));
    let (status, body) = commit(&daemon, "boxed", &artifact);
    assert_eq!(status, 409, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("sandbox.mode"),
        "{body}"
    );
    assert!(bucket.keys("boxed/deploy").is_empty(), "{body}");
}

fn commit(daemon: &Daemon, app: &str, artifact: &str) -> (u16, Value) {
    daemon.request(
        "POST",
        &format!("/apps/{app}/commit"),
        Some(only_worker(app, artifact)),
    )
}

#[test]
fn apps_serve_their_own_containers_and_a_delete_reaps_only_its_own() {
    if !engine_reachable("apps_serve_their_own_containers_and_a_delete_reaps_only_its_own") {
        assert!(
            std::env::var_os("ORGANISM_REQUIRE_CONTAINER_SERVING").is_none(),
            "container serving is required but the engine is unreachable"
        );
        return;
    }
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(&bucket, unconfined());
    let (alpha, beta) = (unique("alpha"), unique("beta"));
    for app in [&alpha, &beta] {
        daemon.create_app(app);
        let artifact = daemon.stage(boxed(
            &format!("hello from {app}"),
            json!({ "class_name": "Box", "image": IMAGE, "instance_type": "lite" }),
        ));
        let (status, body) = commit(&daemon, app, &artifact);
        assert_eq!(status, 200, "commit {app}: {body}\n{}", daemon.logs());
    }

    for app in [&alpha, &beta] {
        let (status, body) = daemon.app_get(app, "/");
        if status != 200 {
            let logs = daemon.logs();
            let known = host_cannot_fence(&logs, app).unwrap_or_else(|line| {
                panic!("App {app}'s Node couldn't fence its container bridges: {line}\n{logs}")
            });
            let Some(line) = known else {
                panic!("App {app} answered {status}: {body}\n{logs}");
            };
            if std::env::var_os("ORGANISM_REQUIRE_CONTAINER_SERVING").is_some() {
                panic!(
                    "container serving is required but celld can't fence its container bridges: {line}"
                );
            }
            eprintln!(
                "SKIPPED apps_serve_their_own_containers_and_a_delete_reaps_only_its_own: the host's engine is reachable, but celld can't fence its container bridges here, so no container starts:\n{line}"
            );
            return;
        }
        assert_eq!(
            (status, body.trim()),
            (200, format!("hello from {app}").as_str()),
            "{}",
            daemon.logs()
        );
        assert_eq!(containers(app).len(), 1, "{app}'s container");
    }

    let (status, body) = daemon.request("DELETE", &format!("/apps/{alpha}"), None);
    assert_eq!(status, 204, "{body}");
    wait_until(
        "the deleted App's container to go",
        CONTAINER_TIMEOUT,
        || containers(&alpha).is_empty().then_some(()),
    );
    assert_eq!(containers(&beta).len(), 1, "the other App's container");
    let (status, body) = daemon.app_get(&beta, "/");
    assert_eq!(
        (status, body.trim()),
        (200, format!("hello from {beta}").as_str())
    );

    drop(daemon);
    assert!(containers(&beta).is_empty(), "a stopped daemon leaves none");
}

#[test]
fn a_dockerfile_image_is_refused() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(&bucket, unconfined());
    for image in ["./Dockerfile", "Dockerfile", "worker.js"] {
        let artifact = boxed("x", json!({ "class_name": "Box", "image": image }));
        let (status, body) = daemon.request("POST", "/artifacts", Some(artifact));
        assert_eq!(status, 400, "{image}: {body}");
        let error = body["error"].as_str().unwrap();
        assert!(error.contains("config.containers[0].image"), "{error}");
        assert!(error.contains("registry"), "{error}");
    }
    let artifact = boxed(
        "x",
        json!({ "class_name": "Box", "image": IMAGE, "instance_type": "huge" }),
    );
    let (status, body) = daemon.request("POST", "/artifacts", Some(artifact));
    assert_eq!(status, 400, "{body}");
    assert!(bucket.keys("_organism/artifacts").is_empty());
}

#[test]
fn an_app_cannot_set_the_container_engine() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(&bucket, unconfined());
    for key in [
        "DOCKER_HOST",
        "CELLD_CONTAINER_RUNTIME",
        "CELLD_CONTAINER_DNS",
    ] {
        let (status, body) = daemon.request(
            "POST",
            "/apps",
            Some(json!({
                "name": "shop",
                "env": { key: "unix:///tmp/elsewhere.sock" },
            })),
        );
        assert_eq!(status, 400, "{key}: {body}");
        assert!(body["error"].as_str().unwrap().contains(key), "{body}");
    }
    daemon.create_app("shop");
    let (status, body) = daemon.request(
        "PATCH",
        "/apps/shop",
        Some(json!({ "env": { "DOCKER_HOST": "unix:///tmp/elsewhere.sock" } })),
    );
    assert_eq!(status, 400, "{body}");
}

#[test]
fn a_commit_whose_containers_outgrow_the_nodes_is_refused() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    // The 2048 MB budget makes two Apps too small for a basic container,
    // regardless of the larger CI default used for serving tests.
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            budget_memory_mb: Some(2048),
            sandbox: Some("none".into()),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app_with(json!({ "name": "small", "memoryMb": 512 }));
    // basic is 1024 MB, more than the App's Node has.
    let artifact = daemon.stage(boxed(
        "x",
        json!({ "class_name": "Box", "image": IMAGE, "instance_type": "basic" }),
    ));
    let (status, body) = commit(&daemon, "small", &artifact);
    assert_eq!(status, 409, "{body}");
    let error = body["error"].as_str().unwrap();
    assert!(
        error.contains("512 MB") && error.contains("1280 MB"),
        "{error}"
    );
    assert!(
        bucket.keys("small/deploy").is_empty(),
        "a refused Commit deploys nothing"
    );

    // Without its own limit, the App's share of the 2048 MB budget fits.
    let (status, body) = daemon.request("PATCH", "/apps/small", Some(json!({ "memoryMb": null })));
    assert_eq!(status, 200, "{body}");
    daemon.create_app("neighbour");
    // Two Apps split the budget to 1024 MB each, below basic's 1280 MB.
    let (status, body) = commit(&daemon, "small", &artifact);
    assert_eq!(status, 409, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("1024 MB"),
        "{body}"
    );
}

/// Whether `pid` has exited: gone, or a zombie awaiting its new parent.
fn exited(pid: &str) -> bool {
    let state = pid.parse().ok().and_then(harness::process_state);
    matches!(state, None | Some('Z' | 'X'))
}

#[test]
fn a_deploy_that_times_out_leaves_no_engine_cli_running() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    // An engine CLI whose pull never finishes, recording each process.
    let engine = tempfile::TempDir::new().unwrap();
    let pids = engine.path().join("pids");
    let cli = engine.path().join("docker");
    std::fs::write(
        &cli,
        format!("#!/bin/sh\necho $$ >> {}\nexec sleep 600\n", pids.display()),
    )
    .unwrap();
    std::fs::set_permissions(&cli, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            containers: Some(json!({ "cli": cli })),
            sandbox: Some("none".into()),
            deploy_timeout_seconds: Some(3),
            ..Default::default()
        },
    );
    daemon.create_app("shop");
    let artifact = daemon.stage(boxed("x", json!({ "class_name": "Box", "image": IMAGE })));
    let (status, body) = commit(&daemon, "shop", &artifact);
    assert_eq!(status, 500, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("celld.deployTimeoutSeconds"),
        "{body}"
    );
    let started = std::fs::read_to_string(&pids).expect("celld deploy ran the engine CLI");
    assert!(!started.trim().is_empty());
    for pid in started.split_whitespace() {
        wait_until("the engine CLI to be killed", CONTAINER_TIMEOUT, || {
            exited(pid).then_some(())
        });
    }
}

#[test]
fn only_the_known_nftables_segfault_skips_the_container_test() {
    let warn = "2026-09-30T19:12:38Z  WARN celld::container: the container bridges are not fenced; no container starts on this node error=fence the container bridges:";
    let segfault = format!(
        "[alpha/0] {warn} the fence container exited with 139: Segmentation fault (core dumped)"
    );
    let logs = format!("[alpha/0] starting\n{segfault}\n");
    assert_eq!(
        host_cannot_fence(&logs, "alpha"),
        Ok(Some(segfault.clone()))
    );
    assert_eq!(host_cannot_fence("[alpha/0] starting\n", "alpha"), Ok(None));
    // Another App's failure says nothing about this one's Node.
    assert_eq!(host_cannot_fence(&logs, "beta"), Ok(None));
    assert_eq!(host_cannot_fence(&logs, "alph"), Ok(None));
    for other in [
        "load image celld-image:fc9e: the bucket has no deploy/images/fc9e.tar",
        "this deployment has no fence image; deploy it again with this celld",
        "create network celld failed with [500] driver failed",
        "the fence container exited with 1: Error: Could not process rule: Operation not permitted",
        "the fence container exited with 139",
    ] {
        let failure = format!("[alpha/0] {warn} {other}");
        let logs = format!("{segfault}\n{failure}\n");
        assert_eq!(host_cannot_fence(&logs, "alpha"), Err(failure), "{other}");
    }
}
