use std::collections::BTreeMap;
use std::fs::{self, File};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;

use celld_ltx::object_store::aws::AmazonS3Builder;
use celld_ltx::object_store::{Attribute, ObjectStore as _, path::Path as Key};
use futures::TryStreamExt as _;
use rusqlite::Connection;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::process::Command;
use tokio::time::{sleep, timeout};

#[path = "support/owner_put.rs"]
mod owner_put;
#[path = "support/workflow.rs"]
mod workflow;

const ENDPOINT: &str = "http://127.0.0.1:31660";
const ACCESS: &str = "migration-fixture";
const SECRET: &str = "migration-fixture-not-a-real-secret";
const APP: &str = "migration-fixture";
const CRON_CELL: &str = ".cron:migration-fixture";

const MULTIPART_READ: &str = r#"
async function multipartReadback(env) {
  const o = await env.R2.get('multi/big.bin');
  const {key, version, etag, size, httpMetadata, customMetadata, storageClass} = o;
  const body = new Uint8Array(await o.arrayBuffer());
  const sha256 = [...new Uint8Array(await crypto.subtle.digest('SHA-256', body))].map(b => b.toString(16).padStart(2, '0')).join('');
  const edge = await env.R2.get('multi/big.bin', {range: {offset: 5 * 1024 * 1024 - 4, length: 8}});
  const head = await env.R2.head('multi/big.bin');
  return Response.json({key, version, etag, size, httpMetadata, customMetadata, storageClass, sha256, range: await edge.text(), headEtag: head.etag, headSize: head.size});
}
"#;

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
async fn exports_sealed_celld_cells_and_imports_supported_snapshots() {
    fixture(Case::Alarm).await;
    fixture(Case::WorkflowSparse).await;
    fixture(Case::WorkflowPending).await;
    fixture(Case::QueueState).await;
    fixture(Case::RoundTrip).await;
}

#[tokio::test]
#[ignore = "requires pinned celld and SeaweedFS, plus free local migration ports"]
async fn previews_prune_without_deleting_legacy_objects() {
    fixture(Case::Prune).await;
}

// A strix-shaped fleet: one celld Node, default durability, so celld never
// opens a fleet log and every ack is bucket-proved. It is stopped with the
// daemon's Preserve handoff and exported from its log-less, expired lease.
#[tokio::test]
#[ignore = "requires pinned celld and SeaweedFS, plus free local migration ports"]
async fn exports_a_single_node_app_with_no_celld_log() {
    fixture(Case::SoloPreserve).await;
}

#[derive(PartialEq, Eq)]
enum Case {
    SoloPreserve,
    Alarm,
    Prune,
    QueueState,
    RoundTrip,
    WorkflowPending,
    WorkflowSparse,
}

