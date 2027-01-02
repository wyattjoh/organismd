//! `organismctl cloudflare export` against a fake of Cloudflare: what is written to the file, and
//! that the Worker's own versions are deployed again however the export ends.

mod harness;

use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use harness::cloudflare_workers::{Copies, FakeCloudflareWorkers, Seen, Uploads};
use harness::signal;
use serde_json::{Value, json};
use tempfile::TempDir;

const ORGANISMCTL: &str = env!("CARGO_BIN_EXE_organismctl");
const TOKEN: &str = "a-cloudflare-token-of-the-test";

/// `ids::Ids::new("cloudflare:v1:shop:Room")` of "lobby" and "attic".
const LOBBY: &str = "28e7f7550cb3c409b95c0a5d35c838e12c21f00a2c8f94d22c4057f6375c8004";
const ATTIC: &str = "e8e63130a17e63c77b2f04f9577aedb7bf3ce4744adc2288697a8ec44d109507";

struct Export {
    fake: FakeCloudflareWorkers,
    directory: TempDir,
}

impl Export {
    /// Two named objects with data, a name without, and an object without a name.
    fn new() -> Self {
        let fake = FakeCloudflareWorkers::start();
        fake.object("lobby", 111);
        fake.object("attic", 222);
        fake.object("nameless", 333);
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("names"), "lobby\nghost\nattic\n").unwrap();
        Self { fake, directory }
    }

    fn out(&self) -> PathBuf {
        self.directory.path().join("rooms.ndjson")
    }

    fn command(&self, class: &str) -> Command {
        let mut command = Command::new(ORGANISMCTL);
        command
            .args(["cloudflare", "export", "shop", class])
            .arg("--names")
            .arg(self.directory.path().join("names"))
            .arg("--out")
            .arg(self.out())
            .env("ORGANISM_TEST_CLOUDFLARE_API", &self.fake.api)
            .env("CLOUDFLARE_API_TOKEN", TOKEN)
            .env("CLOUDFLARE_ACCOUNT_ID", "acct")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn with_url(&self, class: &str) -> Command {
        let mut command = self.command(class);
        command.args(["--url", &self.fake.worker]);
        command
    }

    fn run(&self) -> Output {
        self.with_url("Room").arg("--yes").output().unwrap()
    }

    fn start(&self) -> Child {
        self.with_url("Room").arg("--yes").spawn().unwrap()
    }

    /// Waits until the fake got a request that `is`.
    fn wait_for(&self, is: impl Fn(&Seen) -> bool) {
        let until = Instant::now() + Duration::from_secs(20);
        while !self.fake.state().seen.iter().any(&is) {
            assert!(Instant::now() < until, "the request never came");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The versions each deployment that was asked for has.
    fn deployed(&self) -> Vec<Value> {
        let state = self.fake.state();
        let asked = (state.seen.iter())
            .filter(|seen| seen.method == "POST" && seen.path.contains("/deployments"));
        asked
            .map(|seen| {
                let body = seen.json();
                assert_eq!(body["code_update_strategy"], json!({ "mode": "immediate" }));
                body["versions"].clone()
            })
            .collect()
    }

    fn changed_nothing(&self) {
        let state = self.fake.state();
        let changing = state.seen.iter().find(|seen| seen.method != "GET");
        assert!(changing.is_none(), "{changing:?}");
    }

    fn live(&self) -> Vec<(String, f64)> {
        self.fake.state().deployments[0].clone()
    }
}

fn text(output: &Output) -> (String, String) {
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    (text(&output.stdout), text(&output.stderr))
}

/// Fails, says `expected` and leaves no file.
#[track_caller]
fn refused(export: &Export, output: &Output, expected: &str) {
    let (_, errors) = text(output);
    assert!(!output.status.success(), "{errors}");
    assert!(errors.contains(expected), "{expected:?} is not in {errors}");
    assert!(!export.out().exists(), "{errors}");
}

fn share(version: &str, percentage: f64) -> Value {
    json!({ "version_id": version, "percentage": percentage })
}

#[test]
fn the_named_objects_are_written_and_the_worker_is_restored() {
    let export = Export::new();
    let output = export.run();
    let (printed, errors) = text(&output);
    assert!(output.status.success(), "{errors}");

    let file = std::fs::read_to_string(export.out()).unwrap();
    let lines: Vec<Value> = file
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        lines[0],
        json!({
            "kind": "header", "format": 1, "class": "Room", "uniqueKey": "cloudflare:v1:shop:Room",
            "sqlite": true, "compatibilityDate": "2024-01-01",
            "compatibilityFlags": ["nodejs_compat"], "workerd": "cloudflare", "objects": 2,
        })
    );
    let ends: Vec<(&Value, &Value)> = (lines.iter())
        .filter(|line| line["kind"] == "objectEnd")
        .map(|line| (&line["id"], &line["alarm"]))
        .collect();
    assert_eq!(
        ends,
        [(&json!(LOBBY), &json!(111)), (&json!(ATTIC), &json!(222))]
    );
    assert_eq!(lines.last().unwrap()["objects"], 2);
    let mode = std::fs::metadata(export.out()).unwrap().permissions();
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777,
        0o600
    );

    assert!(printed.contains("Exported 2 Room objects"), "{printed}");
    assert!(errors.contains("\"ghost\""), "{errors}");
    assert!(
        errors.contains("1 object with data has no name"),
        "{errors}"
    );
    // The warnings, and the restore step that is there should this process be killed.
    for said in [
        "down",
        "crons",
        "queues",
        "Workflows",
        "wrangler versions deploy v1@100%",
    ] {
        assert!(errors.contains(said), "{said} is not in {errors}");
    }

    assert_eq!(
        export.deployed(),
        [
            json!([share("copier-1", 100.0)]),
            json!([share("v1", 100.0)])
        ]
    );
    assert_eq!(export.live(), [("v1".to_string(), 100.0)]);

    let state = export.fake.state();
    assert!(
        !state.versions.contains_key("copier-1"),
        "the version stays"
    );
    let uploaded = (state.seen.iter())
        .find(|seen| seen.method == "POST" && seen.path.ends_with("/versions"))
        .unwrap()
        .json();
    assert_eq!(uploaded.get("migrations"), None);
    assert_eq!(uploaded.get("exports"), None);
    assert_eq!(uploaded["main_module"], "worker.js");
    assert_eq!(uploaded["compatibility_date"], "2024-01-01");
    assert_eq!(
        uploaded["compatibility_flags"],
        json!(["nodejs_compat", "rpc"])
    );
    assert_eq!(uploaded["limits"], json!({ "cpu_ms": 300_000 }));
    let bindings = uploaded["bindings"].as_array().unwrap();
    let of = |name: &str| bindings.iter().find(|binding| binding["name"] == name);
    for name in ["API_KEY", "MODE", "CONFIG"] {
        let inherit = json!({ "type": "inherit", "name": name, "version_id": "v1" });
        assert_eq!(of(name), Some(&inherit));
    }
    assert_eq!(of("CACHE"), None);
    assert_eq!(of("ORGANISM_OBJECTS").unwrap()["class_name"], "Room");
    assert_eq!(of("ORGANISM_RUN").unwrap()["type"], "plain_text");
    assert_eq!(of("ORGANISM_SECRET").unwrap()["type"], "secret_text");

    // The token goes to the API alone, and the secret only into the upload.
    let secret = of("ORGANISM_SECRET").unwrap()["text"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(secret.len(), 64);
    for seen in &state.seen {
        let all = format!("{} {} {}", seen.path, seen.headers, seen.body);
        assert_eq!(all.contains(TOKEN), !seen.worker, "{seen:?}");
        let upload = seen.method == "POST" && seen.path.ends_with("/versions");
        assert_eq!(all.contains(&secret), upload, "{seen:?}");
    }
    for said in [&printed, &errors, &file] {
        assert!(!said.contains(TOKEN) && !said.contains(&secret), "{said}");
    }
}

#[test]
fn a_split_deployment_is_restored_as_it_was() {
    let export = Export::new();
    {
        let mut state = export.fake.state();
        let version = state.versions["v1"].clone();
        state.versions.insert("v2".into(), version);
        state.deployments = vec![vec![("v1".into(), 10.0), ("v2".into(), 90.0)]];
    }
    let output = export.run();
    let (_, errors) = text(&output);
    assert!(output.status.success(), "{errors}");
    assert!(errors.contains("v1@10% v2@90%"), "{errors}");
    assert_eq!(
        export.deployed()[1],
        json!([share("v1", 10.0), share("v2", 90.0)])
    );
    let state = export.fake.state();
    let uploaded = (state.seen.iter())
        .find(|seen| seen.method == "POST" && seen.path.ends_with("/versions"))
        .unwrap();
    assert!(
        uploaded.body.contains("\"version_id\":\"v2\""),
        "{}",
        uploaded.body
    );
}

#[test]
fn what_cannot_be_exported_is_refused_before_any_upload() {
    let export = Export::new();
    let run = |command: &mut Command| command.output().unwrap();

    let output = run(&mut export.with_url("Room"));
    refused(&export, &output, "--yes");
    export.changed_nothing();

    let output = run(export.with_url("Hall").arg("--yes"));
    refused(&export, &output, "no Durable Object class Hall");

    let output = run(export.command("Room").arg("--yes"));
    refused(&export, &output, "--url");

    let output = run(export
        .with_url("Room")
        .arg("--yes")
        .env_remove("CLOUDFLARE_API_TOKEN"));
    refused(&export, &output, "CLOUDFLARE_API_TOKEN");

    let output = run(export
        .command("Room")
        .args(["--yes", "--url", "http://example.com"]));
    refused(&export, &output, "https");

    export.fake.state().namespaces[0]["use_sqlite"] = json!(false);
    let output = run(export.with_url("Room").arg("--yes"));
    refused(&export, &output, "key-value");
    export.fake.state().namespaces[0]["use_sqlite"] = json!(true);

    export.fake.state().versions.get_mut("v1").unwrap()["exports"] =
        json!({ "Room": { "type": "durable-object", "state": "expecting-transfer" } });
    let output = run(export.with_url("Room").arg("--yes"));
    refused(&export, &output, "expecting-transfer");

    export.fake.state().namespaces.clear();
    let output = run(export.with_url("Room").arg("--yes"));
    refused(&export, &output, "no Durable Object class Room");

    let mut missing = export.with_url("Room");
    let output = run(missing.arg("--yes").env("CLOUDFLARE_ACCOUNT_ID", "other"));
    refused(&export, &output, "no such Worker");
    export.changed_nothing();

    std::fs::write(export.out(), "kept").unwrap();
    let output = run(export.with_url("Room").arg("--yes"));
    assert!(!output.status.success());
    assert!(text(&output).1.contains("already exists"));
    assert_eq!(std::fs::read_to_string(export.out()).unwrap(), "kept");
    export.changed_nothing();
}

#[test]
fn an_earlier_copier_is_never_recorded_as_the_workers_own() {
    let export = Export::new();
    {
        let mut state = export.fake.state();
        let mut copier = state.versions["v1"].clone();
        (copier["bindings"].as_array_mut().unwrap())
            .push(json!({ "type": "plain_text", "name": "ORGANISM_RUN", "text": "earlier" }));
        state.versions.insert("stranded".into(), copier);
        state.deployments = vec![vec![("v1".into(), 90.0), ("stranded".into(), 10.0)]];
    }
    let output = export.run();
    refused(&export, &output, "earlier copier");
    export.changed_nothing();
}

#[test]
fn a_deployment_made_before_the_swap_is_not_replaced() {
    let export = Export::new();
    export.fake.state().uploads = Uploads::Meanwhile;
    let output = export.run();
    refused(&export, &output, "was deployed meanwhile");
    assert_eq!(export.deployed(), Vec::<Value>::new());
    assert!(!export.fake.state().versions.contains_key("copier-1"));
}

#[test]
fn an_upload_that_is_never_answered_is_warned_about() {
    let export = Export::new();
    export.fake.state().uploads = Uploads::Silent;
    let child = export.start();
    export.wait_for(|seen| seen.method == "POST" && seen.path.ends_with("/versions"));
    signal(child.id(), libc::SIGINT);
    let output = child.wait_with_output().unwrap();
    refused(&export, &output, "may have been uploaded");
    assert_eq!(export.deployed(), Vec::<Value>::new());
}

#[test]
fn a_version_made_from_the_copier_counts_as_not_restored() {
    let export = Export::new();
    export.fake.state().copies = Copies::Derived;
    let output = export.run();
    refused(&export, &output, "NOT restored");
    assert!(text(&output).1.contains("wrangler versions deploy v1@100%"));
    assert!(export.fake.state().versions.contains_key("copier-1"));
}

#[test]
fn a_copy_that_fails_is_restored_and_leaves_no_file() {
    for (copies, expected) in [
        (Copies::Fails, "the object broke"),
        (Copies::Drops, "ended before the object did"),
    ] {
        let export = Export::new();
        export.fake.state().copies = copies;
        let output = export.run();
        refused(&export, &output, expected);
        assert_eq!(export.deployed()[1], json!([share("v1", 100.0)]));
        assert!(!export.fake.state().versions.contains_key("copier-1"));
    }
}

#[test]
fn an_interrupt_during_the_export_restores_the_worker() {
    for number in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        let export = Export::new();
        export.fake.state().copies = Copies::Hangs;
        let mut child = export.start();
        export.wait_for(|seen| seen.path.ends_with("/export"));
        // A closed stderr must not keep it from restoring.
        drop(child.stderr.take());
        signal(child.id(), number);
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(1), "signal {number}");
        assert_eq!(
            export.live(),
            [("v1".to_string(), 100.0)],
            "signal {number}"
        );
        assert!(!export.out().exists());
    }
}

