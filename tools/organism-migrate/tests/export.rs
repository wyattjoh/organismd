use std::fs::{self, File};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;

use celld_ltx::object_store::ObjectStore as _;
use celld_ltx::object_store::aws::AmazonS3Builder;
use rusqlite::Connection;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::process::Command;
use tokio::time::{sleep, timeout};

const ENDPOINT: &str = "http://127.0.0.1:31660";
const ACCESS: &str = "migration-fixture";
const SECRET: &str = "migration-fixture-not-a-real-secret";
const APP: &str = "migration-fixture";

fn command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("AWS_ACCESS_KEY_ID", ACCESS)
        .env("AWS_SECRET_ACCESS_KEY", SECRET)
        .kill_on_drop(true);
    command
}

async fn output(cmd: &mut Command) -> Output {
    timeout(Duration::from_secs(30), cmd.output())
        .await
        .expect("fixture command timed out")
        .expect("fixture command could not start")
}

async fn wait_for_port(port: u16) {
    timeout(Duration::from_secs(20), async {
        while tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_err()
        {
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("fixture listener did not start");
}

fn cli(bucket: &str, dir: &Path) -> Command {
    let mut cmd = command(env!("CARGO_BIN_EXE_organism-migrate"));
    cmd.args([
        "export",
        "--endpoint",
        ENDPOINT,
        "--bucket",
        bucket,
        "--app",
        APP,
        "--out",
    ])
    .arg(dir);
    cmd
}

#[tokio::test]
#[ignore = "requires pinned celld and SeaweedFS, plus free local migration ports"]
async fn exports_sealed_celld_cells_and_refuses_open_logs() {
    for port in (30560..=30563).chain(31657..=31660).chain(41657..=41660) {
        TcpListener::bind(("127.0.0.1", port))
            .unwrap_or_else(|error| panic!("migration fixture port {port} is occupied: {error}"));
    }
    let celld = std::env::var_os("ORGANISM_MIGRATE_TEST_CELLD").unwrap_or_else(|| "celld".into());
    let version = output(command(&celld).arg("version")).await;
    assert!(version.status.success());
    assert!(
        String::from_utf8_lossy(&version.stdout)
            .lines()
            .any(|line| line == "celld 0.6.3"),
        "fixture requires celld 0.6.3"
    );
    let scratch = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.scratch");
    fs::create_dir_all(&scratch).unwrap();
    let fixture = tempfile::Builder::new()
        .prefix("migration-test-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(scratch)
        .unwrap();
    let root = fixture.path();
    let s3_config = root.join("s3.json");
    fs::write(
        &s3_config,
        json!({"identities":[{"name":ACCESS,"credentials":[{"accessKey":ACCESS,"secretKey":SECRET}],"actions":["Read","Write","List","Admin"]}]}).to_string(),
    )
    .unwrap();
    let mut weed = command(std::env::var_os("ORGANISM_TEST_WEED").unwrap_or_else(|| "weed".into()))
        .current_dir(root)
        .args([
            "server",
            "-dir=.",
            "-ip=127.0.0.1",
            "-ip.bind=127.0.0.1",
            "-master.port=31657",
            "-master.telemetry=false",
            "-master.volumeSizeLimitMB=128",
            "-volume.port=31658",
            "-volume.max=32",
            "-filer",
            "-filer.port=31659",
            "-filer.localSocket=filer.sock",
            "-s3",
            "-s3.port=31660",
            "-s3.config=s3.json",
        ])
        .stdout(Stdio::null())
        .stderr(File::create(root.join("weed.log")).unwrap())
        .spawn()
        .expect("start disposable SeaweedFS");
    wait_for_port(31660).await;
    let bucket = format!("migration-test-{}", std::process::id());
    let mut shell =
        command(std::env::var_os("ORGANISM_TEST_WEED").unwrap_or_else(|| "weed".into()))
            .current_dir(root)
            .args(["shell", "-master=127.0.0.1:31657"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
    use tokio::io::AsyncWriteExt as _;
    shell
        .stdin
        .take()
        .unwrap()
        .write_all(format!("s3.bucket.create -name {bucket}\n").as_bytes())
        .await
        .unwrap();
    assert!(
        timeout(Duration::from_secs(15), shell.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    let store = AmazonS3Builder::new()
        .with_bucket_name(&bucket)
        .with_region("us-east-1")
        .with_endpoint(ENDPOINT)
        .with_allow_http(true)
        .with_access_key_id(ACCESS)
        .with_secret_access_key(SECRET)
        .build()
        .unwrap();
    store.put(
        &format!("_organism/apps/{APP}.json").into(),
        serde_json::to_vec(&json!({"app":{"name":APP,"owner":"fixture","memoryMb":128},"version":"celld-version","created":1,"generation":1,"port":30560})).unwrap().into(),
    ).await.expect("write the prior Registry shape");
    fs::write(
        root.join("wrangler.json"),
        json!({
            "name": APP, "main": "index.js", "no_bundle": true, "compatibility_date": "2026-09-01",
            "durable_objects": {"bindings": [{"name":"OBJECT","class_name":"Fixture"}]},
            "migrations": [{"tag":"v1","new_sqlite_classes":["Fixture"]}]
        })
        .to_string(),
    )
    .unwrap();
    fs::write(root.join("index.js"), r#"
export class Fixture {
  constructor(state) { this.state = state; }
  async fetch() {
    this.state.storage.sql.exec('CREATE TABLE IF NOT EXISTS records (value TEXT)');
    this.state.storage.sql.exec('INSERT INTO records (rowid, value) VALUES (42, ?1)', 'fixture row');
    await this.state.storage.put('counter', 42);
    await this.state.storage.setAlarm(Date.now() + 600000);
    return new Response('written');
  }
  async alarm() {}
}
export default {
  fetch(req, env) { return env.OBJECT.get(env.OBJECT.idFromName('fixture')).fetch(req); }
};
"#).unwrap();
    let prefix = format!("{bucket}/{APP}");
    assert!(
        output(command(&celld).current_dir(root).args([
            "deploy",
            ".",
            "--bucket",
            &prefix,
            "--endpoint",
            ENDPOINT
        ]))
        .await
        .status
        .success(),
        "celld fixture deploy failed"
    );
    let mut nodes = Vec::new();
    for (index, port) in [(1, 30560), (2, 30562)] {
        let name = format!("migration-fixture.{index}");
        nodes.push(
            command(&celld)
                .current_dir(root)
                .env("CELLD_WATCH", root.join(&name))
                .env("CELLD_NODE", &name)
                .env("CELLD_DURABILITY", "fleet")
                .env("CELLD_READY_FLEET_GATE_MS", "0")
                .args([
                    "--bucket",
                    &prefix,
                    "--endpoint",
                    ENDPOINT,
                    "--listen",
                    &format!("127.0.0.1:{port}"),
                    "--internal-listen",
                    &format!("127.0.0.1:{}", port + 1),
                ])
                .stdout(Stdio::null())
                .stderr(File::create(root.join(format!("{name}.log"))).unwrap())
                .spawn()
                .unwrap(),
        );
        wait_for_port(port).await;
    }
    // A solo celld node can write to S3 but never opens a fleet log. Wait for
    // both members to recruit before writing cell data.
    timeout(Duration::from_secs(25), async {
        for index in [1, 2] {
            let key = format!("{APP}/nodes/migration-fixture.{index}.json").into();
            loop {
                if let Ok(object) = store.get(&key).await {
                    let record: Value =
                        serde_json::from_slice(&object.bytes().await.unwrap()).unwrap();
                    if record["log"]["state"] == "open" {
                        break;
                    }
                }
                sleep(Duration::from_millis(100)).await;
            }
        }
    })
    .await
    .expect("celld did not open real fleet logs");
    let written = output(command("curl").args([
        "--noproxy",
        "*",
        "-fsS",
        "--retry",
        "5",
        "--retry-delay",
        "1",
        "--max-time",
        "15",
        "http://127.0.0.1:30560/",
    ]))
    .await;
    assert!(written.status.success());
    assert_eq!(written.stdout, b"written");

    let export = root.join("export");
    let open = output(&mut cli(&bucket, &export)).await;
    assert!(!open.status.success());
    assert!(String::from_utf8_lossy(&open.stderr).contains("unsealed"));
    assert!(
        !export.exists(),
        "an incomplete export must not be published"
    );

    // SIGTERM runs celld's real fold, flush and seal path.
    for node in &nodes {
        assert_eq!(
            unsafe { libc::kill(node.id().unwrap() as libc::pid_t, libc::SIGTERM) },
            0
        );
    }
    for node in &mut nodes {
        assert!(
            timeout(Duration::from_secs(45), node.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
    }
    timeout(Duration::from_secs(15), async {
        for index in [1, 2] {
            let key = format!("{APP}/nodes/migration-fixture.{index}.json").into();
            loop {
                let object = store.get(&key).await.unwrap();
                let record: Value = serde_json::from_slice(&object.bytes().await.unwrap()).unwrap();
                assert_eq!(record["log"]["state"], "sealed");
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis();
                if u128::from(record["expires_ms"].as_u64().unwrap()) <= now {
                    break;
                }
                sleep(Duration::from_millis(100)).await;
            }
        }
    })
    .await
    .expect("sealed celld Node leases did not expire");
    let sealed = output(&mut cli(&bucket, &export)).await;
    assert!(
        sealed.status.success(),
        "{}",
        String::from_utf8_lossy(&sealed.stderr)
    );
    assert_eq!(
        fs::metadata(&export).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let manifest_path = export.join("manifest.json");
    assert_eq!(
        fs::metadata(&manifest_path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let manifest_bytes = fs::read(&manifest_path).unwrap();
    let manifest: Value = serde_json::from_slice(&manifest_bytes).unwrap();
    assert_eq!(manifest["app"], APP);
    let cells = manifest["cells"].as_array().unwrap();
    assert_eq!(cells.len(), 1);
    let cell = &cells[0];
    assert_eq!(cell["rows"]["records"], 1);
    assert_eq!(cell["rows"]["_cf_KV"], 1);
    assert_eq!(cell["rows"]["_cf_ALARM"], 1);
    assert_eq!(cell["sha256"].as_str().unwrap().len(), 64);
    let db = export.join(cell["file"].as_str().unwrap());
    assert_eq!(
        fs::metadata(&db).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        cell["sqlite_sha256"],
        format!("{:x}", Sha256::digest(fs::read(&db).unwrap()))
    );
    let db = Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    assert_eq!(
        db.query_row("SELECT value FROM records WHERE rowid = 42", [], |r| r
            .get::<_, String>(
            0
        ))
        .unwrap(),
        "fixture row"
    );
    // The normal epoch GC marker is not a segment, and does not make a
    // sealed replica unreadable when the kept epoch covers the cell.
    let scope = cell["cell"].as_str().unwrap();
    store
        .put(
            &format!("{APP}/cells/{scope}/ltx/retired.json").into(),
            r#"{"retired_below":1}"#.into(),
        )
        .await
        .unwrap();
    let repeated = root.join("repeated");
    assert!(output(&mut cli(&bucket, &repeated)).await.status.success());
    assert_eq!(
        fs::read(export.join("manifest.json")).unwrap(),
        fs::read(repeated.join("manifest.json")).unwrap()
    );
    assert!(!output(&mut cli(&bucket, &export)).await.status.success());
    assert_eq!(fs::read(manifest_path).unwrap(), manifest_bytes);

    // A historical nested facet key must refuse the whole export before a
    // manifest can be published. The positive replicas above came from celld.
    let facet = format!(
        "{APP}/cells/{scope}/facets/test/ltx/e1/0000/0000000000000001-0000000000000001.ltx"
    )
    .into();
    store
        .put(&facet, "synthetic facet marker".into())
        .await
        .unwrap();
    let refused = root.join("facet-refused");
    let result = output(&mut cli(&bucket, &refused)).await;
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("facets are not supported"));
    assert!(!refused.exists());
    store.delete(&facet).await.unwrap();

    let blob = format!("{APP}/kv/blobs-v2/__KvNamespace:fixture/e1/blob").into();
    store
        .put(&blob, "synthetic external payload".into())
        .await
        .unwrap();
    let refused = root.join("blob-refused");
    let result = output(&mut cli(&bucket, &refused)).await;
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("blob-backed KV"));
    assert!(!refused.exists());
    weed.kill().await.unwrap();
}
