//! Seam 2: the Alchemy provider package's stack tests, run against a real
//! organismd. This starts the daemon with its TCP API and runs
//! `packages/alchemy`'s `bun test test/stack`, which deploys, asserts and
//! destroys real stacks on isolated stages. The daemon brokers secrets, so
//! Workers with `Redacted` env values deploy.

mod harness;

use std::path::Path;
use std::process::Command;

use age::secrecy::ExposeSecret as _;
use harness::{DaemonConfig, Harness};

const TOKEN: &str = "stack-test-token";

#[test]
fn alchemy_stacks_deploy_through_organismd() {
    let package = Path::new(env!("CARGO_MANIFEST_DIR")).join("packages/alchemy");
    let install = Command::new("bun")
        .args(["install", "--frozen-lockfile"])
        .current_dir(&package)
        .output()
        .expect("run bun install; run the tests through `devenv test`");
    assert!(
        install.status.success(),
        "bun install failed:\n{}",
        String::from_utf8_lossy(&install.stderr)
    );

    let harness = Harness::start();
    let bucket = harness.bucket();
    // The container stack tests read organismd's log to tell the host's
    // known fence failure from a real one.
    let logs = tempfile::NamedTempFile::new().expect("create the daemon's log file");
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            api_token: Some(TOKEN.to_string()),
            // Brokers the stacks' secrets to their Workers.
            secrets_identity: Some(
                age::x25519::Identity::generate()
                    .to_string()
                    .expose_secret()
                    .to_string(),
            ),
            log_file: Some(logs.path().to_path_buf()),
            ..DaemonConfig::default()
        },
    );
    let remote = daemon.remote.expect("the daemon serves its TCP API");

    // ORGANISM_STACK_TESTS narrows the run to some test files, such as
    // `test/stack/bindings.test.ts`, for a faster loop.
    let tests = std::env::var("ORGANISM_STACK_TESTS").unwrap_or_else(|_| "test/stack".into());
    let output = Command::new("bun")
        .arg("test")
        .args(tests.split_whitespace())
        .current_dir(&package)
        .env("ORGANISM_URL", format!("http://{remote}"))
        .env("ORGANISM_API_TOKEN", TOKEN)
        .env("ORGANISM_TEST_INGRESS", daemon.ingress_address())
        .env("ORGANISM_TEST_BUCKET", &bucket.name)
        .env("ORGANISM_TEST_DAEMON_LOG", logs.path())
        .env("ORGANISM_TEST_S3_ENDPOINT", &harness.minio.endpoint)
        .env("ORGANISM_TEST_S3_REGION", &harness.minio.region)
        .env("ORGANISM_TEST_S3_ACCESS_KEY_ID", &harness.minio.access_key)
        .env(
            "ORGANISM_TEST_S3_SECRET_ACCESS_KEY",
            &harness.minio.secret_key,
        )
        .output()
        .expect("run bun test");
    // Say which stack tests skipped, such as the container ones on a host
    // without a usable container engine.
    for line in String::from_utf8_lossy(&output.stderr)
        .lines()
        .skip_while(|line| !line.contains("SKIPPED"))
        .take_while(|line| !line.trim().is_empty())
    {
        eprintln!("{line}");
    }
    assert!(
        output.status.success(),
        "stack tests failed ({}):\nstdout: {}\nstderr: {}\norganismd:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
        daemon.logs(),
    );
}
