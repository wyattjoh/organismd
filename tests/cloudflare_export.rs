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

    /// The copier's upload.
    fn copier(&self) -> Value {
        let mut uploads = self.uploads().into_iter();
        uploads.find(is_copier).expect("an upload of the copier")
    }

    fn uploads(&self) -> Vec<Value> {
        let state = self.fake.state();
        (state.seen.iter())
            .filter(|seen| seen.method == "POST" && seen.path.ends_with("/versions"))
            .map(Seen::json)
            .collect()
    }

    fn deleted_nothing(&self) {
        let state = self.fake.state();
        assert!(state.seen.iter().all(|seen| seen.method != "DELETE"));
    }

    /// The latest version is no copier, and has the bindings of `source`.
    #[track_caller]
    fn latest_is_own(&self, source: &str) {
        let state = self.fake.state();
        let names = |id: &str| -> Vec<String> {
            let bindings = state.versions[id]["bindings"].as_array().unwrap();
            let mut names: Vec<String> = (bindings.iter())
                .map(|binding| binding["name"].to_string())
                .collect();
            names.sort();
            names
        };
        assert_eq!(names(&state.latest), names(source), "{}", state.latest);
    }

    fn live(&self) -> Vec<(String, f64)> {
        self.fake.state().deployments[0].clone()
    }
}

