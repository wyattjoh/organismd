//! Seam 2: the Alchemy provider package's stack tests, run against a real
//! organismd. This starts the daemon with its TCP API and runs
//! `packages/alchemy`'s `bun test test/stack`, which deploys, asserts and
//! destroys real stacks on isolated stages. The daemon seals Commit binding sets, so
//! Workers with `Redacted` env values deploy, and joins a fake tailnet, so
//! Apps get Tailscale Services the tests can read from the fake Tailscale API.
//! It also has a `public` section for `example.test`, so Apps may ask for
//! public hostnames.
//! A second pass runs a few files against an organismd without Tailscale,
//! a third runs the failed-Roll file against one with a single port, and a
//! fourth the App machine file against one that gives each App a machine.

mod harness;

use std::path::Path;
use std::process::Command;

use age::secrecy::ExposeSecret as _;
use harness::{
    ACCESS_TOKEN, CLIENT_SECRET, DaemonConfig, FakePublic, FakeTailscaleApi, FakeTailscaled,
    Harness, free_blocks,
};
use serde_json::json;

const TOKEN: &str = "stack-test-token";

/// The files the second pass runs against an Organism without Tailscale:
/// what must behave the same there, and the console App's stack.
const PLAIN_STACK_TESTS: &[&str] = &[
    "test/stack/plain.test.ts",
    "test/stack/worker.test.ts",
    "test/stack/console.test.ts",
];

/// The files the third pass runs against an Organism without Tailscale whose
/// `portRange` holds one port block, whose slot B the test takes once an
/// App's first Instance has slot A, so the App's Rolls fail.
const ONE_BLOCK_STACK_TESTS: &[&str] = &["test/stack/roll.test.ts"];

/// The files the fourth pass runs against an Organism with
/// `tailscale.appMachines` on.
const MACHINE_STACK_TESTS: &[&str] = &["test/stack/machines.test.ts"];

/// Those of them that take the Landlock sandbox, which holds an App to the
/// tailnet destinations it declares.
const OUTBOUND_STACK_TESTS: &[&str] = &["test/stack/outbound.test.ts"];

/// The kind of Organism a pass runs its files against.
#[derive(Clone, Copy, PartialEq)]
enum Organism {
    Tailnet,
    Plain,
    OneBlock,
    Machines,
}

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
    let named = |files: &[&str]| -> Vec<String> {
        files
            .iter()
            .filter(|file| narrowed.as_ref().is_none_or(|tests| tests.contains(**file)))
            .map(|file| file.to_string())
            .collect()
    };
    let plain = named(PLAIN_STACK_TESTS);
    let one_block = named(ONE_BLOCK_STACK_TESTS);
    let mut machines = named(MACHINE_STACK_TESTS);
    if harness::sandbox_mode() == "landlock" {
        machines.extend(named(OUTBOUND_STACK_TESTS));
    }

    let harness = Harness::start();
    run_stack_tests(&harness, &package, &tests, Organism::Tailnet);
    if !plain.is_empty() {
        run_stack_tests(&harness, &package, &plain, Organism::Plain);
    }
    if !one_block.is_empty() {
        run_stack_tests(&harness, &package, &one_block, Organism::OneBlock);
    }
    if !machines.is_empty() {
        run_stack_tests(&harness, &package, &machines, Organism::Machines);
    }
}

/// Starts organismd on a fresh bucket as the kind of Organism `organism`
/// names and runs `tests` against it.
fn run_stack_tests(harness: &Harness, package: &Path, tests: &[String], organism: Organism) {
    let machines = organism == Organism::Machines;
    let tailscale = organism == Organism::Tailnet || machines;
    let one_block = (organism == Organism::OneBlock).then(|| free_blocks(1));
    let bucket = harness.bucket();
    // The container stack tests read organismd's log to tell the host's
    // known fence failure from a real one.
    let logs = tempfile::NamedTempFile::new().expect("create the daemon's log file");
    let tailscaled = FakeTailscaled::new("1.102.4");
    let tailscale_api = FakeTailscaleApi::start();
    let runtime = tempfile::TempDir::new().expect("create tailscaled's runtime directory");
    // Fake Pingap and cloudflared, which the public endpoint runs.
    let public = FakePublic::default();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            api_token: Some(TOKEN.to_string()),
            // Seals the stacks' native Commit binding sets.
            secrets_identity: Some(
                age::x25519::Identity::generate()
                    .to_string()
                    .expose_secret()
                    .to_string(),
            ),
            log_file: Some(logs.path().to_path_buf()),
            tailscale: tailscale
                .then(|| json!({ "apiUrl": tailscale_api.url, "appMachines": machines })),
            // Public hostnames under `example.test`, for `public.test.ts`.
            public: tailscale.then(|| public.config(&["example.test"])),
            port_range: one_block.map(|block| (block, block + 3)),
            // The console stack test's App reads the API from its Instance.
            sandbox_api_apps: vec!["console-live".to_string()],
            env: if tailscale {
                vec![
                    (
                        "PATH".to_string(),
                        format!("{}:{}", public.dir().display(), tailscaled.path()),
                    ),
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
    daemon.wait_restored();

    let mut command = Command::new("bun");
    command
        .arg("test")
        .args(tests)
        .current_dir(package)
        .env("ORGANISM_URL", format!("http://{remote}"))
        .env("ORGANISM_API_TOKEN", TOKEN)
        .env("ORGANISM_TEST_DAEMON_PID", daemon.pid().to_string())
        .env("ORGANISM_TEST_BUCKET", &bucket.name)
        .env("ORGANISM_TEST_DAEMON_LOG", logs.path())
        .env("ORGANISM_TEST_S3_ENDPOINT", &harness.store.endpoint)
        .env("ORGANISM_TEST_S3_REGION", &harness.store.region)
        .env("ORGANISM_TEST_S3_ACCESS_KEY_ID", &harness.store.access_key)
        .env(
            "ORGANISM_TEST_S3_SECRET_ACCESS_KEY",
            &harness.store.secret_key,
        );
    if tailscale {
        command
            .env("ORGANISM_TEST_TAILSCALE_API", &tailscale_api.url)
            .env("ORGANISM_TEST_TAILSCALE_TOKEN", ACCESS_TOKEN)
            // Where fake tailscaled announces its loopback Serve listener.
            .env(
                "ORGANISM_TEST_TAILSCALE_PROXY",
                daemon.data_dir.join("tailscale/fake-proxy.json"),
            )
            // Where organismd writes Pingap's config, so a stack test can
            // read the public routes it keeps.
            .env(
                "ORGANISM_TEST_PINGAP_DIR",
                daemon.data_dir.join("public/pingap"),
            );
    } else {
        command.env("ORGANISM_TEST_TAILSCALE", "off");
    }
    if machines {
        command.env("ORGANISM_TEST_APP_MACHINES", "on");
    }
    if let Some(block) = one_block {
        command.env("ORGANISM_TEST_ONE_BLOCK", block.to_string());
    }
    let status = command.status().expect("run bun test");
    let kind = match organism {
        Organism::Tailnet => "with Tailscale",
        Organism::Plain => "without Tailscale",
        Organism::OneBlock => "with one port block",
        Organism::Machines => "with App machines",
    };
    assert!(
        status.success(),
        "stack tests on an Organism {kind} failed ({status}):\norganismd:\n{}",
        daemon.logs(),
    );
}
