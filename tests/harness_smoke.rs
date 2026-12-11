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
fn harness_daemon_uses_unlimited_limits_and_the_selected_sandbox_mode() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(&bucket, DaemonConfig::default());

    let (status, body) = daemon.request("GET", "/status", None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["limits"]["mode"], "none", "{body}");
    assert_eq!(body["sandbox"]["mode"], harness::sandbox_mode(), "{body}");
}