async fn fixture(case: Case) {
    let alarm = case == Case::Alarm;
    for port in (30560..=30639).chain(31657..=31660).chain(41657..=41660) {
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
    let store = fixture_bucket(root, &bucket).await;
    // Frozen S3 GET from the legacy daemon after a real Commit with celld
    // 0.6.3. See fixtures/README.md; do not reserialize these bytes.
    let legacy = include_bytes!("fixtures/legacy-registry.json");
    store
        .put(
            &format!("_organism/apps/{APP}.json").into(),
            legacy.as_slice().into(),
        )
        .await
        .expect("write the prior Registry shape");
    fs::write(
        root.join("wrangler.json"),
        json!({
            "name": APP, "main": "index.js", "no_bundle": true, "compatibility_date": "2026-09-01",
            "durable_objects": {"bindings": [{"name":"OBJECT","class_name":"Fixture"}]},
            "kv_namespaces": [{"binding":"KV", "id":"fixture-kv"}],
            "r2_buckets": [{"binding":"R2", "bucket_name":"fixture-r2"}],
            "d1_databases": [{"binding":"DB", "database_name":"fixture-db", "database_id":"42b388b0-b68a-4d63-a885-d32437dd4494", "migrations_table":"fixture_ledger"}],
            "queues": if case == Case::QueueState { json!({
                "producers": [{"binding":"QUEUE", "queue":"fixture-queue"}, {"binding":"LETTERS", "queue":"fixture-letters-in"}],
                "consumers": [
                    {"queue":"fixture-queue", "max_batch_size":1, "max_concurrency":1},
                    {"queue":"fixture-letters-in", "max_batch_size":1, "max_retries":0, "dead_letter_queue":"fixture-queue"},
                ],
            }) } else { json!({"producers": [{"binding":"QUEUE", "queue":"fixture-queue"}]}) },
            "workflows": [{"binding":"FLOW","name":"fixture-flow","class_name":"Flow"}],
            "triggers": {"crons": if case == Case::Prune { vec!["0 0 29 2 *"] } else { vec![] }},
            "migrations": [{"tag":"v1","new_sqlite_classes":["Fixture"]}]
        })
        .to_string(),
    )
    .unwrap();
    fs::write(root.join("index.js"), r#"
export class Fixture {
  constructor(state) { this.state = state; }
  async fetch(req) {
    if (new URL(req.url).pathname === '/arm') {
      const at = Date.now() + 40000;
      await this.state.storage.setAlarm(at);
      return Response.json(at);
    }
    this.state.storage.sql.exec('CREATE TABLE IF NOT EXISTS records (value TEXT)');
    this.state.storage.sql.exec('INSERT INTO records (rowid, value) VALUES (42, ?1)', 'fixture row');
    this.state.storage.sql.exec("CREATE VIRTUAL TABLE IF NOT EXISTS item_search USING fts5(content, tokenize='unicode61')");
    this.state.storage.sql.exec('INSERT INTO item_search (content) VALUES (?1)', 'fixture bookmark searchable');
    await this.state.storage.put('counter', { count: 42, bytes: new Uint8Array([1, 2, 3]) });
    /* alarm fixture */
    return new Response('written');
  }
  async alarm() {}
}
export default {
  async scheduled() { console.log('legacy cron fixture tick'); },
  async queue(batch) {
    for (const m of batch.messages) {
      if (typeof m.body === 'object') {
        console.log('queue-bytes-observed:' + m.body.constructor.name + ':' + m.body[1]);
      } else if (m.body === 'hold') await new Promise(resolve => setTimeout(resolve, 60000));
      else m.retry({delaySeconds: 600});
    }
  },
  async fetch(req, env) {
    const path = new URL(req.url).pathname;
    if (path.startsWith('/flow/')) return sourceFlow(path, env);
    if (path.startsWith('/queue-state/')) {
      const value = path.split('/').pop();
      const queue = value === 'dead' ? env.LETTERS : env.QUEUE;
      if (value === 'bytes') await queue.send(new Uint8Array([0, 128, 255]), {contentType: 'bytes'});
      else await queue.send(value, {contentType: 'text'});
      return new Response('queued');
    }
    if (path === '/queue') {
      await env.QUEUE.sendBatch([
        {body: 'delayed 🌍', contentType: 'text', delaySeconds: 100},
        {body: {answer:42}, contentType: 'json'},
        {body: new Uint8Array([0, 128, 255]), contentType: 'bytes'},
        {body: new Uint8Array(130).fill(246), contentType: 'bytes'},
        {body: 'ready 🌍', contentType: 'text'}
      ]);
      return new Response('queued');
    }
    if (new URL(req.url).pathname === '/d1') {
      return Response.json(await readD1(env.DB));
    }
    if (new URL(req.url).pathname === '/r2') {
      await env.R2.put('nested/mañana%~', 'celld R2', {
        md5: '71630f6b7f61462df76ed5fb8213782e',
        customMetadata: {MixedCase: '🌍'}, httpMetadata: {contentType:'text/plain', cacheControl:'public, max-age=600', cacheExpiry: new Date(1800000000123)}
      });
      const o = await env.R2.get('nested/mañana%~');
      const {key, version, etag, uploaded, httpMetadata, customMetadata, storageClass} = o;
      return Response.json({key, version, etag, uploaded, httpMetadata, customMetadata, storageClass, md5: o.checksums.toJSON().md5, body: await o.text()});
    }

    if (new URL(req.url).pathname === '/r2mp') {
      const upload = await env.R2.createMultipartUpload('multi/big.bin', {customMetadata: {Kind: 'multipart'}, httpMetadata: {contentType: 'application/octet-stream'}});
      const parts = [
        await upload.uploadPart(1, new Uint8Array(5 * 1024 * 1024).fill(0x61)),
        await upload.uploadPart(2, new Uint8Array(5 * 1024 * 1024 + 7).fill(0x62))
      ];
      await upload.complete(parts);
      return await multipartReadback(env);
    }
    if (new URL(req.url).pathname === '/kv') {
      const expiration = Math.floor(Date.now() / 1000) + 600;
      await env.KV.put('small', 'celld KV', {metadata: {World: '🌍'}, expiration});
      await env.KV.put('inline-to-blob', new Uint8Array(65537).fill(97));
      await env.KV.put('external', new Uint8Array(1048577).fill(123));
      await env.KV.put('external-twin', new Uint8Array(1048577).fill(123));
      return new Response(String(expiration));
    }
    const id = new URL(req.url).pathname === '/unique' ? env.OBJECT.newUniqueId() : env.OBJECT.idFromName('fixture');
    const response = await env.OBJECT.get(id).fetch(req);
    if (!response.ok || path === '/arm') return response;
    return new Response(new URL(req.url).pathname === '/unique' ? id.toString() : 'written');
  }
};
"#.replace("/* alarm fixture */", if alarm { "await this.state.storage.setAlarm(Date.now() + 600000);" } else { "" }) + D1_READ + MULTIPART_READ + workflow::CLASS + workflow::SOURCE).unwrap();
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
    let solo = case == Case::SoloPreserve;
    let mut nodes = Vec::new();
    let members: &[(u32, u16)] = if solo {
        &[(1, 30560)]
    } else {
        &[(1, 30560), (2, 30562)]
    };
    for &(index, port) in members {
        let name = format!("migration-fixture.{index}");
        let log = File::create(root.join(format!("{name}.log"))).unwrap();
        let mut node = command(&celld);
        node.current_dir(root)
            .env("CELLD_WATCH", root.join(&name))
            .env("CELLD_NODE", &name);
        if solo {
            node.env("CELLD_LTX_RETENTION_SECS", "3600");
        } else {
            node.env("CELLD_DURABILITY", "fleet")
                .env("CELLD_READY_FLEET_GATE_MS", "0");
        }
        nodes.push(
            node.args([
                "--bucket",
                &prefix,
                "--endpoint",
                ENDPOINT,
                "--listen",
                &format!("127.0.0.1:{port}"),
                "--internal-listen",
                &format!("127.0.0.1:{}", port + 1),
            ])
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap(),
        );
        wait_for_port(port).await;
    }
    // A solo celld node can write to S3 but never opens a fleet log. Wait for
    // both members to recruit before writing cell data.
    if !solo {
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
    }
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
    let unique = if case == Case::QueueState {
        queue_states(root, &celld, &prefix).await;
        None
    } else if case == Case::WorkflowPending {
        workflow::create_pending().await;
        None
    } else if case == Case::WorkflowSparse {
        workflow::create_sparse().await;
        None
    } else if alarm {
        None
    } else {
        let migrations = root.join("migrations");
        fs::create_dir(&migrations).unwrap();
        fs::write(migrations.join("0001_parent.sql"), "CREATE TABLE parent (id INTEGER PRIMARY KEY AUTOINCREMENT, label TEXT); INSERT INTO parent (id,label) VALUES (9,'parent');").unwrap();
        fs::write(migrations.join("0002_child.sql"), "CREATE TABLE child (parent_id INTEGER REFERENCES parent(id), payload BLOB); CREATE INDEX child_parent ON child(parent_id); INSERT INTO child (rowid,parent_id,payload) VALUES (42,9,X'002BFF');").unwrap();
        let apply = output(command(&celld).current_dir(root).args([
            "d1",
            "migrations",
            "apply",
            "fixture-db",
            ".",
            "--bucket",
            &prefix,
            "--endpoint",
            ENDPOINT,
        ]))
        .await;
        assert!(apply.status.success(), "celld D1 migrations: {apply:?}");
        let response = curl("http://127.0.0.1:30560/d1").await;
        assert!(response.status.success(), "celld D1 read: {response:?}");
        let data: Value = serde_json::from_slice(&response.stdout).unwrap();
        assert_eq!(
            data[0],
            json!({"rowid":42,"label":"parent","payload":"002BFF"})
        );
        assert_eq!(data[1], json!({"name":"child_parent"}));
        assert_eq!(data[2], json!({"table":"parent"}));
        assert_eq!(data[3][0]["name"], "0001_parent.sql");
        assert_eq!(data[3][1]["name"], "0002_child.sql");
        fs::write(root.join("legacy-d1.json"), &response.stdout).unwrap();
        let response = curl("http://127.0.0.1:30560/r2").await;
        assert!(response.status.success(), "celld R2 write: {response:?}");
        fs::write(root.join("legacy-r2.json"), response.stdout).unwrap();
        let response = curl("http://127.0.0.1:30560/r2mp").await;
        assert!(
            response.status.success(),
            "celld multipart R2 write: {response:?}"
        );
        fs::write(root.join("legacy-r2mp.json"), response.stdout).unwrap();
        let response = curl("http://127.0.0.1:30560/kv").await;
        assert!(
            response.status.success(),
            "celld KV write: {response:?}: {}\n{}",
            fs::read_to_string(root.join("migration-fixture.1.log")).unwrap(),
            fs::read_to_string(root.join("migration-fixture.2.log")).unwrap_or_default()
        );
        fs::write(root.join("kv-expiration"), response.stdout).unwrap();
        let response = curl("http://127.0.0.1:30560/unique").await;
        assert!(response.status.success(), "unique write: {response:?}");
        let queued = curl("http://127.0.0.1:30560/queue").await;
        assert!(queued.status.success(), "celld Queue send: {queued:?}");
        let rows = queue_peek(root, &celld, &prefix).await;
        assert_eq!(rows.len(), 5);
        for (row, (format, state)) in rows.iter().zip([
            ("json", "visible"),
            ("bytes", "visible"),
            ("bytes", "visible"),
            ("text", "visible"),
            ("text", "delayed"),
        ]) {
            assert_eq!(row["contentType"], format);
            assert_eq!(row["state"], state);
            assert_eq!(row["attempts"], 0);
        }
        fs::write(
            root.join("legacy-queue.json"),
            serde_json::to_vec(&rows).unwrap(),
        )
        .unwrap();
        fs::write(
            root.join("legacy-workflows.json"),
            workflow::create_terminal().await.to_string(),
        )
        .unwrap();
        let armed = curl("http://127.0.0.1:30560/arm").await;
        assert!(armed.status.success(), "celld DO arm: {armed:?}");
        fs::write(root.join("legacy-alarm.json"), armed.stdout).unwrap();
        Some(String::from_utf8(response.stdout).unwrap())
    };

    let export = root.join("export");
    let open = output(&mut cli(&bucket, &export)).await;
    assert!(!open.status.success());
    let refused = String::from_utf8_lossy(&open.stderr);
    if solo {
        assert!(refused.contains("still live"), "{refused}");
        let key = format!("{APP}/nodes/migration-fixture.1.json").into();
        let record: Value =
            serde_json::from_slice(&store.get(&key).await.unwrap().bytes().await.unwrap()).unwrap();
        assert!(
            record.get("log").is_none(),
            "a solo Node must have no log: {record}"
        );
        let log_prefix = Key::from(format!("{APP}/log"));
        assert!(
            store
                .list(Some(&log_prefix))
                .try_next()
                .await
                .unwrap()
                .is_none(),
            "a solo Node must write no log objects"
        );
    } else {
        assert!(refused.contains("open or recovering"), "{refused}");
    }
    assert!(
        !export.exists(),
        "an incomplete export must not be published"
    );

    if solo {
        // The daemon's stop: celld's Preserve handoff on the internal port.
        let stopped = output(command("curl").args([
            "--noproxy",
            "*",
            "-fsS",
            "--max-time",
            "30",
            "-X",
            "POST",
            "http://127.0.0.1:30561/shutdown?handoff=preserve",
        ]))
        .await;
        assert!(stopped.status.success(), "preserve shutdown: {stopped:?}");
    } else {
        // SIGTERM runs celld's real fold, flush and seal path.
        for node in &nodes {
            assert_eq!(
                unsafe { libc::kill(node.id().unwrap() as libc::pid_t, libc::SIGTERM) },
                0
            );
        }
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
        for &(index, _) in members {
            let key = format!("{APP}/nodes/migration-fixture.{index}.json").into();
            loop {
                let object = store.get(&key).await.unwrap();
                let record: Value = serde_json::from_slice(&object.bytes().await.unwrap()).unwrap();
                if solo {
                    assert!(record.get("log").is_none(), "{record}");
                } else {
                    assert_eq!(record["log"]["state"], "sealed");
                }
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
    .expect("stopped celld Node leases did not expire");
    if matches!(case, Case::RoundTrip | Case::SoloPreserve) {
        r2_inventory(root, &store, &bucket).await;
    }
    let sealed = output(&mut cli(&bucket, &export)).await;
    let workflow_refusal = match case {
        Case::WorkflowPending => Some("non-terminal Workflow (waiting)"),
        Case::WorkflowSparse => Some("Workflow sparse step occurrences"),
        _ => None,
    };
    if let Some(message) = workflow_refusal {
        assert!(
            !sealed.status.success() && String::from_utf8_lossy(&sealed.stderr).contains(message),
            "expected {message}: {sealed:?}"
        );
        assert!(!export.exists());
        assert!(store.get(&"_organism/lease.json".into()).await.is_err());
        weed.kill().await.unwrap();
        return;
    }
    assert!(
        sealed.status.success(),
        "{}",
        String::from_utf8_lossy(&sealed.stderr)
    );
    assert_eq!(
        fs::metadata(&export).unwrap().permissions().mode() & 0o777,
        0o700
    );
    if case == Case::Prune {
        prune_fixture(&store, &bucket, &export).await;
        timeout(Duration::from_secs(10), weed.kill())
            .await
            .unwrap()
            .unwrap();
        return;
    }
    let manifest_path = export.join("manifest.json");
    assert_eq!(
        fs::metadata(&manifest_path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let manifest_bytes = fs::read(&manifest_path).unwrap();
    let manifest: Value = serde_json::from_slice(&manifest_bytes).unwrap();
    assert_eq!(manifest["app"], APP);
    let cells = manifest["cells"].as_array().unwrap();
    if case == Case::QueueState {
        use futures::TryStreamExt as _;
        let actor = cells
            .iter()
            .find(|cell| cell["rows"]["__queue_messages"] == 3)
            .expect("genuine legacy Queue backlog");
        assert_eq!(actor["rows"]["__queue_transfer_receipts"], 1);
        let hash = format!("{:x}", Sha256::digest(&manifest_bytes));
        denied(
            migrate("import", &bucket, &export, &hash),
            "unsupported celld Queue state: leased or purging messages, retried messages, dead-letter or redrive state",
        )
        .await;
        assert!(store.get(&"_organism/lease.json".into()).await.is_err());
        assert!(
            store
                .list(Some(&format!("{APP}/v1").into()))
                .try_collect::<Vec<_>>()
                .await
                .unwrap()
                .is_empty()
        );
        weed.kill().await.unwrap();
        return;
    }
    assert_eq!(cells.len(), if alarm { 1 } else { 9 });
    if !alarm {
        let blobs = manifest["kv_blobs"].as_array().unwrap();
        assert_eq!(blobs.len(), 1);
        assert_eq!(blobs[0]["size"], 1048577);
        let blob = export.join(blobs[0]["file"].as_str().unwrap());
        assert_eq!(
            fs::metadata(&blob).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let original = fs::read(&blob).unwrap();
        assert_eq!(original, vec![123; 1048577]);
        fs::write(&blob, vec![42; 1048577]).unwrap();
        let mut cmd = migrate(
            "import",
            &bucket,
            &export,
            &format!("{:x}", Sha256::digest(&manifest_bytes)),
        );
        cmd.arg("--r2-seaweedfs-single-gateway");
        denied(cmd, "KV blob checksum mismatch").await;
        fs::write(&blob, original).unwrap();
        assert!(store.get(&"_organism/lease.json".into()).await.is_err());
    }
    let cell = &cells[0];
    assert_eq!(cell["rows"]["records"], 1);
    assert_eq!(cell["rows"]["_cf_KV"], 1);
    assert_eq!(cell["rows"]["item_search"], 1);
    assert!(
        cells
            .iter()
            .any(|cell| cell["rows"]["records"] == 1 && cell["rows"]["_cf_ALARM"] == 1)
    );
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
    let alarm_at = alarm.then(|| {
        db.query_row("SELECT at_ms FROM _cf_ALARM", [], |r| r.get::<_, i64>(0))
            .unwrap()
    });
    drop(db);
    // The normal epoch GC marker is not a segment, and does not make a
    // sealed replica unreadable when the kept epoch covers the cell.
    let scope = cell["cell"].as_str().unwrap();
    let manifest_hash = format!("{:x}", Sha256::digest(&manifest_bytes));
    if let Some(at) = alarm_at {
        let cmd = |operation| migrate(operation, &bucket, &export, &manifest_hash);
        let registry = Key::from(format!("_organism/apps/{APP}.json"));
        let backup = Key::from(format!("_organism/celld-backup/apps/{APP}.json"));
        let legacy = store.get(&registry).await.unwrap().bytes().await.unwrap();
        let wrong = b"not a legacy Registry backup";
        store.put(&backup, wrong.as_slice().into()).await.unwrap();
        denied(cmd("import"), "legacy Registry backup checksum mismatch").await;
        assert_eq!(
            store.get(&backup).await.unwrap().bytes().await.unwrap(),
            wrong.as_slice()
        );
        assert_eq!(
            store.get(&registry).await.unwrap().bytes().await.unwrap(),
            legacy
        );
        store.delete(&backup).await.unwrap();
        let relay =
            owner_put::Relay::start(format!("{bucket}/{backup}"), owner_put::Fault::Refuse).await;
        denied(
            migrate_at(
                "import",
                &bucket,
                &export,
                &manifest_hash,
                owner_put::ENDPOINT,
            ),
            "backup create was not confirmed",
        )
        .await;
        relay.assert_intercepted();
        drop(relay);
        assert!(store.head(&backup).await.is_err());
        assert_eq!(
            store.get(&registry).await.unwrap().bytes().await.unwrap(),
            legacy
        );
        sleep(Duration::from_secs(4)).await;
        // Pause before the immutable backup reaches S3, then fence the
        // migrator by replacing its lease. It must not dispatch the stub.
        let lease = Key::from("_organism/lease.json");
        let pause = owner_put::Relay::start(
            format!("{bucket}/{backup}"),
            owner_put::Fault::CompetingOwner,
        )
        .await;
        let winner = r#"{"holder":"fixture replacement","expiresAt":4102444800000}"#;
        tokio::join!(
            denied(
                migrate_at(
                    "import",
                    &bucket,
                    &export,
                    &manifest_hash,
                    owner_put::ENDPOINT
                ),
                "Bucket lease"
            ),
            async {
                pause.wait_until_paused().await;
                store.put(&lease, winner.into()).await.unwrap();
            },
        );
        pause.assert_intercepted();
        drop(pause);
        assert_eq!(
            store.get(&lease).await.unwrap().bytes().await.unwrap(),
            winner
        );
        assert!(store.head(&backup).await.is_err());
        assert_eq!(
            store.get(&registry).await.unwrap().bytes().await.unwrap(),
            legacy
        );
        store
            .put(
                &lease,
                r#"{"holder":"fixture replacement","expiresAt":0}"#.into(),
            )
            .await
            .unwrap();
        succeeded(cmd("import")).await;
        assert_eq!(
            store.get(&backup).await.unwrap().bytes().await.unwrap(),
            legacy
        );
        let stub = store.get(&registry).await.unwrap().bytes().await.unwrap();
        let stub: Value = serde_json::from_slice(&stub).unwrap();
        assert_eq!(stub["runtime"], "workerd");
        assert!(stub.get("version").is_none());
        assert!(stub.get("deployed").is_none());
        assert_eq!(stub["created"], 0);
        assert_eq!(
            stub["managedBy"],
            json!({"stack":"fixture-stack","stage":"fixture-stage"})
        );
        assert!(stub["app"].get("env").is_none());
        succeeded(cmd("verify")).await;
        let actor = scope.split_once(':').unwrap().1;
        // Independently pin the workerd namespace hash, 11-digit millisecond
        // timestamp (length tag 'k'), and initial sequence. No Node record.
        let key = Key::from(format!(
            "{APP}/v1/alarms/organism-migrate/k{at:x}/9yr3i95B82Kb-OLehEuISQ/{actor}/a1"
        ));
        assert_eq!(
            store.get(&key).await.unwrap().bytes().await.unwrap(),
            "fixture"
        );
        let prefix = format!("{APP}/v1/do/9yr3i95B82Kb-OLehEuISQ/{actor}");
        let snapshot = Key::from(format!("{prefix}/snapshot/ze/zf"));
        let db = unpack_snapshot(root, &store, &snapshot).await;
        assert_eq!(
            db.query_row("SELECT value FROM _cf_METADATA WHERE key=1", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            at * 1_000_000
        );
        let owner = Key::from(format!("{prefix}/own.json"));
        let owner_meta = store.head(&owner).await.unwrap();
        let original = store.head(&key).await.unwrap();
        let stub_meta = store.head(&registry).await.unwrap();
        let backup_meta = store.head(&backup).await.unwrap();
        succeeded(cmd("import")).await;
        assert_eq!(store.head(&key).await.unwrap(), original);
        assert_eq!(store.head(&registry).await.unwrap(), stub_meta);
        assert_eq!(store.head(&backup).await.unwrap(), backup_meta);
        let alarm_bytes = store.get(&key).await.unwrap().bytes().await.unwrap();
        store.delete(&key).await.unwrap();
        denied(cmd("verify"), "alarm index entry is missing").await;
        denied(cmd("import"), "alarm index entry is missing").await;
        assert!(
            store.head(&key).await.is_err(),
            "published imports are not repaired"
        );
        sleep(Duration::from_secs(4)).await;
        // Re-enter the pre-publication state of this disposable fixture to
        // exercise interrupted data publication, not a production rollback.
        store.put(&registry, legacy.clone().into()).await.unwrap();
        succeeded(cmd("import")).await;
        store.put(&registry, legacy.into()).await.unwrap();
        assert_eq!(store.head(&owner).await.unwrap(), owner_meta);
        // The reverse partial state is not one this importer can produce.
        let owner_body = store.get(&owner).await.unwrap().bytes().await.unwrap();
        store.delete(&owner).await.unwrap();
        denied(
            cmd("import"),
            "destination alarm exists without its imported owner",
        )
        .await;
        assert!(store.get(&owner).await.is_err());
        store.put(&owner, owner_body.into()).await.unwrap();
        sleep(Duration::from_secs(4)).await;
        let fault =
            owner_put::Relay::start(format!("{bucket}/{key}"), owner_put::Fault::CompetingOwner)
                .await;
        store.delete(&key).await.unwrap();
        tokio::join!(
            denied(
                migrate_at(
                    "import",
                    &bucket,
                    &export,
                    &manifest_hash,
                    owner_put::ENDPOINT
                ),
                "destination alarm index mismatch"
            ),
            async {
                fault.wait_until_paused().await;
                store.put(&key, "rival!!".into()).await.unwrap();
                fault.resume();
            }
        );
        fault.assert_intercepted();
        drop(fault);
        assert_eq!(
            store.get(&key).await.unwrap().bytes().await.unwrap(),
            "rival!!"
        );
        denied(cmd("verify"), "destination alarm index mismatch").await;
        store.put(&key, alarm_bytes.into()).await.unwrap();
        sleep(Duration::from_secs(4)).await;
    } else {
        let unique = unique.as_deref().unwrap();
        // The interrupted ownership PUT test needs a snapshot without an alarm.
        let unarmed_cell = cells
            .iter()
            .find(|cell| cell["cell"].as_str().unwrap().ends_with(unique))
            .unwrap();
        import_round_trip(
            root,
            &store,
            &bucket,
            &export,
            &manifest_hash,
            unarmed_cell,
            unique,
        )
        .await;
        weed.kill().await.unwrap();
        return;
    }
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
    registry_cas(root, &store, &bucket, &export, &manifest_hash).await;

    weed.kill().await.unwrap();
}

async fn fixture_bucket(root: &Path, bucket: &str) -> celld_ltx::object_store::aws::AmazonS3 {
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
    AmazonS3Builder::new()
        .with_bucket_name(bucket)
        .with_region("us-east-1")
        .with_endpoint(ENDPOINT)
        .with_allow_http(true)
        .with_access_key_id(ACCESS)
        .with_secret_access_key(SECRET)
        .build()
        .unwrap()
}

async fn prune_fixture(
    store: &dyn celld_ltx::object_store::ObjectStore,
    bucket: &str,
    export: &Path,
) {
    let manifest_path = export.join("manifest.json");
    let manifest_bytes = fs::read(&manifest_path).unwrap();
    let mut manifest: Value = serde_json::from_slice(&manifest_bytes).unwrap();
    let cron = manifest["cells"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|cell| cell["cell"] == CRON_CELL)
        .expect("pinned celld must export its real reserved Cron cell");
    assert_eq!(
        cron["rows"]["_cf_ALARM"], 1,
        "legacy Cron has an armed tick"
    );
    let cron_prefix = Key::from(format!("{APP}/cells/{CRON_CELL}"));
    let legacy_cron = || async {
        let mut bytes = BTreeMap::new();
        for meta in store
            .list(Some(&cron_prefix))
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
        {
            let body = store
                .get(&meta.location)
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap();
            bytes.insert(meta.location, body);
        }
        bytes
    };
    let cron_before = legacy_cron().await;
    assert!(cron_before.keys().any(|key| key.as_ref().ends_with(".ltx")));

    malformed_cron_refused(store, bucket, export, cron["file"].as_str().unwrap()).await;

    // Even a repinned manifest cannot change the skipped cell's checked rows.
    cron["rows"]["_cf_ALARM"] = json!(0);
    let bad_manifest = serde_json::to_vec(&manifest).unwrap();
    let bad_hash = format!("{:x}", Sha256::digest(&bad_manifest));
    let import = |hash| {
        let mut cmd = migrate("import", bucket, export, hash);
        cmd.arg("--r2-seaweedfs-single-gateway");
        cmd
    };
    fs::write(&manifest_path, bad_manifest).unwrap();
    denied(
        import(&bad_hash),
        "SQLite image or logical checksum mismatch",
    )
    .await;
    assert!(store.get(&"_organism/lease.json".into()).await.is_err());
    fs::write(&manifest_path, &manifest_bytes).unwrap();

    let hash = format!("{:x}", Sha256::digest(&manifest_bytes));
    succeeded(import(&hash)).await;
    succeeded(migrate("verify", bucket, export, &hash)).await;
    let target = Key::from(format!("{APP}/v1/do"));
    let objects = store
        .list(Some(&target))
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    // Two ordinary DOs, KV, D1, Queue, and three terminal Workflows.
    assert_eq!(
        objects.len(),
        16,
        "eight snapshots and owners, none for Cron"
    );
    let alarms = Key::from(format!("{APP}/v1/alarms"));
    let alarms = store
        .list(Some(&alarms))
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert_eq!(
        alarms.len(),
        2,
        "ordinary DO and Queue alarms, no Cron tick"
    );
    for key in [
        format!("{APP}/unrecognized/keep"),
        format!("{APP}-other/cells/keep"),
    ] {
        store.put(&Key::from(key), "keep".into()).await.unwrap();
    }
    let prefix = Key::from(format!("{APP}/cells"));
    let mut source = store
        .list(Some(&prefix))
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    source.sort_by(|a, b| a.location.cmp(&b.location));
    let mut objects = Vec::new();
    for meta in source.into_iter().filter(|meta| {
        meta.location.as_ref().contains("/ltx/") && meta.location.as_ref().ends_with(".ltx")
    }) {
        let object = store.get(&meta.location).await.unwrap();
        let content_type = object
            .attributes
            .get(&Attribute::ContentType)
            .map(AsRef::<str>::as_ref)
            .map(str::to_owned);
        let litestream_timestamp = object
            .attributes
            .get(&Attribute::Metadata("litestream-timestamp".into()))
            .map(AsRef::<str>::as_ref)
            .map(str::to_owned);
        let bytes = object.bytes().await.unwrap();
        write_private(
            &export.join(format!("prune-{:08}.ltx", objects.len())),
            &bytes,
        );
        objects.push(json!({"key":meta.location.as_ref(),"sha256":format!("{:x}",Sha256::digest(&bytes)),
            "size":meta.size,"etag":meta.e_tag,"last_modified":meta.last_modified.to_rfc3339(),"content_type":content_type,
            "litestream_timestamp":litestream_timestamp}));
    }
    assert!(!objects.is_empty());
    let allowlist = serde_json::to_vec(
        &json!({"format":1,"endpoint":ENDPOINT,"bucket":bucket,"region":"us-east-1","app":APP,
        "manifest_sha256":hash,"objects":objects}),
    )
    .unwrap();
    write_private(&export.join("prune.json"), &allowlist);
    let allowlist_hash = format!("{:x}", Sha256::digest(&allowlist));
    let preview = || {
        let mut cmd = migrate("prune", bucket, export, &hash);
        cmd.args(["--allowlist-sha256", &allowlist_hash]);
        cmd
    };
    let inventory = || async {
        let mut meta = store.list(None).try_collect::<Vec<_>>().await.unwrap();
        meta.sort_by(|a, b| a.location.cmp(&b.location));
        meta
    };
    let before = inventory().await;
    let result = output(&mut preview()).await;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let report = String::from_utf8(result.stdout).unwrap();
    let candidates: Vec<String> = report
        .lines()
        .filter_map(|line| line.strip_prefix("candidate: "))
        .map(|key| serde_json::from_str(key).unwrap())
        .collect();
    assert_eq!(
        candidates,
        objects
            .iter()
            .map(|object| object["key"].as_str().unwrap())
            .collect::<Vec<_>>()
    );
    let plan = report
        .lines()
        .find_map(|line| line.strip_prefix("plan SHA-256: "))
        .unwrap();
    assert_eq!(plan.len(), 64);
    let confirm = |digest: &str| {
        let mut cmd = preview();
        cmd.args(["--stopped-and-sealed", "--confirm", digest]);
        cmd
    };
    let mut missing_attestation = preview();
    missing_attestation.args(["--confirm", plan]);
    denied(missing_attestation, "--stopped-and-sealed").await;
    denied(confirm(&"0".repeat(64)), "confirmation does not match").await;
    denied(
        confirm(plan),
        "no verified generation-conditional single-key DELETE",
    )
    .await;
    assert_eq!(inventory().await, before);

    let mut foreign: Value = serde_json::from_slice(&allowlist).unwrap();
    foreign["objects"][0]["key"] = json!(candidates[0].replacen(APP, &format!("{APP}-other"), 1));
    let foreign = serde_json::to_vec(&foreign).unwrap();
    fs::write(export.join("prune.json"), &foreign).unwrap();
    denied(confirm(plan), "prune allowlist checksum mismatch").await;
    let mut outside = migrate("prune", bucket, export, &hash);
    outside.args([
        "--allowlist-sha256",
        &format!("{:x}", Sha256::digest(foreign)),
    ]);
    denied(outside, "not canonical celld LTX for this App").await;
    fs::write(export.join("prune.json"), &allowlist).unwrap();

    // Never use the retained Cron cell as the probe's destructive test key.
    let probe = candidates
        .iter()
        .position(|key| !key.starts_with(&format!("{cron_prefix}/")))
        .expect("a non-Cron LTX segment for the disposable probe");
    let backup = export.join(format!("prune-{probe:08}.ltx"));
    let original = fs::read(&backup).unwrap();
    let mut corrupt = original.clone();
    corrupt[0] ^= 1;
    fs::write(&backup, corrupt).unwrap();
    denied(confirm(plan), "raw backup checksum mismatch").await;
    fs::write(&backup, &original).unwrap();
    assert_eq!(inventory().await, before);

    let registry = Key::from(format!("_organism/apps/{APP}.json"));
    let stub = store.get(&registry).await.unwrap().bytes().await.unwrap();
    let mut rival: Value = serde_json::from_slice(&stub).unwrap();
    rival["created"] = json!(999_999_999);
    store
        .put(&registry, serde_json::to_vec(&rival).unwrap().into())
        .await
        .unwrap();
    denied(confirm(plan), "live Registry record conflicts").await;
    store.put(&registry, stub.into()).await.unwrap();

    let key = Key::parse(&candidates[probe]).unwrap();
    let unrelated = Key::parse(candidates[probe].replace("/e1/", "/e999999999/")).unwrap();
    assert_ne!(key, unrelated);
    store
        .put_opts(
            &unrelated,
            "unexplained synthetic replica".into(),
            celld_ltx::object_store::PutMode::Create.into(),
        )
        .await
        .unwrap();
    let with_extra = inventory().await;
    denied(confirm(plan), "unexplained legacy LTX key").await;
    assert_eq!(inventory().await, with_extra);
    store.delete(&unrelated).await.unwrap(); // Fixture-only sentinel; exact bytes above.

    prune_delete_probe(store, bucket, &key, original, preview(), confirm(plan)).await;
    succeeded(migrate("verify", bucket, export, &hash)).await;
    assert_eq!(legacy_cron().await, cron_before);
    println!("legacy Cron bytes retained; no workerd snapshot, owner, or tick");
    let after = inventory().await;
    assert_eq!(
        before
            .iter()
            .filter(|meta| meta.location != key && meta.location != registry)
            .collect::<Vec<_>>(),
        after
            .iter()
            .filter(|meta| meta.location != key && meta.location != registry)
            .collect::<Vec<_>>()
    );
}

async fn malformed_cron_refused(
    store: &dyn celld_ltx::object_store::ObjectStore,
    bucket: &str,
    export: &Path,
    cron_file: &str,
) {
    use celld_ltx::TXID;
    use celld_ltx::ltx::{HEADER_FLAG_NO_CHECKSUM, Header, VERSION, encode_file};

    // Seed a separate disposable Bucket; never modify the genuine replica.
    let root = export.parent().unwrap();
    let bucket = format!("{bucket}-bad-cron");
    let bad = fixture_bucket(root, &bucket).await;
    for key in [
        format!("_organism/apps/{APP}.json"),
        format!("{APP}/nodes/migration-fixture.1.json"),
    ] {
        let key = Key::from(key);
        let bytes = store.get(&key).await.unwrap().bytes().await.unwrap();
        bad.put(&key, bytes.into()).await.unwrap();
    }
    let image = root.join("bad-cron.sqlite");
    fs::copy(export.join(cron_file), &image).unwrap();
    let db = Connection::open(&image).unwrap();
    assert_eq!(
        db.execute("UPDATE _cf_ALARM SET scope = '.cron:other'", [])
            .unwrap(),
        1
    );
    let page_size: usize = db
        .query_row("PRAGMA page_size", [], |row| row.get(0))
        .unwrap();
    drop(db);
    let bytes = fs::read(image).unwrap();
    let pages = bytes
        .chunks_exact(page_size)
        .enumerate()
        .map(|(index, bytes)| (u32::try_from(index + 1).unwrap(), bytes.to_vec()))
        .collect::<Vec<_>>();
    let ltx = encode_file(
        &Header {
            version: VERSION,
            flags: HEADER_FLAG_NO_CHECKSUM,
            page_size: page_size.try_into().unwrap(),
            commit: pages.len().try_into().unwrap(),
            min_txid: TXID(1),
            max_txid: TXID(1),
            ..Header::default()
        },
        &pages,
        0,
    )
    .unwrap();
    let prefix = format!("{APP}/cells/{CRON_CELL}");
    bad.put(
        &Key::from(format!("{prefix}/own.json")),
        r#"{"epoch":1}"#.into(),
    )
    .await
    .unwrap();
    bad.put(
        &Key::from(format!(
            "{prefix}/ltx/e1/0000/0000000000000001-0000000000000001.ltx"
        )),
        ltx.into(),
    )
    .await
    .unwrap();
    let export = root.join("bad-cron-export");
    succeeded(cli(&bucket, &export)).await;
    let hash = format!(
        "{:x}",
        Sha256::digest(fs::read(export.join("manifest.json")).unwrap())
    );
    denied(
        migrate("import", &bucket, &export, &hash),
        "unexpected celld Cron metadata",
    )
    .await;
    assert!(bad.head(&"_organism/lease.json".into()).await.is_err());
    let target = Key::from(format!("{APP}/v1"));
    assert!(bad.list(Some(&target)).try_next().await.unwrap().is_none());
}

async fn prune_delete_probe(
    store: &dyn celld_ltx::object_store::ObjectStore,
    bucket: &str,
    key: &Key,
    recovery: Vec<u8>,
    preview: Command,
    confirm: Command,
) {
    use celld_ltx::object_store::{PutMode, PutOptions, UpdateVersion};

    let object = store.get(key).await.unwrap();
    let original_etag = object.meta.e_tag.clone().unwrap();
    let original_attributes = object.attributes.clone();
    assert_eq!(object.bytes().await.unwrap(), recovery);
    let changed = b"synthetic different-body replacement";
    let written = store
        .put_opts(
            key,
            changed.as_slice().into(),
            PutMode::Update(UpdateVersion {
                e_tag: Some(original_etag.clone()),
                version: None,
            })
            .into(),
        )
        .await
        .unwrap();
    assert_ne!(written.e_tag.as_deref(), Some(original_etag.as_str()));
    let delete = |etag: &str| {
        let mut cmd = command("curl");
        cmd.args([
            "--silent",
            "--show-error",
            "--noproxy",
            "*",
            "--output",
            "/dev/null",
            "--write-out",
            "%{http_code}",
            "--request",
            "DELETE",
            "--aws-sigv4",
            "aws:amz:us-east-1:s3",
            "--user",
            &format!("{ACCESS}:{SECRET}"),
            "--header",
            &format!("If-Match: {etag}"),
            &format!("{ENDPOINT}/{bucket}/{}", key.as_ref().replace(':', "%3A")),
        ]);
        cmd
    };
    let response = output(&mut delete(&original_etag)).await;
    assert_eq!(response.stdout, b"412", "{response:?}");
    assert_eq!(
        store.get(key).await.unwrap().bytes().await.unwrap(),
        changed.as_slice()
    );
    denied(confirm, "legacy LTX source metadata drift").await;

    let mut replacement = original_attributes.clone();
    replacement.insert(
        Attribute::Metadata("fixture-replacement".into()),
        "same ETag, new metadata".into(),
    );
    let written = store
        .put_opts(
            key,
            recovery.clone().into(),
            PutOptions {
                mode: PutMode::Update(UpdateVersion {
                    e_tag: written.e_tag,
                    version: None,
                }),
                attributes: replacement,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let object = store.get(key).await.unwrap();
    assert_eq!(written.e_tag.as_deref(), Some(original_etag.as_str()));
    assert_eq!(
        object
            .attributes
            .get(&Attribute::Metadata("fixture-replacement".into()))
            .unwrap()
            .as_ref(),
        "same ETag, new metadata"
    );
    assert_eq!(object.bytes().await.unwrap(), recovery);

    // Deliberately exercise the unsafe backend behavior on this one synthetic
    // key. Both the payload and the replacement metadata are recoverable above.
    let response = output(&mut delete(&original_etag)).await;
    assert_eq!(response.stdout, b"204", "{response:?}");
    assert!(matches!(
        store.head(key).await,
        Err(celld_ltx::object_store::Error::NotFound { .. })
    ));
    println!(
        "SeaweedFS: stale different ETag returned 412; stale same-ETag replacement returned 204 and was deleted"
    );
    let before = store.list(None).try_collect::<Vec<_>>().await.unwrap();
    denied(
        preview,
        "partial legacy LTX inventory; missing checked keys",
    )
    .await;
    assert_eq!(
        store.list(None).try_collect::<Vec<_>>().await.unwrap(),
        before
    );
    store
        .put_opts(
            key,
            recovery.clone().into(),
            PutOptions {
                mode: PutMode::Create,
                attributes: original_attributes.clone(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let restored = store.get(key).await.unwrap();
    assert_eq!(restored.meta.e_tag.as_deref(), Some(original_etag.as_str()));
    assert_eq!(restored.attributes, original_attributes);
    assert_eq!(restored.bytes().await.unwrap(), recovery);
    println!("recovered the test key with exact raw bytes and object attributes");
}

fn write_private(path: &Path, bytes: &[u8]) {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .unwrap()
        .write_all(bytes)
        .unwrap();
}

async fn registry_cas(
    root: &Path,
    store: &dyn celld_ltx::object_store::ObjectStore,
    bucket: &str,
    export: &Path,
    hash: &str,
) {
    use owner_put::{Fault, Relay};
    let registry = Key::from(format!("_organism/apps/{APP}.json"));
    let backup = Key::from(format!("_organism/celld-backup/apps/{APP}.json"));
    let legacy = store.get(&registry).await.unwrap();
    let etag = legacy.meta.e_tag.clone().unwrap();
    let legacy = legacy.bytes().await.unwrap();
    let backup_meta = store.head(&backup).await.unwrap();
    let via_relay = || migrate_at("import", bucket, export, hash, owner_put::ENDPOINT);
    let live_path = format!("{bucket}/{registry}");
    let relay = Relay::start_update(live_path.clone(), Fault::Refuse, &etag).await;
    denied(via_relay(), "stub CAS was not confirmed").await;
    relay.assert_intercepted();
    drop(relay);
    assert_eq!(
        store.get(&registry).await.unwrap().bytes().await.unwrap(),
        legacy
    );
    denied(
        migrate("verify", bucket, export, hash),
        "stub is not published",
    )
    .await;
    sleep(Duration::from_secs(4)).await;

    let relay = Relay::start_update(live_path.clone(), Fault::CompetingOwner, &etag).await;
    // A different incarnation of the same name wins between plan and PUT.
    let rival = r#"{"app":{"name":"migration-fixture"},"created":2,"generation":1,"port":30560,"nonce":"competing-writer"}"#;
    tokio::join!(denied(via_relay(), "stub CAS was not confirmed"), async {
        relay.wait_until_paused().await;
        store.put(&registry, rival.into()).await.unwrap();
        relay.resume();
    });
    relay.assert_intercepted();
    drop(relay);
    assert_eq!(
        store.get(&registry).await.unwrap().bytes().await.unwrap(),
        rival
    );
    denied(
        migrate("import", bucket, export, hash),
        "live Registry record conflicts",
    )
    .await;
    assert_eq!(store.head(&backup).await.unwrap(), backup_meta);
    assert_eq!(
        store.get(&backup).await.unwrap().bytes().await.unwrap(),
        legacy
    );
    // Out-of-band fixture reset, not the rollback protocol.
    store.put(&registry, legacy.clone().into()).await.unwrap();
    sleep(Duration::from_secs(4)).await;
    let relay = Relay::start_update(live_path, Fault::LoseResponse, &etag).await;
    succeeded(via_relay()).await;
    relay.assert_intercepted();
    drop(relay);
    let verified = output(&mut migrate("verify", bucket, export, hash)).await;
    assert!(verified.status.success(), "{verified:?}");
    println!("{}", String::from_utf8(verified.stdout).unwrap().trim());
    assert_eq!(store.head(&backup).await.unwrap(), backup_meta);
    if let Some(binary) = std::env::var_os("ORGANISM_MIGRATE_TEST_ORGANISMCTL") {
        idle_daemon(root, &binary, bucket).await;
        sleep(Duration::from_secs(4)).await;
    }
    let active_meta = store.head(&registry).await.unwrap();
    let lease = Key::from("_organism/lease.json");
    let lease_meta = store.head(&lease).await.unwrap();
    let mut committed = migrate("rollback", bucket, export, hash);
    committed.args(["--confirm", "--stopped-and-sealed"]);
    denied(
        committed,
        "rollback does not authenticate legacy deployments",
    )
    .await;
    assert_eq!(store.head(&lease).await.unwrap(), lease_meta);
    assert_eq!(store.head(&registry).await.unwrap(), active_meta);
    rollback_fixture(root, store, &legacy, rival).await;
}

async fn rollback_fixture(
    root: &Path,
    original: &dyn celld_ltx::object_store::ObjectStore,
    legacy: &[u8],
    rival: &'static str,
) {
    use owner_put::{Fault, Relay};
    let bucket = &format!("rollback-test-{}", std::process::id());
    let store = fixture_bucket(root, bucket).await;
    // Seed dormant, sealed data without any legacy deploy selector/payloads.
    // The genuine celld replicas remain intact in the original fixture Bucket.
    for layout in ["cells", "nodes", "log"] {
        let prefix = Key::from(format!("{APP}/{layout}"));
        let mut objects = original.list(Some(&prefix));
        while let Some(meta) = objects.try_next().await.unwrap() {
            let bytes = original
                .get(&meta.location)
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap();
            store.put(&meta.location, bytes.into()).await.unwrap();
        }
    }
    let registry = Key::from(format!("_organism/apps/{APP}.json"));
    let backup = Key::from(format!("_organism/celld-backup/apps/{APP}.json"));
    let mut dormant: Value = serde_json::from_slice(legacy).unwrap();
    for field in ["version", "artifact", "deployed"] {
        dormant.as_object_mut().unwrap().remove(field);
    }
    let legacy = serde_json::to_vec_pretty(&dormant).unwrap();
    let etag = store
        .put(&registry, legacy.clone().into())
        .await
        .unwrap()
        .e_tag
        .unwrap();
    let export = &root.join("rollback-export");
    succeeded(cli(bucket, export)).await;
    let hash = &format!(
        "{:x}",
        Sha256::digest(fs::read(export.join("manifest.json")).unwrap())
    );
    succeeded(migrate("import", bucket, export, hash)).await;
    let active_meta = store.head(&registry).await.unwrap();
    let backup_meta = store.head(&backup).await.unwrap();
    let lease = Key::from("_organism/lease.json");
    let lease_meta = store.head(&lease).await.unwrap();
    let preview = output(&mut migrate("rollback", bucket, export, hash)).await;
    assert!(preview.status.success(), "{preview:?}");
    assert!(String::from_utf8_lossy(&preview.stdout).contains("would restore"));
    assert_eq!(store.head(&registry).await.unwrap(), active_meta);
    assert_eq!(store.head(&backup).await.unwrap(), backup_meta);
    assert_eq!(store.head(&lease).await.unwrap(), lease_meta);

    let apply = |endpoint| {
        let mut cmd = migrate_at("rollback", bucket, export, hash, endpoint);
        cmd.args([
            "--confirm",
            "--stopped-and-sealed",
            "--lease-ttl-seconds",
            "3",
        ]);
        cmd
    };
    let mut no_seal = migrate("rollback", bucket, export, hash);
    no_seal.arg("--confirm");
    denied(no_seal, "--stopped-and-sealed").await;
    let stub = store.get(&registry).await.unwrap().bytes().await.unwrap();
    let unrelated = Key::from(format!("{APP}-unrelated/v1/do/sentinel"));
    store.put(&unrelated, "unrelated".into()).await.unwrap();
    // All faults below are deliberate writes to this disposable Bucket.
    assert_eq!(
        store.get(&backup).await.unwrap().bytes().await.unwrap(),
        legacy
    );
    store.delete(&backup).await.unwrap();
    denied(apply(ENDPOINT), "legacy Registry backup is missing").await;
    store
        .put(&backup, "synthetic wrong backup".into())
        .await
        .unwrap();
    denied(apply(ENDPOINT), "legacy Registry backup checksum mismatch").await;
    store.put(&backup, legacy.clone().into()).await.unwrap();
    let lease_body = store.get(&lease).await.unwrap().bytes().await.unwrap();
    let malformed_lease = r#"{"holder":"fixture","expiresAt":"unknown"}"#;
    store.put(&lease, malformed_lease.into()).await.unwrap();
    denied(apply(ENDPOINT), "invalid Bucket lease record").await;
    assert_eq!(
        store.get(&lease).await.unwrap().bytes().await.unwrap(),
        malformed_lease
    );
    store.put(&lease, lease_body.into()).await.unwrap();
    let selector = Key::from(format!("{APP}/deploy/current.json"));
    let selector_body = r#"{"version":"synthetic-marker","prefix":"deploy/version"}"#;
    store.put(&selector, selector_body.into()).await.unwrap();
    denied(apply(ENDPOINT), "legacy deploy objects are present").await;
    assert_eq!(
        store.get(&selector).await.unwrap().bytes().await.unwrap(),
        selector_body
    );
    store.delete(&selector).await.unwrap();
    denied(
        migrate("rollback", bucket, export, &"0".repeat(64)),
        "manifest checksum mismatch",
    )
    .await;
    let newer = Key::from(format!("{APP}/v1/nodes/other.json"));
    store
        .put(&newer, "synthetic workerd run marker".into())
        .await
        .unwrap();
    denied(
        apply(ENDPOINT),
        "unexpected or unversioned workerd destination object",
    )
    .await;
    assert_eq!(
        store.get(&newer).await.unwrap().bytes().await.unwrap(),
        "synthetic workerd run marker"
    );
    store.delete(&newer).await.unwrap();
    sleep(Duration::from_secs(4)).await;
    assert_eq!(store.head(&registry).await.unwrap(), active_meta);

    let live_path = format!("{bucket}/{registry}");
    let stub_etag = active_meta.e_tag.as_deref().unwrap();
    let relay = Relay::start_update(live_path.clone(), Fault::CompetingOwner, stub_etag).await;
    tokio::join!(
        denied(apply(owner_put::ENDPOINT), "restore CAS was not confirmed"),
        async {
            relay.wait_until_paused().await;
            store.put(&registry, rival.into()).await.unwrap();
            relay.resume();
        }
    );
    relay.assert_intercepted();
    drop(relay);
    assert_eq!(
        store.get(&registry).await.unwrap().bytes().await.unwrap(),
        rival
    );
    denied(apply(ENDPOINT), "live Registry record conflicts").await;
    store.put(&registry, stub.into()).await.unwrap();
    sleep(Duration::from_secs(4)).await;

    let preserved = || async {
        store
            .list(None)
            .try_filter(|meta| {
                std::future::ready(meta.location != lease && meta.location != registry)
            })
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
    };
    let before = preserved().await;
    let relay = Relay::start_update(live_path, Fault::LoseResponse, stub_etag).await;
    succeeded(apply(owner_put::ENDPOINT)).await;
    relay.assert_intercepted();
    drop(relay);
    let restored_meta = store.head(&registry).await.unwrap();
    assert_ne!(restored_meta.e_tag.as_deref(), Some(stub_etag));
    assert_ne!(restored_meta.e_tag.as_ref(), Some(&etag));
    let mut restored: Value =
        serde_json::from_slice(&store.get(&registry).await.unwrap().bytes().await.unwrap())
            .unwrap();
    let mut original: Value = serde_json::from_slice(&legacy).unwrap();
    let nonce = restored.as_object_mut().unwrap().remove("nonce").unwrap();
    assert!(
        nonce
            .as_str()
            .unwrap()
            .starts_with(&format!("celld-rollback-v1:{hash}:"))
    );
    original.as_object_mut().unwrap().remove("nonce");
    assert_eq!(restored, original);
    succeeded(apply(ENDPOINT)).await;
    assert_eq!(store.head(&registry).await.unwrap(), restored_meta);
    assert_eq!(before, preserved().await);
    assert_eq!(
        store.get(&backup).await.unwrap().bytes().await.unwrap(),
        legacy
    );
    denied(
        migrate("import", bucket, export, hash),
        "live Registry record conflicts",
    )
    .await;
}

async fn idle_daemon(root: &Path, binary: &std::ffi::OsStr, bucket: &str) {
    let config = json!({
        "bucket": bucket, "endpoint": ENDPOINT, "dataDir": "daemon-data",
        "api": {"socket": "run/daemon.sock", "listen": "127.0.0.1:30567"},
        "lease": {"ttlSeconds": 3}, "celld": {"version": "0.6.3"},
        "sandbox": {"mode": "none"}, "storageCredentials": {"mode": "shared"},
        "limits": {"mode": "none"}, "budget": {"memoryMb": 2048},
    });
    fs::write(root.join("daemon.json"), config.to_string()).unwrap();
    let log = root.join("daemon.log");
    let mut daemon = command(binary)
        .current_dir(root)
        .env("ORGANISM_API_TOKEN", SECRET)
        .args(["daemon", "--config", "daemon.json"])
        .stdout(File::create(&log).unwrap())
        .stderr(File::options().append(true).open(&log).unwrap())
        .spawn()
        .unwrap();
    let app = timeout(Duration::from_secs(20), async {
        loop {
            assert!(
                daemon.try_wait().unwrap().is_none(),
                "{}",
                fs::read_to_string(&log).unwrap()
            );
            let response = output(command("curl").args([
                "--noproxy",
                "*",
                "-fsS",
                "--max-time",
                "1",
                "-H",
                &format!("Authorization: Bearer {SECRET}"),
                &format!("http://127.0.0.1:30567/apps/{APP}"),
            ]))
            .await;
            if response.status.success() {
                break serde_json::from_slice::<Value>(&response.stdout).unwrap();
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "daemon did not load stub: {}",
            fs::read_to_string(&log).unwrap()
        )
    });
    assert_eq!(app["owner"], "fixture");
    assert_eq!(app["managedBy"]["stack"], "fixture-stack");
    assert_eq!(app["nodes"], json!([]));
    assert_eq!(app["workers"], json!([]));
    assert!(app["version"].is_null());
    assert!(app.get("startError").is_none());
    println!("production daemon parsed the workerd Registry stub as idle");
    assert!(
        output(command("kill").args(["-TERM", &daemon.id().unwrap().to_string()]))
            .await
            .status
            .success()
    );
    assert!(
        timeout(Duration::from_secs(10), daemon.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

async fn queue_peek(root: &Path, celld: &std::ffi::OsStr, prefix: &str) -> Vec<Value> {
    let peek = output(command(celld).current_dir(root).args([
        "queue",
        "peek",
        "fixture-queue",
        "--json",
        "--bucket",
        prefix,
        "--endpoint",
        ENDPOINT,
    ]))
    .await;
    assert!(peek.status.success(), "celld Queue peek: {peek:?}");
    let rows: Value = serde_json::from_slice(&peek.stdout).unwrap();
    rows["messages"]
        .as_array()
        .expect("celld peek JSON records")
        .clone()
}

async fn queue_states(root: &Path, celld: &std::ffi::OsStr, prefix: &str) {
    let sent = curl("http://127.0.0.1:30560/queue-state/bytes").await;
    assert!(sent.status.success(), "celld Queue bytes send: {sent:?}");
    timeout(Duration::from_secs(15), async {
        loop {
            if [1, 2].iter().any(|node| {
                fs::read_to_string(root.join(format!("migration-fixture.{node}.log")))
                    .unwrap()
                    .contains("queue-bytes-observed:Uint8Array:128")
            }) && queue_peek(root, celld, prefix).await.is_empty()
            {
                break;
            }
            sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .expect("celld consumer did not receive and acknowledge Uint8Array");
    for (value, field, expected) in [
        ("retry", "attempts", json!(1)),
        ("hold", "state", json!("leased")),
        ("dead", "deadLetterSource", json!("fixture-letters-in")),
    ] {
        let sent = curl(&format!("http://127.0.0.1:30560/queue-state/{value}")).await;
        assert!(sent.status.success(), "celld Queue send {value}: {sent:?}");
        let mut last = Vec::new();
        let observed = timeout(Duration::from_secs(20), async {
            loop {
                last = queue_peek(root, celld, prefix).await;
                if last.iter().any(|row| row[field] == expected) {
                    break;
                }
                sleep(Duration::from_millis(250)).await;
            }
        })
        .await;
        assert!(
            observed.is_ok(),
            "celld Queue did not reach {field}={expected}: {last:?}"
        );
    }
}

async fn r2_inventory(root: &Path, store: &dyn celld_ltx::object_store::ObjectStore, bucket: &str) {
    let export = root.join("r2-export");
    let receipt = format!("{APP}/r2-multipart/receipt").into();
    store
        .put(&receipt, "not an R2 object".into())
        .await
        .unwrap();
    succeeded(cli(bucket, &export)).await;
    let bytes = fs::read(export.join("manifest.json")).unwrap();
    let document: Value = serde_json::from_slice(&bytes).unwrap();
    let objects = document["r2_objects"].as_array().unwrap();
    assert_eq!(objects.len(), 2);
    let multi = &objects[0];
    assert_eq!(
        multi["source_key"],
        format!("{APP}/r2/fixture-r2/multi/big.bin")
    );
    assert_eq!(
        multi["destination_key"],
        format!("{APP}/buckets/fixture-r2/multi/big.bin")
    );
    assert_eq!(multi["size"], 2 * 5 * 1024 * 1024 + 7);
    let legacy = format!("{APP}/r2/fixture-r2/nested/ma%C3%B1ana%25%7E");
    let objects = &objects[1..];
    assert_eq!(objects[0]["source_key"], legacy);
    assert_eq!(
        objects[0]["destination_key"],
        format!("{APP}/buckets/fixture-r2/nested/mañana%~")
    );
    assert_eq!(objects[0]["size"], 8);
    assert_eq!(
        objects[0]["sha256"],
        format!("{:x}", Sha256::digest(b"celld R2"))
    );
    assert_eq!(objects[0]["metadata_sha256"].as_str().unwrap().len(), 64);
    denied(
        migrate(
            "import",
            bucket,
            &export,
            &format!("{:x}", Sha256::digest(&bytes)),
        ),
        "R2 publication requires",
    )
    .await;
    assert!(store.get(&"_organism/lease.json".into()).await.is_err());
    assert_eq!(
        store.get(&receipt).await.unwrap().bytes().await.unwrap(),
        "not an R2 object"
    );
    let unsafe_key = celld_ltx::object_store::path::Path::parse(format!(
        "{APP}/r2/fixture-r2/nested/%2E%2E/alias"
    ))
    .unwrap();
    store
        .put(&unsafe_key, "must not reach aliased destination".into())
        .await
        .unwrap();
    let refused = root.join("r2-unsafe");
    denied(cli(bucket, &refused), "unsafe decoded R2 key").await;
    assert!(!refused.exists());
    store.delete(&unsafe_key).await.unwrap();
    assert!(store.get(&Key::parse(legacy).unwrap()).await.is_ok());
}

fn migrate(operation: &str, bucket: &str, export: &Path, hash: &str) -> Command {
    migrate_at(operation, bucket, export, hash, ENDPOINT)
}

fn migrate_at(operation: &str, bucket: &str, export: &Path, hash: &str, endpoint: &str) -> Command {
    let mut cmd = command(env!("CARGO_BIN_EXE_organism-migrate"));
    cmd.args([
        operation,
        "--endpoint",
        endpoint,
        "--bucket",
        bucket,
        "--app",
        APP,
        "--script",
        APP,
        "--manifest-sha256",
        hash,
        "--from",
    ])
    .arg(export);
    if operation == "import" {
        cmd.args(["--lease-ttl-seconds", "3"]);
    }
    cmd
}

async fn denied(mut cmd: Command, expected: &str) {
    let response = output(&mut cmd).await;
    assert!(
        !response.status.success(),
        "unexpected success: {response:?}"
    );
    assert!(
        String::from_utf8_lossy(&response.stderr).contains(expected),
        "expected {expected}: {response:?}"
    );
}

async fn succeeded(mut cmd: Command) {
    let response = output(&mut cmd).await;
    assert!(
        response.status.success(),
        "{response:?}: {}",
        String::from_utf8_lossy(&response.stderr)
    );
}

async fn curl(url: &str) -> Output {
    output(command("curl").args(["--noproxy", "*", "-fsS", "--max-time", "10", url])).await
}

async fn unpack_snapshot(
    root: &Path,
    store: &dyn celld_ltx::object_store::ObjectStore,
    key: &Key,
) -> Connection {
    let bytes = store.get(key).await.unwrap().bytes().await.unwrap();
    let path = root.join("target-check.sqlite");
    let mut decoded = flate2::read::GzDecoder::new(bytes.as_ref());
    // Skip the standard Cap'n Proto message; the single SQLite lane follows.
    capnp::serialize::read_message(&mut decoded, Default::default()).unwrap();
    std::io::copy(&mut decoded, &mut File::create(&path).unwrap()).unwrap();
    println!(
        "fixture snapshot {key}: SQLite SHA-256 {:x}",
        Sha256::digest(fs::read(&path).unwrap())
    );
    Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap()
}

async fn import_round_trip(
    root: &Path,
    store: &dyn celld_ltx::object_store::ObjectStore,
    bucket: &str,
    export: &Path,
    hash: &str,
    cell: &Value,
    unique: &str,
) {
    use celld_ltx::object_store::path::Path as Key;
    use futures::TryStreamExt as _;
    let cmd = |operation| {
        let mut cmd = migrate(operation, bucket, export, hash);
        cmd.arg("--r2-seaweedfs-single-gateway");
        cmd
    };
    let r2_source = Key::parse(format!("{APP}/r2/fixture-r2/nested/ma%C3%B1ana%25%7E")).unwrap();
    let r2_target = Key::parse(format!("{APP}/buckets/fixture-r2/nested/mañana%~")).unwrap();
    let lease = Key::from("_organism/lease.json");
    let (_, actor) = cell["cell"].as_str().unwrap().split_once(':').unwrap();
    let prefix = format!("{APP}/v1/do/9yr3i95B82Kb-OLehEuISQ/{actor}");
    let owner = Key::from(format!("{prefix}/own.json"));
    let snapshot = Key::from(format!("{prefix}/snapshot/ze/zf"));

    denied(
        migrate("import", bucket, export, &"0".repeat(64)),
        "manifest checksum mismatch",
    )
    .await;
    let manifest_path = export.join("manifest.json");
    let manifest = fs::read_to_string(&manifest_path).unwrap();
    let duplicate = manifest.replacen("\"format\":", "\"format\": 2, \"format\":", 1);
    assert_ne!(manifest, duplicate);
    fs::write(&manifest_path, &duplicate).unwrap();
    let duplicate_hash = format!("{:x}", Sha256::digest(duplicate.as_bytes()));
    denied(
        migrate("import", bucket, export, &duplicate_hash),
        "invalid Export manifest",
    )
    .await;
    fs::write(&manifest_path, manifest).unwrap();
    let registry = Key::from(format!("_organism/apps/{APP}.json"));
    let original_registry = store.get(&registry).await.unwrap().bytes().await.unwrap();
    let mut invalid: Value = serde_json::from_slice(&original_registry).unwrap();
    invalid["deployed"] = json!({"workers":[null]});
    let invalid = serde_json::to_vec(&invalid).unwrap();
    store.put(&registry, invalid.clone().into()).await.unwrap();
    let manifest_bytes = fs::read(&manifest_path).unwrap();
    let mut forged: Value = serde_json::from_slice(&manifest_bytes).unwrap();
    forged["registry_sha256"] = json!(format!("{:x}", Sha256::digest(&invalid)));
    let forged = serde_json::to_vec(&forged).unwrap();
    fs::write(&manifest_path, &forged).unwrap();
    let mut attempt = migrate(
        "import",
        bucket,
        export,
        &format!("{:x}", Sha256::digest(&forged)),
    );
    attempt.arg("--r2-seaweedfs-single-gateway");
    denied(attempt, "invalid legacy Registry record").await;
    assert_eq!(
        store.get(&registry).await.unwrap().bytes().await.unwrap(),
        invalid
    );
    assert!(
        store
            .head(&Key::from(format!(
                "_organism/celld-backup/apps/{APP}.json"
            )))
            .await
            .is_err()
    );
    assert!(store.head(&snapshot).await.is_err());
    fs::write(&manifest_path, manifest_bytes).unwrap();
    let changed_registry = [original_registry.as_ref(), b"\n"].concat();
    store.put(&registry, changed_registry.into()).await.unwrap();
    denied(cmd("import"), "legacy Registry checksum mismatch").await;
    store
        .put(&registry, original_registry.clone().into())
        .await
        .unwrap();
    let local_db = export.join(cell["file"].as_str().unwrap());
    fs::set_permissions(&local_db, fs::Permissions::from_mode(0o644)).unwrap();
    denied(cmd("import"), "private files (0600)").await;
    fs::set_permissions(&local_db, fs::Permissions::from_mode(0o600)).unwrap();
    let original = fs::read(&local_db).unwrap();
    let mut changed = original.clone();
    changed.push(0);
    fs::write(&local_db, changed).unwrap();
    denied(cmd("import"), "checksum mismatch").await;
    fs::write(&local_db, original).unwrap();
    let link = root.join("export-link");
    std::os::unix::fs::symlink(export, &link).unwrap();
    for alias in [
        &link,
        &link.join("."),
        &PathBuf::from(format!("{}/", link.display())),
    ] {
        denied(
            migrate("import", bucket, alias, hash),
            "without following a symlink",
        )
        .await;
    }
    assert!(store.get(&lease).await.is_err());
    denied(cmd("verify"), "is missing").await;
    assert!(store.get(&lease).await.is_err(), "verify is read-only");

    let live_lease = r#"{"holder":"fixture daemon","expiresAt":4102444800000}"#;
    store.put(&lease, live_lease.into()).await.unwrap();
    denied(cmd("import"), "leased by another organismd").await;
    assert_eq!(
        store.get(&lease).await.unwrap().bytes().await.unwrap(),
        live_lease
    );
    assert!(store.get(&snapshot).await.is_err());
    store
        .put(
            &lease,
            r#"{"holder":"fixture daemon","expiresAt":0}"#.into(),
        )
        .await
        .unwrap();

    let rival = r#"{"node":"rival","epoch":2,"from":2}"#;
    store.put(&owner, rival.into()).await.unwrap();
    denied(cmd("import"), "destination ownership mismatch").await;
    assert_eq!(
        store.get(&owner).await.unwrap().bytes().await.unwrap(),
        rival
    );
    assert!(store.get(&snapshot).await.is_err());
    store.delete(&owner).await.unwrap();
    // A failed import leaves its lease to expire; the fixture uses 3s plus skew.
    sleep(Duration::from_secs(4)).await;

    // Pause the actual CopyObject before SeaweedFS sees it, then let another
    // create win. An unconditional copy would replace these bytes.
    use owner_put::{Fault, Relay};
    let relay_path = format!("{bucket}/{APP}/buckets/fixture-r2/nested/ma%C3%B1ana%25~");
    let fault = Relay::start(relay_path, Fault::CompetingOwner).await;
    let copy_via_relay = || {
        let mut cmd = migrate_at("import", bucket, export, hash, owner_put::ENDPOINT);
        cmd.arg("--r2-seaweedfs-single-gateway");
        cmd
    };
    tokio::join!(denied(copy_via_relay(), "destination R2"), async {
        fault.wait_until_paused().await;
        store
            .put(&r2_target, "competing R2 writer".into())
            .await
            .unwrap();
        fault.resume();
    });
    fault.assert_intercepted();
    drop(fault);
    assert_eq!(
        store.get(&r2_target).await.unwrap().bytes().await.unwrap(),
        "competing R2 writer"
    );
    assert!(store.get(&snapshot).await.is_err());
    store.delete(&r2_target).await.unwrap();
    sleep(Duration::from_secs(4)).await;
    succeeded(cmd("import")).await;
    let copied = store.get(&r2_target).await.unwrap();
    let original = store.get(&r2_source).await.unwrap();
    assert_eq!(copied.meta.e_tag, original.meta.e_tag);
    assert_eq!(
        copied
            .attributes
            .get(&Attribute::ContentType)
            .unwrap()
            .as_ref(),
        "text/plain"
    );
    let envelope: Value = serde_json::from_str(
        copied
            .attributes
            .get(&Attribute::Metadata("r2".into()))
            .unwrap()
            .as_ref(),
    )
    .unwrap();
    assert_eq!(envelope["customMetadata"], json!({"MixedCase":"🌍"}));
    assert_eq!(
        envelope["uploaded"],
        original.meta.last_modified.timestamp_millis()
    );
    let r2_meta = copied.meta.clone();
    let r2_attributes = copied.attributes.clone();
    assert_eq!(copied.bytes().await.unwrap(), b"celld R2".as_slice());
    assert_eq!(original.bytes().await.unwrap(), b"celld R2".as_slice());
    let do_prefix = Key::from(format!("{APP}/v1/do"));
    let expected = store
        .list(Some(&do_prefix))
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert_eq!(expected.len(), 16);
    let legacy: Vec<Value> =
        serde_json::from_slice(&fs::read(root.join("legacy-queue.json")).unwrap()).unwrap();
    let at = legacy[0]["visibleAt"].as_i64().unwrap();
    let queue =
        "Iv2JiIrKge5U5qtG0Q0UFQ/24b39b85733c85088f3d04f3226c8eb5cb94972abd407a8f44497a4b14d366c2";
    let alarm = Key::from(format!(
        "{APP}/v1/alarms/organism-migrate/k{at:x}/{queue}/a1"
    ));
    assert_eq!(
        store.get(&alarm).await.unwrap().bytes().await.unwrap(),
        "fixture-queue#0"
    );
    let queue_snapshot = Key::from(format!("{APP}/v1/do/{queue}/snapshot/ze/zf"));
    let db = unpack_snapshot(root, store, &queue_snapshot).await;
    assert_eq!(
        db.query_row(
            "SELECT count(*), sum(size), min(visible_at) FROM messages",
            [],
            |r| Ok((
                r.get::<_, usize>(0)?,
                r.get::<_, u64>(1)?,
                r.get::<_, f64>(2)?
            ))
        )
        .unwrap(),
        (
            legacy.len(),
            legacy
                .iter()
                .map(|row| row["size"].as_u64().unwrap())
                .sum::<u64>(),
            at as f64,
        )
    );
    assert_eq!(
        db.query_row("SELECT value FROM _cf_METADATA WHERE key=1", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        at * 1_000_000
    );
    drop(db);
    // Exactly the Queue and ordinary DO alarm; no Workflow/maintenance alarms.
    assert_eq!(
        store
            .list(Some(&format!("{APP}/v1/alarms").into()))
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .len(),
        2
    );
    // These namespace components come from workerd's cluster hash for the
    // configured D1, Queue and Workflow unique keys. Verify each conversion.
    for namespace in [
        "fxgD4ldA2KgH0CAMzGduuA",
        "Iv2JiIrKge5U5qtG0Q0UFQ",
        "zy6b4gMKWPBl57ofqs8S1g",
    ] {
        let prefix = format!("{APP}/v1/do/{namespace}/");
        let key = &expected
            .iter()
            .find(|object| {
                object.location.as_ref().starts_with(&prefix)
                    && object.location.as_ref().ends_with("/snapshot/ze/zf")
            })
            .unwrap()
            .location;
        let bytes = store.get(key).await.unwrap().bytes().await.unwrap();
        store
            .put(key, "invalid bundled snapshot".into())
            .await
            .unwrap();
        denied(cmd("verify"), "snapshot checksum or format mismatch").await;
        store.put(key, bytes.into()).await.unwrap();
    }
    let expected = store
        .list(Some(&do_prefix))
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    let stored = store.get(&snapshot).await.unwrap().bytes().await.unwrap();
    assert_eq!(
        store.get(&owner).await.unwrap().bytes().await.unwrap(),
        r#"{"node":"","epoch":1,"from":1}"#
    );
    succeeded(cmd("verify")).await;
    succeeded(cmd("import")).await;
    assert_eq!(
        store.head(&r2_target).await.unwrap(),
        r2_meta,
        "matching R2 copies are not replaced"
    );
    assert_eq!(
        store
            .get(&format!("{APP}/r2-multipart/receipt").into())
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap(),
        "not an R2 object"
    );
    // Keep the data and ETag but substitute metadata. A body-only verification
    // would miss this change to the binding response.
    use celld_ltx::object_store::PutOptions;
    store.put(&r2_target, "celld R2".into()).await.unwrap();
    denied(cmd("verify"), "destination R2 metadata mismatch").await;
    store
        .put_opts(
            &r2_target,
            "celld R2".into(),
            PutOptions {
                attributes: r2_attributes,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let blobs = store
        .list(Some(&format!("{APP}/v1/services/kv/blobs").into()))
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert_eq!(
        blobs.len(),
        3,
        "identical values for different rows cannot share workerd blobs"
    );
    let blob = &blobs[0].location;
    let old_blob = store.get(blob).await.unwrap().bytes().await.unwrap();
    store
        .put(blob, vec![0; old_blob.len()].into())
        .await
        .unwrap();
    denied(cmd("verify"), "destination KV blob checksum mismatch").await;
    store.put(blob, old_blob.into()).await.unwrap();
    assert_eq!(
        expected,
        store
            .list(Some(&do_prefix))
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
    );

    let original_meta = store.head(&snapshot).await.unwrap();
    // Return this disposable fixture to the pre-stub boundary to exercise
    // interrupted data writes without permitting repairs after publication.
    store
        .put(&registry, original_registry.into())
        .await
        .unwrap();
    // Interrupt a real owner PUT while the fixture's snapshot still exists.
    store.delete(&owner).await.unwrap();
    let relay_key = format!("{bucket}/{owner}");
    let fault = Relay::start(relay_key.clone(), Fault::Refuse).await;
    let via_relay = copy_via_relay;
    denied(via_relay(), "owner create was not confirmed").await;
    fault.assert_intercepted();
    drop(fault);
    assert_eq!(store.head(&snapshot).await.unwrap(), original_meta);
    denied(cmd("verify"), "is missing").await;
    sleep(Duration::from_secs(4)).await;
    let fault = Relay::start(relay_key.clone(), Fault::CompetingOwner).await;
    tokio::join!(
        denied(via_relay(), "destination ownership mismatch"),
        async {
            fault.wait_until_paused().await;
            assert!(store.get(&owner).await.is_err());
            assert_eq!(store.head(&snapshot).await.unwrap(), original_meta);
            use celld_ltx::object_store::{PutMode, PutOptions};
            store
                .put_opts(
                    &owner,
                    rival.into(),
                    PutOptions {
                        mode: PutMode::Create,
                        ..PutOptions::default()
                    },
                )
                .await
                .unwrap();
            fault.resume();
        }
    );
    fault.assert_intercepted();
    drop(fault);
    assert_eq!(
        store.get(&owner).await.unwrap().bytes().await.unwrap(),
        rival
    );
    assert_eq!(store.head(&snapshot).await.unwrap(), original_meta);
    store.delete(&owner).await.unwrap();
    sleep(Duration::from_secs(4)).await;
    let fault = Relay::start(relay_key, Fault::LoseResponse).await;
    succeeded(via_relay()).await;
    fault.assert_intercepted();
    drop(fault);
    assert_eq!(store.head(&snapshot).await.unwrap(), original_meta);

    store
        .put(&snapshot, "invalid snapshot".into())
        .await
        .unwrap();
    denied(cmd("verify"), "snapshot checksum or format mismatch").await;
    denied(cmd("import"), "snapshot checksum or format mismatch").await;
    assert_eq!(
        store.get(&snapshot).await.unwrap().bytes().await.unwrap(),
        "invalid snapshot"
    );
    store.put(&snapshot, stored.into()).await.unwrap();
    succeeded(cmd("verify")).await;
    sleep(Duration::from_secs(4)).await;

    workerd_readback(root, bucket, unique, store).await;
}

const D1_READ: &str = r#"
async function readD1(db) {
  return [
    await db.prepare('SELECT child.rowid, parent.label, hex(child.payload) AS payload FROM child JOIN parent ON parent.id = child.parent_id').first(),
    await db.prepare("SELECT name FROM sqlite_schema WHERE name = 'child_parent'").first(),
    await db.prepare('SELECT "table" FROM pragma_foreign_key_list(\'child\')').first(),
    (await db.prepare('SELECT id, name, applied_at FROM fixture_ledger ORDER BY id').all()).results,
    await db.prepare("SELECT seq FROM sqlite_sequence WHERE name='parent'").first(),
  ];
}
"#;

async fn workerd_readback(
    root: &Path,
    bucket: &str,
    unique: &str,
    store: &dyn celld_ltx::object_store::ObjectStore,
) {
    use futures::TryStreamExt as _;
    let workerd =
        std::env::var_os("ORGANISM_MIGRATE_TEST_WORKERD").unwrap_or_else(|| "workerd".into());
    let version = output(command(&workerd).arg("--version")).await;
    assert!(
        version.status.success() && version.stdout == b"workerd 2026-11-17\n",
        "fixture requires workerd 1.20261117.1: {version:?}"
    );
    let disk = root.join("workerd-disk");
    fs::create_dir(&disk).unwrap();
    fs::write(
        root.join("read.js"),
        r#"
export class Fixture {
  constructor(ctx) { this.ctx = ctx; }
  async fetch() {
    const row = this.ctx.storage.sql.exec('SELECT value FROM records WHERE rowid = 42').one();
    const value = await this.ctx.storage.get('counter');
    const alarms = await this.ctx.storage.get('alarms') ?? 0;
    const matches = this.ctx.storage.sql.exec("SELECT content FROM item_search WHERE item_search MATCH 'bookmark'").toArray().map(r => r.content);
    return Response.json({ row: row.value, count: value.count, bytes: Array.from(value.bytes), alarms, matches });
  }
  async alarm() {
    const n = await this.ctx.storage.get('alarms') ?? 0;
    await this.ctx.storage.put('alarms', n + 1);
    fired.push({name: this.ctx.id.name, at: Date.now()});
  }
}
const fired = [];
const received = [];
export default { queue(batch) {
  for (const message of batch.messages) {
    const {id, timestamp, attempts, body} = message;
    const binary = body instanceof Uint8Array;
    received.push({queue: batch.queue, id, timestamp: +timestamp, attempts, bodyType: body.constructor.name, body: binary ? [...body] : body, delivered: Date.now()});
  }
}, fetch(req, env) {
  const path = new URL(req.url).pathname;
  if (path.startsWith('/flow/')) return targetFlow(path, env);
  const actor = path.slice(1);
  if (actor === 'messages') return Response.json(received);
  if (actor === 'fired') return Response.json(fired);
  if (actor === 'd1') return readD1(env.DB).then(v => Response.json(v));
  if (actor === 'r2') return (async () => {
    const o = await env.R2.get('nested/mañana%~');
    const {key, version, etag, uploaded, httpMetadata, customMetadata, storageClass} = o;
    return Response.json({key, version, etag, uploaded, httpMetadata, customMetadata, storageClass, md5: o.checksums.toJSON().md5, body: await o.text()});
  })();
  if (actor === 'r2mp') return multipartReadback(env);
  if (actor === 'kv') return (async () => {
    const {value, metadata} = await env.KV.getWithMetadata('small');
    const {keys} = await env.KV.list({prefix:'small'});
    const large = [];
    for (const key of ['inline-to-blob', 'external', 'external-twin']) {
      const data = new Uint8Array(await env.KV.get(key, 'arrayBuffer'));
      large.push([data.length, data[0], data.every(v => v === data[0])]);
    }
    return Response.json({value, metadata, keys, large});
  })();
  const id = actor ? env.OBJECT.idFromString(actor) : env.OBJECT.idFromName('fixture');
  return env.OBJECT.get(id).fetch(req);
} };
"#.to_owned() + D1_READ + MULTIPART_READ + workflow::CLASS + workflow::SOURCE + workflow::TARGET,
    )
    .unwrap();
    fs::create_dir(root.join("workerd-queues")).unwrap();
    fs::write(
        root.join("queues.js"),
        include_str!("fixtures/workerd/queues.js"),
    )
    .unwrap();
    fs::create_dir(root.join("workerd-workflows")).unwrap();
    fs::write(
        root.join("workflows.js"),
        include_str!("fixtures/workerd/workflows.js"),
    )
    .unwrap();
    fs::create_dir(root.join("workerd-d1")).unwrap();
    fs::write(root.join("d1.js"), include_str!("fixtures/workerd/d1.js")).unwrap();
    fs::create_dir(root.join("workerd-kv")).unwrap();
    fs::write(root.join("kv.js"), include_str!("fixtures/workerd/kv.js")).unwrap();
    fs::write(
        root.join("r2.js"),
        include_str!("../../../src/workerd/config/r2.js"),
    )
    .unwrap();
    // The proxy reads credentials from this file on each request, as the
    // daemon's generated Config does.
    fs::create_dir(root.join("workerd-r2-credentials")).unwrap();
    fs::write(
        root.join("workerd-r2-credentials/aws-credentials"),
        format!("AWS_ACCESS_KEY_ID={ACCESS}\nAWS_SECRET_ACCESS_KEY={SECRET}\n"),
    )
    .unwrap();
    let flow_binding = r#"(name = "workflows", entrypoint = "WorkflowBinding", props = (json = "{\"workflow\":\"fixture-flow\"}"))"#;
    fs::write(root.join("workerd.capnp"), format!(r#"
using Workerd = import "/workerd/workerd.capnp";
const config :Workerd.Config = (
  services = [
    (name = "main", worker = (
      modules = [(name = "read.js", esModule = embed "read.js")],
      compatibilityDate = "2026-09-01",
      workflowsEngine = (actorClass = (name = "workflows", entrypoint = "Engine"), workflows = [
        (className = "Flow", name = "fixture-flow", bindingService = {flow_binding})]),
      bindings = [(name = "OBJECT", durableObjectNamespace = "Fixture"),
        (name = "FLOW", wrapped = (moduleName = "cloudflare-internal:workflows-api", innerBindings = [(name = "fetcher", service = {flow_binding})])),
        (name = "DB", wrapped = (moduleName = "cloudflare-internal:d1-api", innerBindings = [
          (name = "fetcher", service = (name = "d1", props = (json = "{{\"database\":\"42b388b0-b68a-4d63-a885-d32437dd4494\"}}")))
        ])),
        (name = "KV", kvNamespace = (name = "kv", props = (json = "{{\"namespace\":\"fixture-kv\"}}"))),
        (name = "R2", r2Bucket = (name = "r2", props = (json = "{{\"bucket_name\":\"fixture-r2\"}}")))],
      durableObjectNamespaces = [(className = "Fixture", uniqueKey = "cells:v1:17:{APP}:Fixture", enableSql = true)],
      durableObjectStorage = (localDisk = "disk")
    )),
    (name = "disk", disk = (path = "workerd-disk", writable = true)),
    (name = "workflows", worker = (
      modules = [(name = "workflows.js", esModule = embed "workflows.js")], compatibilityDate = "2026-11-17",
      compatibilityFlags = ["service_binding_extra_handlers"],
      bindings = [(name = "workflow:fixture-flow", durableObjectNamespace = (className = "miniflare-workflows-fixture-flow", serviceName = "main"))],
      durableObjectStorage = (localDisk = "workflow-disk")
    )),
    (name = "workflow-disk", disk = (path = "workerd-workflows", writable = true)),
    (name = "d1", worker = (
      modules = [(name = "d1.js", esModule = embed "d1.js")], compatibilityDate = "2026-11-17",
      bindings = [(name = "DATABASE", durableObjectNamespace = "D1Database")],
      durableObjectNamespaces = [(className = "D1Database", uniqueKey = "organism:d1", enableSql = true)],
      durableObjectStorage = (localDisk = "d1-disk")
    )),
    (name = "d1-disk", disk = (path = "workerd-d1", writable = true)),
    (name = "queues", worker = (
      modules = [(name = "queues.js", esModule = embed "queues.js")], compatibilityDate = "2026-11-17",
      compatibilityFlags = ["service_binding_extra_handlers"],
      bindings = [(name = "SHARD", durableObjectNamespace = "QueueShard"), (name = "worker", service = "main"),
        (name = "CONSUMERS", json = "{{\"fixture-queue\":{{\"consumer\":\"worker\",\"maxConcurrency\":1,\"maxBatchSize\":10,\"maxBatchTimeout\":1}}}}"),
        (name = "CLUSTERED", json = "true")],
      durableObjectNamespaces = [(className = "QueueShard", uniqueKey = "organism:queues", enableSql = true)],
      durableObjectStorage = (localDisk = "queue-disk")
    )),
    (name = "queue-disk", disk = (path = "workerd-queues", writable = true)),
    (name = "kv", worker = (
      modules = [(name = "kv.js", esModule = embed "kv.js")],
      compatibilityDate = "2026-09-01",
      bindings = [(name = "SHARD", durableObjectNamespace = "KVNamespace"),
        (name = "BLOBS", service = "blobs"), (name = "CLUSTERED", json = "true")],
      durableObjectNamespaces = [(className = "KVNamespace", uniqueKey = "organism:kv", enableSql = true)],
      durableObjectStorage = (localDisk = "kv-disk")
    )),
    (name = "kv-disk", disk = (path = "workerd-kv", writable = true)),
    (name = "blobs", bucket = (path = "kv/blobs")),
    (name = "r2", worker = (
      modules = [(name = "r2.js", esModule = embed "r2.js")], compatibilityDate = "2026-11-17",
      globalOutbound = "s3",
      bindings = [(name = "ORIGIN", text = "{ENDPOINT}"), (name = "APP", text = "{APP}"),
        (name = "REGION", text = "us-east-1"), (name = "BUCKET", text = "{bucket}"),
        (name = "CREDENTIALS", service = "r2-credentials")]
    )),
    (name = "r2-credentials", disk = (path = "workerd-r2-credentials", writable = false)),
    (name = "s3", external = (address = "127.0.0.1:31660", http = ()))
  ],
  sockets = [(name = "http", address = "127.0.0.1:30564", http = (), service = "main")],
  cluster = (
    bucket = "s3://{bucket}/{APP}",
    bucketOptions = ["aws_endpoint={ENDPOINT}", "aws_region=us-east-1"],
    address = "127.0.0.1:30565",
    key = "migration-fixture-local-cluster-key-not-a-secret"
  ),
);
"#)).unwrap();
    let mut process = command(workerd)
        .current_dir(root)
        .args(["serve", "--verbose", "--experimental", "workerd.capnp"])
        .stdout(Stdio::null())
        .stderr(File::create(root.join("workerd.log")).unwrap())
        .spawn()
        .unwrap();
    let ready = timeout(Duration::from_secs(20), async {
        loop {
            if process.try_wait().unwrap().is_some() {
                break false;
            }
            if tokio::net::TcpStream::connect(("127.0.0.1", 30564))
                .await
                .is_ok()
            {
                break true;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    assert!(
        matches!(ready, Ok(true)),
        "workerd did not start: {}",
        fs::read_to_string(root.join("workerd.log")).unwrap()
    );
    // The observation routes do not open a DO or call the Queue service.
    let fired_url = "http://127.0.0.1:30564/fired";
    let at: i64 =
        serde_json::from_slice(&fs::read(root.join("legacy-alarm.json")).unwrap()).unwrap();
    let fired = timeout(Duration::from_secs(60), async {
        loop {
            let response = curl(fired_url).await;
            assert!(
                response.status.success(),
                "workerd DO observation: {response:?}"
            );
            if response.stdout != b"[]" {
                break serde_json::from_slice::<Vec<Value>>(&response.stdout).unwrap();
            }
            sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "cold DO alarm did not fire: {}",
            fs::read_to_string(root.join("workerd.log")).unwrap()
        )
    });
    assert_eq!(fired.len(), 1);
    assert_eq!(fired[0]["name"], "fixture");
    assert!(fired[0]["at"].as_i64().unwrap() >= at);
    for actor in ["", unique] {
        let response = curl(&format!("http://127.0.0.1:30564/{actor}")).await;
        assert!(
            response.status.success(),
            "{actor}: {response:?}: {} (destination: {:?})",
            fs::read_to_string(root.join("workerd.log")).unwrap(),
            store
                .list(None)
                .map_ok(|meta| meta.location)
                .try_filter(|key| std::future::ready(
                    key.as_ref().contains("/do/") || key.as_ref().contains("nodes/")
                ))
                .try_collect::<Vec<_>>()
                .await
                .unwrap()
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&response.stdout).unwrap(),
            json!({"row":"fixture row", "count":42, "bytes":[1,2,3], "alarms":u8::from(actor.is_empty()), "matches":["fixture bookmark searchable"]})
        );
    }
    workflow::check_target(root).await;
    let messages = "http://127.0.0.1:30564/messages";
    let legacy: Vec<Value> =
        serde_json::from_slice(&fs::read(root.join("legacy-queue.json")).unwrap()).unwrap();
    let delivered = timeout(Duration::from_secs(115), async {
        loop {
            let response = curl(messages).await;
            assert!(
                response.status.success(),
                "workerd Queue consumer: {response:?}"
            );
            let rows: Vec<Value> = serde_json::from_slice(&response.stdout).unwrap();
            if rows.len() >= legacy.len() {
                break rows;
            }
            sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "Queue did not deliver: {}",
            fs::read_to_string(root.join("workerd.log")).unwrap()
        )
    });
    assert_eq!(delivered.len(), legacy.len());
    for ((target, source), (body, body_type)) in delivered.iter().zip(&legacy).zip([
        (json!({"answer":42}), "Object"),
        (json!([0, 128, 255]), "Uint8Array"),
        (json!(vec![246; 130]), "Uint8Array"),
        (json!("ready 🌍"), "String"),
        (json!("delayed 🌍"), "String"),
    ]) {
        assert_eq!(target["queue"], "fixture-queue");
        assert_eq!(target["id"], source["id"]);
        assert_eq!(target["timestamp"], source["enqueuedAt"]);
        assert_eq!(target["attempts"], 1);
        assert_eq!(target["bodyType"], body_type);
        assert_eq!(target["body"], body);
        assert!(target["delivered"].as_i64().unwrap() >= source["visibleAt"].as_i64().unwrap());
    }
    assert!(delivered[3]["delivered"].as_i64().unwrap() < legacy[4]["visibleAt"].as_i64().unwrap());
    assert_eq!(
        serde_json::from_slice::<Vec<Value>>(&curl(fired_url).await.stdout).unwrap(),
        fired
    );
    assert!(
        store
            .list(Some(&format!("{APP}/v1/alarms/organism-migrate").into()))
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .is_empty()
    );
    println!(
        "cold stock workerd adopted DO once (scheduled {at}, observed {}) and pumped {} Queue messages without a producer",
        fired[0]["at"],
        delivered.len()
    );
    let d1 = curl("http://127.0.0.1:30564/d1").await;
    assert!(
        d1.status.success(),
        "workerd D1: {d1:?}: {}",
        fs::read_to_string(root.join("workerd.log")).unwrap()
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&d1.stdout).unwrap(),
        serde_json::from_slice::<Value>(&fs::read(root.join("legacy-d1.json")).unwrap()).unwrap()
    );
    let response = curl("http://127.0.0.1:30564/kv").await;
    assert!(
        response.status.success(),
        "workerd KV: {response:?}: {}",
        fs::read_to_string(root.join("workerd.log")).unwrap()
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&response.stdout).unwrap(),
        json!({
            "value":"celld KV", "metadata":{"World":"🌍"},
            "keys":[{"name":"small", "metadata":{"World":"🌍"}, "expiration":fs::read_to_string(root.join("kv-expiration")).unwrap().parse::<u64>().unwrap()}],
            "large":[[65537,97,true], [1048577,123,true], [1048577,123,true]]
        })
    );
    let response = curl("http://127.0.0.1:30564/r2").await;
    assert!(
        response.status.success(),
        "workerd R2: {response:?}: {}",
        fs::read_to_string(root.join("workerd.log")).unwrap()
    );
    let source: Value =
        serde_json::from_slice(&fs::read(root.join("legacy-r2.json")).unwrap()).unwrap();
    let migrated: Value = serde_json::from_slice(&response.stdout).unwrap();
    assert_eq!(source["body"], "celld R2");
    assert_eq!(source["md5"], "71630f6b7f61462df76ed5fb8213782e");
    assert_eq!(source["storageClass"], "Standard");
    assert_eq!(source["customMetadata"], json!({"MixedCase":"🌍"}));
    assert_eq!(source, migrated);
    let response = curl("http://127.0.0.1:30564/r2mp").await;
    assert!(
        response.status.success(),
        "workerd multipart R2: {response:?}: {}",
        fs::read_to_string(root.join("workerd.log")).unwrap()
    );
    let source: Value =
        serde_json::from_slice(&fs::read(root.join("legacy-r2mp.json")).unwrap()).unwrap();
    let migrated: Value = serde_json::from_slice(&response.stdout).unwrap();
    let mut body = vec![0x61u8; 5 * 1024 * 1024];
    body.extend(vec![0x62u8; 5 * 1024 * 1024 + 7]);
    let sha = format!("{:x}", Sha256::digest(&body));
    assert_eq!(source["size"], body.len());
    assert_eq!(source["sha256"], sha);
    assert_eq!(source["range"], "aaaabbbb");
    assert!(
        source["etag"].as_str().unwrap().ends_with("-2"),
        "celld serves a multipart ETag: {source}"
    );
    assert_eq!(migrated["sha256"], sha, "full GET digest");
    assert_eq!(migrated["size"], body.len());
    assert_eq!(migrated["range"], "aaaabbbb", "range GET");
    assert_eq!(migrated["customMetadata"], source["customMetadata"]);
    assert_eq!(migrated["httpMetadata"], source["httpMetadata"]);
    // The destination is one PUT: its ETag is the body MD5 and the original
    // multipart ETag is kept as the version.
    assert_eq!(migrated["version"], source["version"]);
    assert_eq!(
        migrated["etag"],
        format!("{:x}", md5::Md5::digest(&body)),
        "single-part ETag"
    );
    assert_eq!(migrated["headEtag"], migrated["etag"]);
    assert_eq!(migrated["headSize"], body.len());
    process.kill().await.unwrap();
}
