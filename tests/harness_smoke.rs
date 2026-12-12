mod harness;

use harness::{CELLD_VERSION, DaemonConfig, Harness, bucket_exists};

#[test]
fn harness_provides_isolated_bucket_and_pinned_celld() {
    let harness = Harness::start();

    let first = harness.bucket();
    let second = harness.bucket();
    assert_ne!(first.name, second.name);
    assert!(first.exists());
    assert!(second.exists());

    let output = harness
        .celld()
        .arg("version")
        .output()
        .expect("failed to run celld");
    assert!(output.status.success(), "celld version failed: {output:?}");
    assert_eq!(
        harness::without_allocator_warning(&output.stdout).trim(),
        format!("celld {CELLD_VERSION}"),
    );

    let name = first.name.clone();
    drop(first);
    assert!(!bucket_exists(&name));
}

#[test]
fn harness_daemon_uses_the_selected_sandbox_mode() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(&bucket, DaemonConfig::default());

    let (status, body) = daemon.request("GET", "/status", None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["sandbox"]["mode"], harness::sandbox_mode(), "{body}");
    assert_eq!(body["limits"]["mode"], "none", "{body}");
    assert!(
        daemon
            .logs()
            .contains("Instances run without cgroup memory ceilings")
    );
}

#[cfg(not(target_os = "linux"))]
#[test]
fn daemon_refuses_cgroup_mode_without_linux_delegation() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let output = harness.daemon_refusal(
        &bucket,
        DaemonConfig {
            limits_mode: Some("cgroup".into()),
            ..DaemonConfig::default()
        },
    );
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("cgroup v2 is available only on Linux"),
        "{error}"
    );
}

#[test]
fn app_requests_refuse_retired_placement_weight() {
    use serde_json::json;

    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    for weight in [json!(2), json!(null)] {
        let (code, error) = daemon.request(
            "POST",
            "/apps",
            Some(json!({"name":"retired", "placementWeight":weight})),
        );
        assert_eq!(code, 400, "{error}");
        assert!(error.to_string().contains("placementWeight"), "{error}");
    }
    daemon.create_app("shop");
    let (code, error) =
        daemon.request("PATCH", "/apps/shop", Some(json!({"placementWeight":null})));
    assert_eq!(code, 400, "{error}");
    assert!(error.to_string().contains("placementWeight"), "{error}");
}