fn is_copier(version: &Value) -> bool {
    let bindings = version["bindings"].as_array().unwrap();
    bindings
        .iter()
        .any(|binding| binding["name"] == "ORGANISM_OBJECTS")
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
        errors.contains("read before the Worker went down, shows at least 1 object with data that"),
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
        "deployments?force=true",
        "Version standin-3, this command's copy of version v1, is now the latest",
        "wrangler secret put` works again",
        "If this command is killed before it says how it ended",
    ] {
        assert!(errors.contains(said), "{said} is not in {errors}");
    }
    for said in ["wrangler versions deploy", "NEXT STEP"] {
        assert!(!errors.contains(said), "{said} is in {errors}");
    }

    export.latest_is_own("v1");
    let uploads: Vec<bool> = export.uploads().iter().map(is_copier).collect();
    assert_eq!(uploads, [false, true, false]);
    let stand_in = &export.uploads()[2];
    assert_eq!(stand_in["modules"][0]["name"], "index.js");
    assert_eq!(stand_in["main_module"], "index.js");
    assert_eq!(stand_in.get("migrations"), None);
    for binding in stand_in["bindings"].as_array().unwrap() {
        assert_eq!(binding["type"], "inherit");
        assert_eq!(binding["version_id"], "v1");
    }
    assert_eq!(
        export.deployed(),
        [
            json!([share("copier-2", 100.0)]),
            json!([share("v1", 100.0)])
        ]
    );
    assert_eq!(export.live(), [("v1".to_string(), 100.0)]);

    let uploaded = export.copier();
    let state = export.fake.state();
    let kept: Vec<&str> = state.versions.keys().map(String::as_str).collect();
    assert_eq!(kept, ["standin-3", "v1"]);
    for seen in state
        .seen
        .iter()
        .filter(|seen| seen.path.contains("/deployments"))
    {
        let swap = seen.method == "POST";
        assert_eq!(seen.path.ends_with("?force=true"), swap, "{seen:?}");
    }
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
    assert_eq!(of("ORGANISM_KEY").unwrap()["type"], "plain_text");
    assert_eq!(
        of("ORGANISM_KEY").unwrap()["text"].as_str().unwrap().len(),
        64
    );
    // The copier has no secret of its own, and the token goes to the API alone.
    assert!(
        bindings
            .iter()
            .all(|binding| binding["type"] != "secret_text")
    );
    for seen in &state.seen {
        let all = format!("{} {} {}", seen.path, seen.headers, seen.body);
        assert_eq!(all.contains(TOKEN), !seen.worker, "{seen:?}");
    }
    for said in [&printed, &errors, &file] {
        assert!(!said.contains(TOKEN), "{said}");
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
    assert!(errors.contains(r#""percentage":10.0"#), "{errors}");
    assert_eq!(
        export.deployed()[1],
        json!([share("v1", 10.0), share("v2", 90.0)])
    );
    let uploaded = export.copier().to_string();
    assert!(uploaded.contains("\"version_id\":\"v2\""), "{uploaded}");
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
            .push(json!({ "type": "durable_object_namespace", "name": "ORGANISM_OBJECTS" }));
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
    export.latest_is_own("v1");
    // Nothing more is changed, and what is live and what is left is said.
    let errors = text(&output).1;
    assert!(errors.contains("v9 (100%) is live"), "{errors}");
    assert!(errors.contains("left version copier-2"), "{errors}");
    assert!(export.fake.state().versions.contains_key("copier-2"));
    export.deleted_nothing();
}

#[test]
fn an_upload_that_is_never_answered_is_warned_about() {
    let export = Export::new();
    export.fake.state().uploads = Uploads::Silent;
    let child = export.start();
    export.wait_for(|seen| seen.method == "POST" && seen.body.contains("ORGANISM_OBJECTS"));
    signal(child.id(), libc::SIGINT);
    let output = child.wait_with_output().unwrap();
    refused(&export, &output, "may have been uploaded");
    assert_eq!(export.deployed(), Vec::<Value>::new());
    // Nothing tells that the latest version is this command's, so nothing goes over it.
    assert_eq!(export.uploads().len(), 2);
    export.deleted_nothing();
    // It may still become the latest version.
    let errors = text(&output).1;
    assert!(errors.contains("If it turns up:\nNEXT STEP"), "{errors}");
}

#[test]
fn a_version_made_from_the_copier_counts_as_not_restored() {
    let export = Export::new();
    export.fake.state().copies = Copies::Derived;
    let output = export.run();
    refused(&export, &output, "NOT restored");
    let errors = text(&output).1;
    assert!(errors.contains("they have to decide first"), "{errors}");
    // The latest version is a copier, which is said last.
    assert!(
        errors.contains("NEXT STEP: The copier's version derived"),
        "{errors}"
    );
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
        assert!(!export.fake.state().versions.contains_key("copier-2"));
        export.latest_is_own("v1");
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
        export.latest_is_own("v1");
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
    export.latest_is_own("v1");
    let v1 = json!([share("v1", 100.0)]);
    assert_eq!(export.deployed()[1..], [v1]);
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
        "deployments?force=true",
        "\"version_id\":\"v1\"",
    ] {
        assert!(after.contains(said), "{said} is not in {after}");
    }
    assert!(!errors.contains(TOKEN));
    // The live version stays, and isn't the latest.
    assert!(export.fake.state().versions.contains_key("copier-2"));
    export.latest_is_own("v1");
}

#[test]
fn somebody_elses_deployment_is_left_alone() {
    let export = Export::new();
    export.fake.state().copies = Copies::Meanwhile;
    let output = export.run();
    refused(&export, &output, "somebody else");
    assert!(text(&output).1.contains("can be deployed again with:"));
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
    assert!(errors.contains("copier-2 stays"), "{errors}");
    assert!(errors.contains("does no harm"), "{errors}");
    assert!(!errors.contains("NEXT STEP"), "{errors}");
}

#[test]
fn a_split_with_the_copier_in_it_is_left_alone_and_named() {
    let export = Export::new();
    export.fake.state().copies = Copies::Split;
    let output = export.run();
    refused(&export, &output, "NOT restored");
    let errors = text(&output).1;
    assert!(errors.contains("copier-2 (50%), v9 (50%)"), "{errors}");
    assert!(errors.contains("they have to decide first"), "{errors}");
    assert_eq!(export.deployed().len(), 1);
    export.deleted_nothing();
}

#[test]
fn a_copier_that_the_url_does_not_show_counts_as_not_restored() {
    let export = Export::new();
    export.fake.state().copies = Copies::Unseen;
    let output = export.run();
    refused(&export, &output, "NOT restored");
    assert_eq!(export.deployed().len(), 1);
    assert!(export.fake.state().versions.contains_key("copier-2"));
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
        assert!(!errors.contains("neither live nor the latest"), "{errors}");
        assert!(!export.fake.state().versions.contains_key("copier-2"));
    }
}

#[test]
fn a_swap_that_is_refused_deploys_nothing_more() {
    let export = Export::new();
    export.fake.state().swap_refused = true;
    let output = export.run();
    refused(&export, &output, "not allowed");
    assert_eq!(export.deployed().len(), 1);
    assert!(!export.fake.state().versions.contains_key("copier-2"));
}

