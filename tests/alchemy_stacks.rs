//! Seam 2: the Alchemy provider package's stack tests, run against a real
//! organismd. This starts the daemon with its TCP API and runs
//! `packages/alchemy`'s `bun test test/stack`, which deploys, asserts and
//! destroys real stacks on isolated stages. The daemon brokers secrets, so
//! Workers with `Redacted` env values deploy, and joins a fake tailnet, so
//! Apps get Tailscale Services the tests can read from the fake Tailscale API.
//! A second pass runs a few files against an organismd without Tailscale.

mod harness;

use std::path::Path;
use std::process::Command;

use age::secrecy::ExposeSecret as _;
use harness::{
    ACCESS_TOKEN, CLIENT_SECRET, DaemonConfig, FakeTailscaleApi, FakeTailscaled, Harness,
};
use serde_json::json;

const TOKEN: &str = "stack-test-token";

/// The files the second pass runs against an Organism without Tailscale:
/// what must behave the same there, and the console App's stack.
const PLAIN_STACK_TESTS: &[&str] = &["test/stack/plain.test.ts", "test/stack/console.test.ts"];

#[test]
fn alchemy_stacks_deploy_through_organismd() {
    let packages = Path::new(env!("CARGO_MANIFEST_DIR")).join("packages");
    let package = packages.join("alchemy");
    let install = Command::new("bun")
        .args(["install", "--frozen-lockfile"])
        .current_dir(&packages)
        .output()
        .expect("run bun install; run the tests through `devenv test`");
    assert!(
        install.status.success(),
        "bun install failed:\n{}",
        String::from_utf8_lossy(&install.stderr)
    );

    // ORGANISM_STACK_TESTS narrows the run to some test files, such as
    // `test/stack/bindings.test.ts`, for a faster loop; the second pass then
    // runs only those of its files it names.
    let narrowed = std::env::var("ORGANISM_STACK_TESTS").ok();
    let tests: Vec<String> = match &narrowed {
        Some(tests) => tests.split_whitespace().map(String::from).collect(),
        None => vec!["test/stack".to_string()],
    };
    let plain: Vec<String> = PLAIN_STACK_TESTS
        .iter()
        .filter(|file| narrowed.as_ref().is_none_or(|tests| tests.contains(**file)))
        .map(|file| file.to_string())
        .collect();

    let harness = Harness::start();
    run_stack_tests(&harness, &package, &tests, true);
    if !plain.is_empty() {
        run_stack_tests(&harness, &package, &plain, false);
    }
}

/// Starts organismd on a fresh bucket, with a fake tailnet when `tailscale`
/// says so, and runs `tests` against it.
fn run_stack_tests(harness: &Harness, package: &Path, tests: &[String], tailscale: bool) {
    let bucket = harness.bucket();
    // The container stack tests read organismd's log to tell the host's
    // known fence failure from a real one.
    let logs = tempfile::NamedTempFile::new().expect("create the daemon's log file");
    let tailscaled = FakeTailscaled::new("1.102.4");
    let tailscale_api = FakeTailscaleApi::start();
    let runtime = tempfile::TempDir::new().expect("create tailscaled's runtime directory");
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
            tailscale: tailscale.then(|| json!({ "apiUrl": tailscale_api.url })),
            env: if tailscale {
                vec![
                    ("PATH".to_string(), tailscaled.path()),
                    (
                        "XDG_RUNTIME_DIR".to_string(),
                        runtime.path().display().to_string(),
                    ),
                    (
                        "ORGANISM_TAILSCALE_CLIENT_SECRET".to_string(),
                        CLIENT_SECRET.to_string(),
                    ),
                ]
            } else {
                Vec::new()
            },
            ..DaemonConfig::default()
        },
    );
    let remote = daemon.remote.expect("the daemon serves its TCP API");

    let mut command = Command::new("bun");
    command
        .arg("test")
        .args(tests)
        .current_dir(package)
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
        );
    if tailscale {
        command
            .env("ORGANISM_TEST_TAILSCALE_API", &tailscale_api.url)
            .env("ORGANISM_TEST_TAILSCALE_TOKEN", ACCESS_TOKEN);
    } else {
        command.env("ORGANISM_TEST_TAILSCALE", "off");
    }
    let status = command.status().expect("run bun test");
    let kind = if tailscale { "with" } else { "without" };
    assert!(
        status.success(),
        "stack tests on an Organism {kind} Tailscale failed ({status}):\norganismd:\n{}",
        daemon.logs(),
    );
}