#[test]
fn a_swap_that_is_never_answered_is_restored_even_when_it_takes_effect_late() {
    let export = Export::new();
    export.fake.state().silent_swap = Some(Duration::from_secs(2));
    let child = export.start();
    export.wait_for(|seen| seen.method == "POST" && seen.path.contains("/deployments"));
    signal(child.id(), libc::SIGINT);
    let output = child.wait_with_output().unwrap();
    refused(&export, &output, "interrupted");
    assert_eq!(export.live(), [("v1".to_string(), 100.0)]);
    let v1 = json!([share("v1", 100.0)]);
    assert_eq!(export.deployed()[1..], [v1.clone(), v1]);
}

#[test]
fn a_restore_that_fails_prints_the_step_to_take() {
    let export = Export::new();
    export.fake.state().restore_fails = true;
    let output = export.run();
    let (_, errors) = text(&output);
    assert!(!output.status.success(), "{errors}");
    let after = errors.split_once("NOT restored").expect(&errors).1;
    for said in [
        "curl",
        "Bearer $CLOUDFLARE_API_TOKEN",
        "npx wrangler versions deploy v1@100% --name shop --durable-objects-code-update-mode immediate",
    ] {
        assert!(after.contains(said), "{said} is not in {after}");
    }
    assert!(!errors.contains(TOKEN));
    // The live version stays.
    assert!(export.fake.state().versions.contains_key("copier-1"));
}

#[test]
fn somebody_elses_deployment_is_left_alone() {
    let export = Export::new();
    export.fake.state().copies = Copies::Meanwhile;
    let output = export.run();
    refused(&export, &output, "somebody else");
    assert_eq!(export.deployed().len(), 1);
    assert_eq!(export.live(), [("v9".to_string(), 100.0)]);
}

#[test]
fn a_version_that_cannot_be_deleted_is_warned_about() {
    let export = Export::new();
    export.fake.state().delete_fails = true;
    let output = export.run();
    let (_, errors) = text(&output);
    assert!(output.status.success(), "{errors}");
    assert!(errors.contains("copier-1"), "{errors}");
}