#[test]
fn a_refused_swap_is_looked_at_again_before_anything_is_deployed() {
    let export = Export::new();
    {
        let mut state = export.fake.state();
        state.swap_refused = true;
        state.blind_after_swap = 1;
    }
    let output = export.run();
    refused(&export, &output, "not allowed");
    assert_eq!(export.deployed().len(), 1);
}

#[test]
fn nothing_is_deployed_over_what_cannot_be_seen() {
    // Given up on once the time for restoring is over, so all at once.
    let exports = [true, false].map(|refused| {
        let export = Export::new();
        {
            let mut state = export.fake.state();
            state.swap_refused = refused;
            state.blind_after_swap = usize::MAX;
        }
        let child = export.start();
        (export, child)
    });
    for (export, child) in exports {
        let output = child.wait_with_output().unwrap();
        let errors = text(&output).1;
        assert!(!output.status.success(), "{errors}");
        let after = errors.split_once("NOT restored").expect(&errors).1;
        assert!(after.contains("can't tell what is live"), "{errors}");
        assert!(after.contains("deployments?force=true"), "{errors}");
        assert_eq!(export.deployed().len(), 1, "{errors}");
    }
}

#[test]
fn a_restore_waits_until_the_deployments_can_be_read_again() {
    // More than the looks at first ask for, and all that are asked for before the time is over.
    let exports = [3, 25].map(|blind| {
        let export = Export::new();
        export.fake.state().blind_after_swap = blind;
        let child = export.start();
        (export, child, blind == 3)
    });
    for (export, child, copied) in exports {
        let output = child.wait_with_output().unwrap();
        let errors = text(&output).1;
        // Nothing is copied until it is known what the copier went over.
        assert_eq!(output.status.success(), copied, "{errors}");
        assert_eq!(export.out().exists(), copied, "{errors}");
        assert_eq!(export.deployed().len(), 2, "{errors}");
        assert_eq!(export.live(), [("v1".to_string(), 100.0)]);
    }
}

#[test]
fn a_url_that_goes_on_answering_as_the_copier_counts_as_not_restored() {
    let export = Export::new();
    export.fake.state().sticks = true;
    let output = export.run();
    let errors = text(&output).1;
    assert_eq!(output.status.code(), Some(1), "{errors}");
    assert!(errors.contains("NOT restored"), "{errors}");
    assert!(errors.contains("still answers as the copier"), "{errors}");
    assert!(!errors.contains("runs its own versions again"), "{errors}");
    assert!(export.out().exists(), "{errors}");
    assert_eq!(export.live(), [("v1".to_string(), 100.0)]);
}

#[test]
fn a_url_that_cannot_be_reached_after_the_restore_is_only_warned_about() {
    let export = Export::new();
    export.fake.state().deaf_after_restore = true;
    let output = export.run();
    let errors = text(&output).1;
    assert!(output.status.success(), "{errors}");
    assert!(errors.contains("can't tell whether"), "{errors}");
    assert!(export.out().exists());
}

#[test]
fn a_stderr_that_nobody_reads_holds_up_neither_the_copy_nor_the_restore() {
    use std::io::Write as _;

    let export = Export::new();
    {
        let mut state = export.fake.state();
        state.copies = Copies::Hangs;
        // So that the copy waits for the full pipe.
        state.deaf = true;
    }
    let (reader, mut writer) = std::io::pipe().unwrap();
    let mut command = export.with_url("Room");
    let stderr = writer.try_clone().unwrap();
    let mut child = command.arg("--yes").stderr(stderr).spawn().unwrap();
    export.wait_for(|seen| seen.method == "POST" && seen.path.contains("/deployments"));
    // Blocks once the pipe is full, and ends with the reader.
    let filling = std::thread::spawn(move || while writer.write_all(&[b'x'; 4096]).is_ok() {});
    std::thread::sleep(Duration::from_millis(500));
    export.fake.state().deaf = false;
    export.wait_for(|seen| seen.path.ends_with("/export"));
    signal(child.id(), libc::SIGINT);
    let until = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= until {
            child.kill().unwrap();
            panic!("still running, with {:?} live", export.live());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status.code(), Some(1));
    assert_eq!(export.live(), [("v1".to_string(), 100.0)]);
    export.latest_is_own("v1");
    drop(reader);
    drop(command);
    filling.join().unwrap();
}

