//! `organismctl cloudflare export` against a fake of Cloudflare: what is written to the file, and
//! that the Worker's own versions are deployed again however the export ends.

mod harness;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use harness::cloudflare_workers::{Copies, FakeCloudflareWorkers, Lands, Seen, Uploads};
use harness::layouts::serving;
use harness::{Harness, http_get, now_ms, signal, wait_until};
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
        "mail to an Email Worker fails",
        "Data in facets (ctx.facets) isn't copied, and the export can't tell whether there is any",
        "CLOUDFLARE_ACCOUNT_ID=acct npx wrangler",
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
fn a_copiers_secret_that_an_app_version_kept_is_left_out() {
    let export = Export::new();
    (export.fake.state().versions.get_mut("v1").unwrap()["bindings"].as_array_mut())
        .unwrap()
        .push(json!({ "type": "secret_text", "name": "ORGANISM_SECRET" }));
    let output = export.run();
    assert!(output.status.success(), "{}", text(&output).1);
    let state = export.fake.state();
    let uploaded = (state.seen.iter())
        .find(|seen| seen.method == "POST" && seen.path.ends_with("/versions"))
        .unwrap()
        .json();
    let secrets = (uploaded["bindings"].as_array().unwrap().iter())
        .filter(|binding| binding["name"] == "ORGANISM_SECRET");
    assert_eq!(secrets.count(), 1);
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
    export.fake.state().silent_swap = Some(Lands::After(Duration::from_secs(2)));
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
        "CLOUDFLARE_ACCOUNT_ID=acct npx wrangler versions deploy v1@100% --name shop --durable-objects-code-update-mode immediate",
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
    assert!(text(&output).1.contains("wrangler versions deploy v1@100%"));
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

#[test]
fn a_split_with_the_copier_in_it_is_restored_and_named() {
    let export = Export::new();
    export.fake.state().copies = Copies::Split;
    let output = export.run();
    refused(&export, &output, "moved");
    let errors = text(&output).1;
    assert!(errors.contains("v9, was replaced"), "{errors}");
    assert_eq!(export.deployed()[1], json!([share("v1", 100.0)]));
    assert_eq!(export.live(), [("v1".to_string(), 100.0)]);
    assert!(!export.fake.state().versions.contains_key("copier-1"));
}

#[test]
fn a_copier_that_the_url_does_not_show_counts_as_not_restored() {
    let export = Export::new();
    export.fake.state().copies = Copies::Unseen;
    let output = export.run();
    refused(&export, &output, "NOT restored");
    assert_eq!(export.deployed().len(), 1);
    assert!(export.fake.state().versions.contains_key("copier-1"));
}

#[test]
fn a_url_that_answers_no_more_is_not_taken_for_restored() {
    let export = Export::new();
    export.fake.state().copies = Copies::Deaf;
    let output = export.run();
    refused(&export, &output, "somebody else");
    let errors = text(&output).1;
    assert!(errors.contains("can't tell whether"), "{errors}");
}

#[test]
fn a_swap_that_takes_effect_after_the_restore_is_restored_again() {
    for lands in [Lands::AtProbe, Lands::AtDelete] {
        let export = Export::new();
        export.fake.state().silent_swap = Some(lands);
        let child = export.start();
        export.wait_for(|seen| seen.method == "POST" && seen.path.contains("/deployments"));
        signal(child.id(), libc::SIGINT);
        let output = child.wait_with_output().unwrap();
        refused(&export, &output, "interrupted");
        let errors = text(&output).1;
        assert_eq!(export.live(), [("v1".to_string(), 100.0)], "{errors}");
        assert!(errors.contains("runs its own versions again"), "{errors}");
        assert!(!errors.contains("of no use"), "{errors}");
        assert!(!export.fake.state().versions.contains_key("copier-1"));
    }
}

#[test]
fn a_swap_that_is_refused_deploys_nothing_more() {
    let export = Export::new();
    export.fake.state().swap_refused = true;
    let output = export.run();
    refused(&export, &output, "not allowed");
    assert_eq!(export.deployed().len(), 1);
    assert!(!export.fake.state().versions.contains_key("copier-1"));
}

#[test]
fn a_refused_swap_is_looked_at_again_before_anything_is_deployed() {
    let export = Export::new();
    {
        let mut state = export.fake.state();
        state.swap_refused = true;
        state.swap_refused_blind = 1;
    }
    let output = export.run();
    refused(&export, &output, "not allowed");
    assert_eq!(export.deployed().len(), 1);
}

#[test]
fn a_late_swap_over_somebody_elses_deployment_is_restored_and_named() {
    for lands in [Lands::AtProbe, Lands::AtDelete] {
        let export = Export::new();
        export.fake.state().silent_swap = Some(lands);
        let child = export.start();
        export.wait_for(|seen| seen.method == "POST" && seen.path.contains("/deployments"));
        {
            let mut state = export.fake.state();
            let version = state.versions["v1"].clone();
            state.versions.insert("v9".into(), version);
            state.deployments.insert(0, vec![("v9".into(), 100.0)]);
        }
        signal(child.id(), libc::SIGINT);
        let output = child.wait_with_output().unwrap();
        refused(&export, &output, "interrupted");
        let errors = text(&output).1;
        assert_eq!(export.live(), [("v1".to_string(), 100.0)], "{errors}");
        assert!(errors.contains("v9, was replaced"), "{errors}");
        assert!(!errors.contains("somebody else"), "{errors}");
    }
}

#[test]
fn a_worker_that_cannot_be_looked_at_is_not_said_to_be_restored() {
    let export = Export::new();
    {
        let mut state = export.fake.state();
        state.delete_fails = true;
        state.blind_after_delete = true;
    }
    let output = export.run();
    let errors = text(&output).1;
    assert!(!output.status.success(), "{errors}");
    assert!(errors.contains("NOT restored"), "{errors}");
    assert!(!errors.contains("runs its own versions"), "{errors}");
    assert!(!errors.contains("of no use"), "{errors}");
}

#[test]
fn only_the_durable_object_exports_are_uploaded() {
    let room = json!({ "type": "durable-object", "storage": "sqlite" });
    let old = json!({ "type": "durable-object", "state": "deleted" });
    let cached = json!({ "type": "worker", "cache": { "enabled": true } });
    for (exports, uploaded) in [
        (
            json!({ "default": cached, "Api": cached, "Room": room, "Old": old }),
            Some(json!({ "Room": room, "Old": old })),
        ),
        (json!({ "default": cached }), None),
    ] {
        let export = Export::new();
        export.fake.state().versions.get_mut("v1").unwrap()["exports"] = exports;
        let output = export.run();
        assert!(output.status.success(), "{}", text(&output).1);
        let state = export.fake.state();
        let upload = (state.seen.iter())
            .find(|seen| seen.method == "POST" && seen.path.ends_with("/versions"))
            .unwrap()
            .json();
        assert_eq!(upload.get("exports"), uploaded.as_ref());
    }
}

#[test]
fn an_export_of_a_type_that_is_not_known_is_refused_before_any_upload() {
    let export = Export::new();
    export.fake.state().versions.get_mut("v1").unwrap()["exports"] =
        json!({ "Mystery": { "type": "queue" } });
    let output = export.run();
    refused(&export, &output, "\"Mystery\"");
    export.changed_nothing();
}

#[test]
fn a_url_with_more_than_an_origin_is_refused_before_cloudflare_is_asked() {
    for rest in ["/app", "/?a=1", "/#top", "?"] {
        let export = Export::new();
        let url = format!("{}{rest}", export.fake.worker);
        let mut command = export.command("Room");
        let output = command.args(["--yes", "--url", &url]).output().unwrap();
        refused(&export, &output, "no path, query or fragment");
        assert!(export.fake.state().seen.is_empty(), "{rest}");
    }
}

#[test]
fn what_is_deployed_after_the_restore_is_not_taken_for_the_workers_own() {
    for (version, expected) in [("derived", "NOT restored"), ("v9", "somebody else")] {
        let export = Export::new();
        {
            let mut state = export.fake.state();
            let mut deployed = state.versions["v1"].clone();
            if version == "derived" {
                deployed["bindings"] = json!([{ "name": "ORGANISM_OBJECTS" }]);
            }
            state.versions.insert(version.into(), deployed);
            state.pending = Some((Lands::AtProbe, vec![(version.into(), 100.0)]));
        }
        let output = export.run();
        let errors = text(&output).1;
        assert!(!output.status.success(), "{errors}");
        assert!(errors.contains(expected), "{errors}");
        assert!(!errors.contains("runs its own versions"), "{errors}");
        assert_eq!(export.live(), [(version.to_string(), 100.0)]);
        assert_eq!(export.deployed().len(), 2);
    }
}

#[test]
fn what_the_copier_said_is_in_the_error_once_it_is_given_up_on() {
    let export = Export::new();
    export.fake.state().copies = Copies::Unready;
    let output = export.run();
    refused(&export, &output, "the object can't be reached: boom");
}

#[test]
fn an_answer_that_takes_over_a_minute_to_start_is_waited_for() {
    let export = Export::new();
    export.fake.state().copies = Copies::Slow;
    let output = export.run();
    assert!(output.status.success(), "{}", text(&output).1);
}

#[test]
fn names_that_all_hold_nothing_make_no_file() {
    let export = Export::new();
    std::fs::write(export.directory.path().join("names"), "ghost\n").unwrap();
    let output = export.run();
    refused(&export, &output, "none of the names holds data");
    let errors = text(&output).1;
    for said in ["3 objects with data", "jurisdiction"] {
        assert!(errors.contains(said), "{said} is not in {errors}");
    }
    assert_eq!(export.live(), [("v1".to_string(), 100.0)]);
}

#[test]
fn restore_commands_that_cannot_be_shown_keep_the_worker_up() {
    let export = Export::new();
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let mut command = export.with_url("Room");
    let status = command.arg("--yes").stderr(writer).status().unwrap();
    assert_eq!(status.code(), Some(1));
    assert_eq!(export.deployed(), Vec::<Value>::new());
    assert!(!export.fake.state().versions.contains_key("copier-1"));
    assert!(!export.out().exists());
}

/// The App, both on "Cloudflare" and in organismd: `Room` keeps rows, a `Map`, a `Date` and an
/// alarm for the object that `name` names.
const APP: &str = r#"
export class Room {
  constructor(state) { this.storage = state.storage; }
  async fetch(request) {
    const url = new URL(request.url);
    const { sql } = this.storage;
    if (url.pathname === "/seed") {
      sql.exec("CREATE TABLE notes(id INTEGER PRIMARY KEY, body TEXT)");
      sql.exec("INSERT INTO notes(body) VALUES (?)", url.searchParams.get("name"));
      await this.storage.put("map", new Map([["k", 1n]]));
      await this.storage.put("when", new Date(86400000));
      await this.storage.setAlarm(Number(url.searchParams.get("time")));
      return Response.json(null);
    }
    const map = await this.storage.get("map");
    const when = await this.storage.get("when");
    return Response.json({
      notes: sql.exec("SELECT id, body FROM notes").toArray(),
      map: map instanceof Map && [...map].map(([key, value]) => [key, typeof value, String(value)]),
      when: when instanceof Date && when.toISOString(),
      alarm: await this.storage.getAlarm(),
    });
  }
  alarm() {}
}
export class Lobby {
  fetch() { return new Response("lobby"); }
}
export default {
  fetch(request, env) {
    const name = new URL(request.url).searchParams.get("name");
    return env.ROOM.get(env.ROOM.idFromName(name)).fetch(request);
  },
};
"#;

/// A real workerd serving one Worker over the objects in `disk`, killed when dropped.
struct Served(Child);

impl Served {
    /// `modules` are the Worker's, the main one first, and `bindings` is capnp.
    fn start(
        disk: &Path,
        port: u16,
        modules: &[(String, Vec<u8>)],
        flags: &Value,
        bindings: &str,
    ) -> Self {
        std::fs::create_dir_all(disk.join("storage")).unwrap();
        let modules: Vec<String> = (modules.iter())
            .map(|(name, source)| {
                std::fs::write(disk.join(name), source).unwrap();
                format!(r#"(name = "{name}", esModule = embed "{name}")"#)
            })
            .collect();
        let config = format!(
            r#"using Workerd = import "/workerd/workerd.capnp";
const config :Workerd.Config = (
  services = [
    (name = "main", worker = (modules = [{}], compatibilityDate = "2024-01-01",
      compatibilityFlags = {flags}, bindings = [{bindings}],
      durableObjectNamespaces = [
        (className = "Room", uniqueKey = "room-key", enableSql = true),
        (className = "Lobby", uniqueKey = "lobby-key", enableSql = true)],
      durableObjectStorage = (localDisk = "storage"))),
    (name = "storage", disk = (path = "{}", writable = true))],
  sockets = [(name = "main", address = "127.0.0.1:{port}", http = (), service = "main")]);
"#,
            modules.join(", "),
            disk.join("storage").display(),
        );
        std::fs::write(disk.join("config.capnp"), config).unwrap();
        let child = Command::new("workerd")
            .args(["serve", "--experimental"])
            .arg(disk.join("config.capnp"))
            .stderr(std::fs::File::create(disk.join("stderr")).unwrap())
            .spawn()
            .expect("run workerd, which `devenv shell` has on PATH");
        let mut served = Self(child);
        let until = Instant::now() + Duration::from_secs(30);
        while let Err(error) = std::net::TcpStream::connect(("127.0.0.1", port)) {
            let ended = served.0.try_wait().unwrap();
            if ended.is_some() || Instant::now() >= until {
                let said = std::fs::read_to_string(disk.join("stderr")).unwrap();
                panic!("workerd doesn't listen on {port} ({ended:?}, {error}): {said}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        served
    }
}

impl Drop for Served {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Fake API, real copier: the uploaded modules run on the disk the Worker's objects were written to,
/// and `do import` takes the file into organismd.
#[test]
fn what_real_workerd_holds_is_exported_and_imported() {
    let export = Export::new();
    let disk = tempfile::tempdir().unwrap();
    // The kernel's choice: a host may refuse the ports that organismd gives Apps.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let address = format!("127.0.0.1:{port}");
    let alarm = now_ms() as i64 + 3_600_000;

    let app = Served::start(
        disk.path(),
        port,
        &[("app.js".into(), APP.into())],
        &json!([]),
        r#"(name = "ROOM", durableObjectNamespace = "Room")"#,
    );
    for name in ["lobby", "attic"] {
        let seeded = http_get(&address, &format!("/seed?name={name}&time={alarm}"));
        assert_eq!(seeded.0, 200, "{}", seeded.1);
    }
    let dump = |address: &str, name: &str| -> Value {
        let (status, body) = http_get(address, &format!("/?name={name}"));
        assert_eq!(status, 200, "{body}");
        serde_json::from_str(&body).unwrap()
    };
    let before = [dump(&address, "lobby"), dump(&address, "attic")];
    assert_eq!(before[0]["map"], json!([["k", "bigint", "1"]]));
    assert_eq!(before[0]["when"], "1970-01-02T00:00:00.000Z");
    assert_eq!(before[0]["alarm"], alarm);
    drop(app);

    let mut command = export.command("Room");
    command.args(["--yes", "--url", &format!("http://{address}")]);
    let child = command.spawn().unwrap();
    export.wait_for(|seen| seen.method == "POST" && seen.path.contains("/deployments"));
    let upload = (export.fake.state().seen.iter())
        .find(|seen| seen.method == "POST" && seen.path.ends_with("/versions"))
        .unwrap()
        .json();
    let modules: Vec<(String, Vec<u8>)> = (upload["modules"].as_array().unwrap().iter())
        .map(|module| {
            let source = module["content_base64"].as_str().unwrap();
            let name = module["name"].as_str().unwrap().into();
            (name, STANDARD.decode(source).unwrap())
        })
        .collect();
    let bindings: Vec<String> = (upload["bindings"].as_array().unwrap().iter())
        .filter_map(|binding| {
            let name = &binding["name"];
            match binding["type"].as_str().unwrap() {
                "durable_object_namespace" => Some(format!(
                    "(name = {name}, durableObjectNamespace = {})",
                    binding["class_name"]
                )),
                "plain_text" | "secret_text" => {
                    Some(format!("(name = {name}, text = {})", binding["text"]))
                }
                _ => None,
            }
        })
        .collect();
    let copier = Served::start(
        disk.path(),
        port,
        &modules,
        &upload["compatibility_flags"],
        &bindings.join(", "),
    );
    // Gone once the Worker's own version is deployed again, as the copier is on Cloudflare.
    wait_until("the restore", Duration::from_secs(60), || {
        (export.deployed().len() == 2).then_some(())
    });
    drop(copier);
    let output = child.wait_with_output().unwrap();
    let (printed, errors) = text(&output);
    assert!(output.status.success(), "{errors}");
    assert!(printed.contains("Exported 2 Room objects"), "{printed}");
    assert!(errors.contains("\"ghost\""), "{errors}");

    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    let artifact = json!({
        "module": { "name": "app.js", "content": APP },
        "config": {
            "compatibility_date": "2024-01-01",
            "durable_objects": { "bindings": [
                { "name": "ROOM", "class_name": "Room" },
                { "name": "LOBBY", "class_name": "Lobby" },
            ] },
            "migrations": [{ "tag": "v1", "new_sqlite_classes": ["Room", "Lobby"] }],
        },
    });
    daemon.commit_artifact("shop", artifact);
    serving(&daemon, "shop");
    let names = export.directory.path().join("imported-names");
    std::fs::write(&names, "lobby\nattic\n").unwrap();
    let imported = daemon.organismctl(&[
        "do",
        "shop",
        "import",
        "Room",
        export.out().to_str().unwrap(),
        "--names",
        names.to_str().unwrap(),
    ]);
    assert!(imported.status.success(), "{}", text(&imported).1);
    let address = serving(&daemon, "shop");
    assert_eq!([dump(&address, "lobby"), dump(&address, "attic")], before);
}
