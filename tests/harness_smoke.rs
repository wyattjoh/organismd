mod harness;

use harness::{CELLD_VERSION, Harness, bucket_exists};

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