#[test]
fn a_late_swap_over_somebody_elses_deployment_is_restored_and_that_is_named() {
    for (lands, live) in [(Lands::AtProbe, "v1"), (Lands::AtDelete, "v9")] {
        let export = Export::new();
        export.fake.state().silent_swap = Some(lands);
        let child = export.start();
        export.wait_for(|seen| seen.method == "POST" && seen.path.contains("/deployments"));
        export.fake.state().deploy_other();
        signal(child.id(), libc::SIGINT);
        let output = child.wait_with_output().unwrap();
        refused(&export, &output, "interrupted");
        let errors = text(&output).1;
        // Nothing is deleted while somebody else's is live, so the other one never lands.
        assert_eq!(export.live(), [(live.to_string(), 100.0)], "{errors}");
        assert!(errors.contains("somebody else deployed"), "{errors}");
        assert!(errors.contains("v9 (100%)"), "{errors}");
    }
}

#[test]
fn a_deployment_that_comes_while_the_restore_command_is_shown_is_not_replaced() {
    use std::io::{Read as _, Write as _};

    let export = Export::new();
    export.fake.state().uploads = Uploads::Slow;
    let (mut reader, mut writer) = std::io::pipe().unwrap();
    let mut command = export.with_url("Room");
    let stderr = writer.try_clone().unwrap();
    let mut child = command.arg("--yes").stderr(stderr).spawn().unwrap();
    drop(command);
    // What is shown before the copier's upload is written by then, and the pipe has room for
    // little else.
    export.wait_for(|seen| seen.method == "POST" && seen.body.contains("ORGANISM_OBJECTS"));
    let filling = std::thread::spawn(move || writer.write_all(&vec![b'x'; 1 << 20]));
    let until = Instant::now() + Duration::from_secs(20);
    let looks = || {
        let looks = |seen: &&Seen| seen.method == "GET" && seen.path.ends_with("/deployments");
        export.fake.state().seen.iter().filter(looks).count()
    };
    while looks() < 2 {
        assert!(
            Instant::now() < until,
            "the deployments were not looked at again"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(300));
    assert!(child.try_wait().unwrap().is_none());
    assert_eq!(export.deployed(), Vec::<Value>::new());
    export.fake.state().deploy_other();
    let mut errors = String::new();
    reader.read_to_string(&mut errors).unwrap();
    let errors = errors.replace('x', "");
    filling.join().unwrap().unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(1), "{errors}");
    assert!(errors.contains("was deployed meanwhile"), "{errors}");
    assert_eq!(export.deployed(), Vec::<Value>::new());
    assert_eq!(export.live(), [("v9".to_string(), 100.0)]);
}

#[test]
fn what_somebody_deploys_between_a_look_and_a_deployment_is_named() {
    // Before the swap, and before the restore.
    for before in [1, 2] {
        let export = Export::new();
        export.fake.state().other_before = vec![before];
        let output = export.run();
        let errors = text(&output).1;
        assert_eq!(output.status.code(), Some(1), "{errors}");
        let (_, said) =
            (errors.split_once("somebody else deployed v9 (100%) meanwhile")).expect(&errors);
        assert!(said.contains(r#""version_id":"v9""#), "{errors}");
        // It is for somebody to decide whether that is deployed again.
        assert_eq!(export.deployed().len(), 2, "{errors}");
        assert_eq!(export.live(), [("v1".to_string(), 100.0)], "{errors}");
        // The copy is not begun over somebody else's deployment, and is whole when it was done.
        assert_eq!(export.out().exists(), before == 2, "{errors}");
    }
}

#[test]
fn nothing_is_copied_where_the_list_does_not_show_what_the_copier_went_over() {
    let export = Export::new();
    export.fake.state().listed = 1;
    let output = export.run();
    refused(
        &export,
        &output,
        "can't tell what the copier was deployed over",
    );
    let copied = |seen: &Seen| seen.worker && seen.path.ends_with("/export");
    assert!(!export.fake.state().seen.iter().any(copied));
    let errors = text(&output).1;
    assert!(errors.contains("runs its own versions again"), "{errors}");
    assert!(
        errors.contains("doesn't show whether somebody else"),
        "{errors}"
    );
    assert_eq!(export.live(), [("v1".to_string(), 100.0)]);
}

#[test]
fn nothing_is_changed_where_deployments_have_no_ids() {
    let export = Export::new();
    export.fake.state().unnamed_deployments = true;
    let output = export.run();
    refused(&export, &output, "names no live deployment");
    export.changed_nothing();
}

#[test]
fn a_release_that_comes_after_a_failed_restore_is_not_replaced() {
    let export = Export::new();
    export.fake.state().other_after_failed_restore = true;
    let output = export.run();
    let errors = text(&output).1;
    assert_eq!(output.status.code(), Some(1), "{errors}");
    assert!(errors.contains("v9 (100%) is live"), "{errors}");
    assert_eq!(export.deployed().len(), 2, "{errors}");
    assert_eq!(export.live(), [("v9".to_string(), 100.0)]);
}

#[test]
fn a_list_that_lags_behind_the_restore_gets_no_second_one() {
    let export = Export::new();
    export.fake.state().lagging_looks = 3;
    let output = export.run();
    assert!(output.status.success(), "{}", text(&output).1);
    assert_eq!(export.deployed().len(), 2);
    assert_eq!(export.live(), [("v1".to_string(), 100.0)]);
}

#[test]
fn a_swap_without_an_answer_that_may_still_take_effect_is_warned_about() {
    let export = Export::new();
    {
        let mut state = export.fake.state();
        state.silent_swap = Some(Lands::AtDelete);
        // The copier stays the latest version, so it isn't deleted.
        state.versions.get_mut("v1").unwrap()["assets"] = json!({});
    }
    let mut command = export.with_url("Room");
    let child = (command.args(["--yes", "--leave-copier-latest"]).spawn()).unwrap();
    export.wait_for(|seen| seen.method == "POST" && seen.path.contains("/deployments"));
    signal(child.id(), libc::SIGINT);
    let output = child.wait_with_output().unwrap();
    refused(&export, &output, "may still take effect");
    assert!(text(&output).1.contains("If it does: Look at what is live"));
    assert_eq!(export.deployed().len(), 1);
}

#[test]
fn a_rollback_after_an_unanswered_restore_stays() {
    let export = Export::new();
    export.fake.state().rolled_back_after_restore = true;
    let output = export.run();
    let errors = text(&output).1;
    assert_eq!(output.status.code(), Some(1), "{errors}");
    assert!(errors.contains("runs its own versions again"), "{errors}");
    assert!(
        errors.contains("somebody else deployed v9 (100%) meanwhile"),
        "{errors}"
    );
    assert_eq!(export.deployed().len(), 2, "{errors}");
    assert_eq!(export.live(), [("v1".to_string(), 100.0)]);
}

#[test]
fn nothing_is_uploaded_over_a_secret_that_somebody_put_on_the_copier() {
    let export = Export::new();
    export.fake.state().secret_after = Some(2);
    let output = export.run();
    refused(&export, &output, "with-NEW");
    let errors = text(&output).1;
    // It has the copier, and this run's ID.
    assert!(
        errors.contains("NEXT STEP: The copier's version with-NEW"),
        "{errors}"
    );
    assert!(errors.contains("left version copier-2"), "{errors}");
    assert_eq!(export.uploads().len(), 2);
    assert_eq!(export.fake.state().latest, "with-NEW");
    assert_eq!(export.deployed(), Vec::<Value>::new());
    export.deleted_nothing();
}

#[test]
fn nothing_is_uploaded_over_a_latest_version_without_an_id() {
    for (after, uploads) in [(0, 0), (1, 1), (2, 2), (3, 3)] {
        let export = Export::new();
        export.fake.state().latest_unnamed_after = Some(after);
        let output = export.run();
        refused(&export, &output, "names no latest version");
        assert_eq!(export.uploads().len(), uploads, "{}", text(&output).1);
        assert_eq!(export.deployed(), Vec::<Value>::new());
        export.deleted_nothing();
    }
}

#[test]
fn nothing_is_uploaded_over_a_version_of_somebody_elses() {
    // After the trial, the copier and the stand-in.
    for uploads in 1..=3 {
        let export = Export::new();
        export.fake.state().other_after = Some(uploads);
        let output = export.run();
        refused(
            &export,
            &output,
            "got a new version meanwhile: other is the latest",
        );
        assert_eq!(export.uploads().len(), uploads);
        assert_eq!(export.deployed(), Vec::<Value>::new());
        assert_eq!(export.fake.state().latest, "other");
        export.deleted_nothing();
        let errors = text(&output).1;
        for left in &["standin-1", "copier-2", "standin-3"][..uploads] {
            let left = format!("left version {left}");
            assert!(errors.contains(&left), "{left} is not in {errors}");
        }
    }
}

#[test]
fn nothing_is_uploaded_over_a_latest_version_that_cannot_be_read() {
    let export = Export::new();
    export.fake.state().latest_blind_after = Some(2);
    let output = export.run();
    refused(&export, &output, "can't read the Worker's latest version");
    assert_eq!(export.uploads().len(), 2);
    assert_eq!(export.deployed(), Vec::<Value>::new());
    assert!(text(&output).1.contains("NEXT STEP"));
}

#[test]
fn a_worker_that_kept_an_earlier_copiers_variables_is_exported() {
    let export = Export::new();
    {
        let mut state = export.fake.state();
        let version = state.versions.get_mut("v1").unwrap();
        let bindings = version["bindings"].as_array_mut().unwrap();
        for name in ["ORGANISM_RUN", "ORGANISM_KEY"] {
            bindings.push(json!({ "type": "plain_text", "name": name, "text": "00".repeat(16) }));
        }
    }
    let output = export.run();
    assert!(output.status.success(), "{}", text(&output).1);
    let copier = export.copier();
    for name in ["ORGANISM_RUN", "ORGANISM_KEY", "API_KEY", "MODE"] {
        let bindings = copier["bindings"].as_array().unwrap().iter();
        assert_eq!(
            bindings.filter(|own| own["name"] == name).count(),
            1,
            "{name}"
        );
    }
    // The Worker's own keep theirs.
    export.latest_is_own("v1");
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
    assert!(!errors.contains("neither live nor the latest"), "{errors}");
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
        let upload = export.copier();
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
    for said in ["at least 3 objects with data", "jurisdiction"] {
        assert!(errors.contains(said), "{said} is not in {errors}");
    }
    assert_eq!(export.live(), [("v1".to_string(), 100.0)]);
}

#[test]
fn a_restore_command_that_cannot_be_shown_keeps_the_worker_up() {
    let export = Export::new();
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let mut command = export.with_url("Room");
    let status = command.arg("--yes").stderr(writer).status().unwrap();
    assert_eq!(status.code(), Some(1));
    assert_eq!(export.deployed(), Vec::<Value>::new());
    assert!(!export.fake.state().versions.contains_key("copier-2"));
    assert!(!export.out().exists());
}

#[test]
fn the_latest_version_is_the_workers_own_after_a_kill_during_the_copy() {
    let export = Export::new();
    export.fake.state().copies = Copies::Hangs;
    let mut child = export.start();
    export.wait_for(|seen| seen.path.ends_with("/export"));
    child.kill().unwrap();
    child.wait().unwrap();
    export.latest_is_own("v1");
}

#[test]
fn a_secret_put_after_an_export_holds_nothing_of_the_copiers_and_a_second_export_works() {
    let export = Export::new();
    assert!(export.run().status.success());
    export.fake.state().put_secret("NEW");
    {
        let state = export.fake.state();
        let latest = state.versions[&state.latest].to_string();
        assert!(!latest.contains("ORGANISM"), "{latest}");
    }
    std::fs::remove_file(export.out()).unwrap();
    let output = export.run();
    assert!(output.status.success(), "{}", text(&output).1);
    export.latest_is_own("with-NEW");
}

#[test]
fn an_undeployed_newer_version_is_what_stays_the_latest() {
    let export = Export::new();
    {
        let mut state = export.fake.state();
        let mut newer = state.versions["v1"].clone();
        newer["modules"][0]["name"] = json!("newer.js");
        newer["main_module"] = json!("newer.js");
        state.add("v2", newer);
        state.put_secret("NEW");
    }
    let output = export.run();
    assert!(output.status.success(), "{}", text(&output).1);
    export.latest_is_own("with-NEW");
    assert_eq!(export.uploads()[2]["main_module"], "newer.js");
    // The copier takes its secrets from what is live.
    assert!(!export.copier().to_string().contains("NEW"));
    assert_eq!(export.live(), [("v1".to_string(), 100.0)]);
}

#[test]
fn a_copier_that_was_left_the_latest_version_is_replaced() {
    let export = Export::new();
    {
        let mut state = export.fake.state();
        let mut copier = state.versions["v1"].clone();
        (copier["bindings"].as_array_mut().unwrap())
            .push(json!({ "type": "durable_object_namespace", "name": "ORGANISM_OBJECTS" }));
        state.add("stranded", copier);
    }
    let output = export.run();
    assert!(output.status.success(), "{}", text(&output).1);
    export.latest_is_own("v1");
}

type Change = fn(&mut Value);

/// Changes `v1` so that an upload can't make the same again.
const NOT_AGAIN: [(&str, Change); 4] = [
    ("static assets", |version| {
        version["assets"] = json!({ "config": {} })
    }),
    ("static assets", |version| {
        let assets = json!({ "type": "assets", "name": "ASSETS" });
        version["bindings"].as_array_mut().unwrap().push(assets);
    }),
    ("containers", |version| {
        version["containers"] = json!([{ "class_name": "Room" }])
    }),
    ("no modules", |version| version["modules"] = json!([])),
];

#[test]
fn a_field_that_is_not_known_is_left_out_of_the_copy_and_named() {
    let export = Export::new();
    {
        let mut state = export.fake.state();
        let version = state.versions.get_mut("v1").unwrap();
        version["tail_consumers"] = json!([]);
        version["observability"] = json!({ "enabled": true });
        version["logpush"] = Value::Null;
    }
    let output = export.run();
    let errors = text(&output).1;
    assert!(output.status.success(), "{errors}");
    let names = r#""observability", "tail_consumers""#;
    let (before, after) = errors.split_once("is down while").expect(&errors);
    assert!(before.contains(names), "{errors}");
    assert!(
        before.contains("from its own source before building on it"),
        "{errors}"
    );
    let (_, closing) = after.split_once("Version standin-3").expect(&errors);
    assert!(closing.contains(names), "{errors}");
    for upload in export.uploads().iter().filter(|upload| !is_copier(upload)) {
        assert_eq!(upload.get("tail_consumers"), None);
        assert_eq!(upload.get("observability"), None);
    }
    export.latest_is_own("v1");
}

#[test]
fn a_worker_whose_code_cannot_be_uploaded_again_is_refused() {
    for (why, change) in NOT_AGAIN {
        let export = Export::new();
        change(export.fake.state().versions.get_mut("v1").unwrap());
        let output = export.run();
        refused(&export, &output, why);
        assert!(text(&output).1.contains("--leave-copier-latest"));
        export.changed_nothing();
    }
    // Migrations that a deployment ran are not sent again; others can't be left out.
    let export = Export::new();
    {
        let mut state = export.fake.state();
        let mut newer = state.versions["v1"].clone();
        newer["migrations"] = json!({ "new_tag": "v2" });
        state.add("v2", newer);
    }
    let output = export.run();
    refused(&export, &output, "migrations");
    export.changed_nothing();
    let export = Export::new();
    export.fake.state().versions.get_mut("v1").unwrap()["migrations"] = json!({ "new_tag": "v1" });
    let output = export.run();
    assert!(output.status.success(), "{}", text(&output).1);
    assert!(
        export
            .uploads()
            .iter()
            .all(|upload| upload.get("migrations").is_none())
    );
}

#[test]
fn the_copier_is_left_the_latest_version_only_when_asked() {
    for copies in [Copies::Whole, Copies::Fails] {
        let export = Export::new();
        {
            let mut state = export.fake.state();
            state.copies = copies;
            state.versions.get_mut("v1").unwrap()["assets"] = json!({});
        }
        let mut command = export.with_url("Room");
        let output = command
            .args(["--yes", "--leave-copier-latest"])
            .output()
            .unwrap();
        let errors = text(&output).1;
        assert_eq!(output.status.success(), copies == Copies::Whole, "{errors}");
        let (before, after) = errors.split_once("is down while").expect(&errors);
        assert!(before.contains("stays the latest one"), "{errors}");
        assert!(
            after.contains("NEXT STEP: The copier's version copier-1"),
            "{errors}"
        );
        assert!(after.contains("npx wrangler deploy"), "{errors}");
        assert_eq!(export.uploads().len(), 1);
        assert_eq!(export.live(), [("v1".to_string(), 100.0)]);
    }
}

#[test]
fn a_refused_upload_of_the_workers_own_code_stops_before_the_copier() {
    let export = Export::new();
    export.fake.state().standin_refused_from = Some(1);
    let output = export.run();
    refused(&export, &output, "--leave-copier-latest");
    assert_eq!(export.uploads().len(), 1);
    assert_eq!(export.deployed(), Vec::<Value>::new());

    let mut command = export.with_url("Room");
    let output = command
        .args(["--yes", "--leave-copier-latest"])
        .output()
        .unwrap();
    let errors = text(&output).1;
    assert!(output.status.success(), "{errors}");
    assert!(errors.contains("NEXT STEP"), "{errors}");
}

#[test]
fn a_refused_upload_warns_of_secrets_that_only_an_undeployed_version_has() {
    let export = Export::new();
    {
        let mut state = export.fake.state();
        state.put_secret("NEW");
        state.standin_refused_from = Some(1);
    }
    let mut command = export.with_url("Room");
    let output = command
        .args(["--yes", "--leave-copier-latest"])
        .output()
        .unwrap();
    let errors = text(&output).1;
    assert!(output.status.success(), "{errors}");
    // Said before the copier is uploaded.
    let (before, _) = errors
        .split_once("If this command is killed before it says")
        .expect(&errors);
    assert!(
        before.contains("version with-NEW, the latest one, isn't live"),
        "{errors}"
    );
}

#[test]
fn a_copier_that_cannot_be_covered_is_never_deployed() {
    let export = Export::new();
    export.fake.state().standin_refused_from = Some(2);
    let output = export.run();
    refused(&export, &output, "made its latest version again");
    assert!(
        text(&output)
            .1
            .contains("NEXT STEP: The copier's version copier-2")
    );
    assert_eq!(export.deployed(), Vec::<Value>::new());
    // The trial, the copier and the stand-in.
    assert_eq!(export.uploads().len(), 3);
    export.deleted_nothing();
}

#[test]
fn an_interrupt_while_the_copier_is_covered_uploads_nothing_more() {
    let export = Export::new();
    export.fake.state().standin_silent = Some(2);
    let child = export.start();
    let until = Instant::now() + Duration::from_secs(20);
    while export.uploads().len() < 3 {
        assert!(
            Instant::now() < until,
            "no second upload of the Worker's own code"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    signal(child.id(), libc::SIGINT);
    let output = child.wait_with_output().unwrap();
    refused(&export, &output, "interrupted");
    assert_eq!(export.deployed(), Vec::<Value>::new());
    // The upload without an answer may be the latest version, or may still become that.
    assert_eq!(export.uploads().len(), 3);
    export.deleted_nothing();
    let errors = text(&output).1;
    for said in [
        "standin-3 is now the latest version",
        "left version copier-2",
        "may have been uploaded, or may still be",
    ] {
        assert!(errors.contains(said), "{said} is not in {errors}");
    }
}

#[test]
fn a_copier_that_somebody_deploys_before_the_swap_is_not_called_harmless() {
    let export = Export::new();
    export.fake.state().uploads = Uploads::Deployed;
    let output = export.run();
    refused(&export, &output, "NOT restored");
    let errors = text(&output).1;
    assert!(errors.contains("deployments?force=true"), "{errors}");
    assert!(!errors.contains("does no harm"), "{errors}");
    assert_eq!(export.deployed(), Vec::<Value>::new());
}

#[test]
fn where_the_deployments_cannot_be_read_the_copier_is_not_said_to_be_down_or_up() {
    let export = Export::new();
    export.fake.state().uploads = Uploads::Blind;
    let mut state = export.fake.state();
    // Without a stand-in, the copier stays the latest version.
    state.versions.get_mut("v1").unwrap()["assets"] = json!({});
    drop(state);
    let mut command = export.with_url("Room");
    let output = command
        .args(["--yes", "--leave-copier-latest"])
        .output()
        .unwrap();
    let errors = text(&output).1;
    assert!(!output.status.success(), "{errors}");
    assert!(
        errors.contains("If one is: Look at what is live"),
        "{errors}"
    );
    assert!(errors.contains("deployments?force=true"), "{errors}");
    let (_, next) = errors.split_once("NEXT STEP").expect(&errors);
    assert!(!next.contains("though not live"), "{errors}");
}

#[test]
fn a_list_that_shows_no_object_without_a_name_is_said_to_lag() {
    let export = Export::new();
    export.fake.state().stored.pop();
    let output = export.run();
    let errors = text(&output).1;
    assert!(output.status.success(), "{errors}");
    assert!(errors.contains("can lag by several minutes"), "{errors}");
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
    let upload = export.copier();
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
