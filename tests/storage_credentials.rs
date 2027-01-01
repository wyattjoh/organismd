//! `storageCredentials`: in `prefix` mode each App's Instances hold SeaweedFS
//! credentials confined to its own Prefix, proved before they're used,
//! kept across restarts and revoked with the App; `shared` keeps
//! organismd's own, and a switch from it moves every App onto its own.

mod harness;

use std::path::{Path, PathBuf};
use std::time::Duration;

use age::secrecy::ExposeSecret as _;
use harness::{
    Daemon, DaemonConfig, FakeCloudflare, Harness, KeyAccess, Proxy, TestBucket, counter, greeter,
    process_environ, try_http_get, wait_until,
};
use serde_json::{Value, json};

fn prefix_mode() -> Option<Value> {
    Some(json!({ "mode": "prefix", "backend": "seaweedfs" }))
}

/// A secrets identity, which `prefix` mode encrypts issued credentials to.
fn identity() -> String {
    age::x25519::Identity::generate()
        .to_string()
        .expose_secret()
        .to_string()
}

const INSTANCE_TIMEOUT: Duration = Duration::from_secs(60);

/// An App has an Instance only after its first Commit: this waits until
/// that Instance runs and returns its pid.
fn running_instance(daemon: &Daemon, app: &str) -> u32 {
    wait_until(
        &format!("App {app}'s Instance to run"),
        INSTANCE_TIMEOUT,
        || {
            let (status, view) = daemon.request("GET", &format!("/apps/{app}"), None);
            assert_eq!(status, 200, "{view}");
            let instance = &view["instances"][0];
            (instance["running"] == true).then(|| instance["pid"].as_u64().unwrap() as u32)
        },
    )
}

/// The bucket credentials the App's workerd Instance runs with, and the
/// whole environment it was started with. The Instance reads them from the
/// credentials file its `AWS_CREDENTIALS_FILE` names, never from its own
/// environment.
fn instance_key(daemon: &Daemon, app: &str) -> (String, String, Vec<String>) {
    let environ =
        process_environ(running_instance(daemon, app)).expect("read the Instance's environment");
    let path = environ
        .iter()
        .find_map(|entry| entry.strip_prefix("AWS_CREDENTIALS_FILE="))
        .expect("the Instance's environment names its credentials file");
    let file = std::fs::read_to_string(path).expect("read the Instance's credentials file");
    let read = |name: &str| {
        let prefix = format!("{name}=");
        file.lines()
            .find_map(|line| line.strip_prefix(&prefix))
            .unwrap_or_else(|| panic!("the credentials file has no {name}"))
            .to_string()
    };
    let (access, secret) = (read("AWS_ACCESS_KEY_ID"), read("AWS_SECRET_ACCESS_KEY"));
    (access, secret, environ)
}

fn daemon(harness: &Harness, bucket: &TestBucket, storage: Option<Value>) -> Daemon {
    harness.daemon_with(
        bucket,
        DaemonConfig {
            storage_credentials: storage,
            secrets_identity: Some(identity()),
            ..DaemonConfig::default()
        },
    )
}

/// A daemon in `prefix` mode that reaches the store through `proxy`.
fn proxied_prefix(harness: &Harness, bucket: &TestBucket, proxy: &Proxy) -> Daemon {
    harness.daemon_with(
        bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            storage_credentials: prefix_mode(),
            secrets_identity: Some(identity()),
            ..DaemonConfig::default()
        },
    )
}

#[test]
fn each_apps_node_holds_a_key_that_reaches_only_its_own_prefix() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = daemon(&harness, &bucket, prefix_mode());
    daemon.create_app("shop");
    daemon.create_app("shop-2");
    daemon.commit_artifact("shop", greeter("hello"));
    daemon.commit_artifact("shop-2", greeter("howdy"));
    assert_eq!(daemon.app_get("shop", "/"), (200, "hello".into()));
    assert_eq!(daemon.app_get("shop-2", "/"), (200, "howdy".into()));
    bucket.put("shop/seed", "mine");
    bucket.put("shop-2/seed", "theirs");

    let (access, secret, environ) = instance_key(&daemon, "shop");
    let (other, other_secret, other_environ) = instance_key(&daemon, "shop-2");
    assert_ne!(access, other);
    for entry in environ.iter().chain(&other_environ) {
        assert!(
            !entry.contains(&harness.store.access_key)
                && !entry.contains(&harness.store.secret_key),
            "an Instance holds organismd's own credentials: {entry}"
        );
    }

    let allows = |what, key: &str| bucket.allows(&access, &secret, what, key);
    // Its own Prefix: what is there, and anything new.
    assert!(allows(KeyAccess::Read, "shop/seed"));
    assert!(allows(KeyAccess::Write, "shop/written-by-its-key"));
    assert!(allows(KeyAccess::List, "shop"));
    // Another App's Prefix and organismd's own state.
    for (what, key) in [
        (KeyAccess::Read, "shop-2/seed"),
        (KeyAccess::Write, "shop-2/seed"),
        (KeyAccess::Delete, "shop-2/seed"),
        (KeyAccess::List, "shop-2"),
        (KeyAccess::Read, "_organism/lease.json"),
        (KeyAccess::Write, "_organism/lease.json"),
        (KeyAccess::List, "_organism"),
    ] {
        assert!(!allows(what, key), "App shop's key may {what:?} {key}");
    }
    assert!(bucket.get("shop-2/seed").is_some());

    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{body}\n{}", daemon.logs());
    assert!(!bucket.allows(&access, &secret, KeyAccess::Write, "shop/after-delete"));
    assert!(bucket.allows(&other, &other_secret, KeyAccess::Write, "shop-2/still-here"));
    assert_eq!(daemon.app_get("shop-2", "/"), (200, "howdy".into()));
}

#[test]
fn a_deleted_apps_key_is_revoked_once_the_store_answers_again() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = proxied_prefix(&harness, &bucket, &proxy);
    daemon.create_app("shop");
    daemon.commit_artifact("shop", greeter("hello"));
    let (access, secret, _) = instance_key(&daemon, "shop");
    assert_eq!(bucket.keys("_organism/secrets/shop").len(), 1);
    bucket.put("shop/seed", "data");

    // SeaweedFS's admin API can't remove the App's user: the delete fails with
    // the Prefix still there, and its cleanup retries.
    proxy.refuse_matching(Some("Action=ListAccessKeys"));
    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 500, "{body}\n{}", daemon.logs());
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|error| error.contains("revoke App shop's storage credentials")),
        "{body}"
    );
    assert!(
        !bucket.keys("shop").is_empty(),
        "the Prefix is kept until the key is revoked"
    );
    let (_, view) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(view["storageCredentials"]["state"], "revoking", "{view}");
    assert!(
        view["storageCredentials"]["error"]
            .as_str()
            .is_some_and(|error| error.contains("revoke App shop's storage credentials")),
        "{view}"
    );
    assert!(bucket.allows(&access, &secret, KeyAccess::Write, "shop/still-here"));

    // The key is revoked, but the Prefix can't be emptied: that retries too.
    proxy.refuse_matching(Some("?delete"));
    wait_until(
        "the key to be revoked and the Prefix delete to fail",
        Duration::from_secs(60),
        || {
            let error = view_of(&daemon, "shop")["cleanupError"].to_string();
            error.contains("delete Prefix shop").then_some(())
        },
    );
    assert!(!bucket.allows(&access, &secret, KeyAccess::Write, "shop/revoked"));
    assert!(!bucket.keys("shop").is_empty());

    proxy.refuse_matching(None);
    wait_until("the delete's retry", Duration::from_secs(60), || {
        let (status, _) = daemon.request("GET", "/apps/shop", None);
        (status == 404).then_some(())
    });
    assert_eq!(bucket.keys("shop"), Vec::<String>::new());
    assert!(!bucket.allows(&access, &secret, KeyAccess::Write, "shop/after-delete"));
    assert_eq!(
        bucket.keys("_organism/secrets/shop"),
        Vec::<String>::new(),
        "no stored key remains"
    );
}

#[test]
fn nothing_a_deleted_apps_key_writes_during_the_delete_outlives_it() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = proxied_prefix(&harness, &bucket, &proxy);
    daemon.create_app("shop");
    daemon.commit_artifact("shop", greeter("hello"));
    let (access, secret, _) = instance_key(&daemon, "shop");

    // The revocation is held on its way to the store, so the key is still live
    // for as long as the delete can leave it so.
    proxy.hold_matching("Action=ListAccessKeys");
    std::thread::scope(|scope| {
        let deleting = scope.spawn(|| daemon.request("DELETE", "/apps/shop", None));
        wait_until("the revocation", INSTANCE_TIMEOUT, || {
            proxy.holding().then_some(())
        });
        assert!(bucket.allows(&access, &secret, KeyAccess::Write, "shop/planted"));
        proxy.forward_held();
        let (status, body) = deleting.join().unwrap();
        assert_eq!(status, 204, "{body}\n{}", daemon.logs());
    });
    assert_eq!(bucket.keys("shop"), Vec::<String>::new());
}

#[test]
fn a_prefix_is_emptied_only_once_the_store_refuses_the_revoked_key() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = proxied_prefix(&harness, &bucket, &proxy);
    daemon.create_app("shop");
    daemon.commit_artifact("shop", greeter("hello"));
    let (access, secret, _) = instance_key(&daemon, "shop");

    // The store says the key is deleted, but goes on honouring it, as one
    // whose deletions take effect late does.
    let (key, user) = ("Action=DeleteAccessKey", "Action=DeleteUser");
    proxy.reply_to_matching_either(key, user, "<Deleted/>");
    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 500, "{body}\n{}", daemon.logs());
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|error| error.contains("still accepts App shop's revoked storage key")),
        "{body}"
    );
    assert!(
        !bucket.keys("shop").is_empty(),
        "the Prefix is kept while its key still works"
    );
    assert_eq!(
        view_of(&daemon, "shop")["storageCredentials"]["state"],
        "revoking"
    );
    assert!(bucket.allows(&access, &secret, KeyAccess::Write, "shop/planted"));

    // The next retry finds the key refused, and finishes.
    proxy.refuse_matching(None);
    wait_until("the delete's retry", Duration::from_secs(60), || {
        let (status, _) = daemon.request("GET", "/apps/shop", None);
        (status == 404).then_some(())
    });
    assert_eq!(bucket.keys("shop"), Vec::<String>::new());
    assert!(!bucket.allows(&access, &secret, KeyAccess::Write, "shop/planted"));
}

#[test]
fn a_prefix_is_emptied_only_once_the_store_refuses_a_key_rotated_off() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = proxied_prefix(&harness, &bucket, &proxy);
    daemon.create_app("shop");
    daemon.commit_artifact("shop", greeter("hello"));
    let (access, secret, _) = instance_key(&daemon, "shop");

    // Only the first key's deletion takes effect late, or its user's, which
    // it needs: the rotation still finishes.
    let first = format!("AccessKeyId={access}");
    proxy.reply_to_matching_either(&first, "Action=DeleteUser", "<Deleted/>");
    let rotate = "/apps/shop/storage-credentials/rotate";
    let (status, body) = daemon.request("POST", rotate, None);
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    let (current, current_secret, _) = instance_key(&daemon, "shop");
    assert_ne!(current, access);

    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 500, "{body}\n{}", daemon.logs());
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|error| error.contains("still accepts App shop's revoked storage key")),
        "{body}"
    );
    assert!(!bucket.allows(&current, &current_secret, KeyAccess::Write, "shop/planted"));
    assert!(bucket.allows(&access, &secret, KeyAccess::Write, "shop/planted"));

    proxy.refuse_matching(None);
    wait_until("the delete's retry", Duration::from_secs(60), || {
        let (status, _) = daemon.request("GET", "/apps/shop", None);
        (status == 404).then_some(())
    });
    assert_eq!(bucket.keys("shop"), Vec::<String>::new());
}

/// A Worker that writes a Durable Object (`/do?name=`) and an R2 object
/// (`/r2?k=`), so each write goes through the credentials its Instance holds:
/// the first through workerd's cluster storage, the second through the R2
/// proxy.
fn writer() -> Value {
    json!({
        "module": {
            "name": "worker.js",
            "content": r#"
export class Counter {
  constructor(state) { this.state = state; }
  async fetch() {
    const n = ((await this.state.storage.get("n")) ?? 0) + 1;
    await this.state.storage.put("n", n);
    return new Response(String(n));
  }
}
export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    if (url.pathname === "/r2") {
      await env.PHOTOS.put(url.searchParams.get("k"), "v");
      return new Response("ok");
    }
    const name = url.searchParams.get("name");
    return env.COUNTER.get(env.COUNTER.idFromName(name)).fetch(request);
  },
};
"#,
        },
        "config": {
            "compatibility_date": "2026-11-17",
            "durable_objects": { "bindings": [{ "name": "COUNTER", "class_name": "Counter" }] },
            "migrations": [{ "tag": "v1", "new_sqlite_classes": ["Counter"] }],
            "r2_buckets": [{ "binding": "PHOTOS", "bucket_name": "photos" }],
        },
    })
}

fn instance_generation(daemon: &Daemon, app: &str) -> Value {
    view_of(daemon, app)["instances"][0]["generation"].clone()
}

#[test]
fn a_rotation_replaces_a_running_instances_key_in_place_under_load() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = daemon(&harness, &bucket, prefix_mode());
    daemon.create_app("shop");
    daemon.commit_artifact("shop", writer());
    let pid = running_instance(&daemon, "shop");
    let generation = instance_generation(&daemon, "shop");
    let (access, secret, _) = instance_key(&daemon, "shop");
    assert_eq!(wait_to_serve(&daemon, "shop", "/do?name=a"), "1");
    assert_eq!(wait_to_serve(&daemon, "shop", "/r2?k=before"), "ok");

    // DO and R2 writes keep landing, one after the other, across the swap.
    let address = daemon.app_address("shop");
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let load = {
        let (address, stop) = (address.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut failures = Vec::new();
            let mut count = 0usize;
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                for path in ["/do?name=a".to_string(), format!("/r2?k=load-{count}")] {
                    match try_http_get(&address, &address, &path, Some(Duration::from_secs(10))) {
                        Ok(response) if response.status == 200 => {}
                        other => failures.push(format!("{path}: {:?}", other.map(|r| r.status))),
                    }
                }
                count += 1;
            }
            (count, failures)
        })
    };
    std::thread::sleep(Duration::from_millis(500));
    let (status, body) = daemon.request("POST", "/apps/shop/storage-credentials/rotate", None);
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    std::thread::sleep(Duration::from_millis(1500));
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    let (count, failures) = load.join().unwrap();
    assert!(count > 0);
    assert!(
        failures.is_empty(),
        "writes failed across the swap: {failures:?}"
    );

    // Same Instance: no Roll, no restart.
    assert_eq!(running_instance(&daemon, "shop"), pid);
    assert_eq!(instance_generation(&daemon, "shop"), generation);
    let (new_access, new_secret, _) = instance_key(&daemon, "shop");
    assert_ne!(new_access, access);
    assert!(bucket.allows(
        &new_access,
        &new_secret,
        KeyAccess::Write,
        "shop/after-rotation"
    ));
    assert!(!bucket.allows(&access, &secret, KeyAccess::Write, "shop/old-key"));
    // The old key is gone, and the Instance still writes with the new one.
    assert_eq!(daemon.app_get("shop", "/do?name=a").0, 200);
    assert_eq!(daemon.app_get("shop", "/r2?k=after"), (200, "ok".into()));
    assert!(!bucket.keys("shop/").is_empty());
    assert_eq!(
        view_of(&daemon, "shop")["storageCredentials"],
        json!({ "state": "issued" })
    );
}

/// The environment variable `key` of the App's running Instance.
fn instance_env(daemon: &Daemon, app: &str, key: &str) -> String {
    process_environ(running_instance(daemon, app))
        .expect("read the Instance's environment")
        .iter()
        .find_map(|entry| entry.strip_prefix(&format!("{key}=")).map(str::to_string))
        .unwrap_or_else(|| panic!("the Instance's environment has no {key}"))
}

/// A directory outside every Instance's data directory, holding what
/// organismd writes for an Instance, so a write through a symlink shows.
struct Outside(tempfile::TempDir);

impl Outside {
    fn new() -> Self {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("aws-credentials"), "another App's").unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        Self(dir)
    }

    /// Replaces each of `names` in `data_dir` with a symlink to this
    /// directory, as the Instance could.
    fn plant(&self, data_dir: &Path, names: &[&str]) {
        for name in names {
            let link = data_dir.join(name);
            let _ = std::fs::remove_dir_all(&link);
            std::os::unix::fs::symlink(self.0.path(), &link).unwrap();
        }
    }

    fn assert_untouched(&self, when: &str) {
        use std::os::unix::fs::PermissionsExt as _;

        let entries: Vec<_> = std::fs::read_dir(self.0.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries, ["aws-credentials"], "{when}");
        assert_eq!(
            std::fs::read_to_string(self.0.path().join("aws-credentials")).unwrap(),
            "another App's",
            "{when}"
        );
        let mode = std::fs::metadata(self.0.path()).unwrap().permissions();
        assert_eq!(mode.mode() & 0o777, 0o755, "{when}");
    }
}

/// Every directory organismd makes in an Instance's data directory, and
/// where the credentials file once was.
const PLANTED: &[&str] = &[
    "credentials",
    "assets",
    "tmp",
    "durable-objects",
    "kv",
    "d1",
    "queues",
    "workflows",
    "cron",
];

#[test]
fn a_symlink_in_an_instances_data_directory_redirects_no_write_of_organismds() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let data = tempfile::TempDir::new().unwrap();
    let identity = identity();
    let config = || DaemonConfig {
        data_dir: Some(data.path().to_path_buf()),
        storage_credentials: prefix_mode(),
        secrets_identity: Some(identity.clone()),
        ..DaemonConfig::default()
    };
    let outside = Outside::new();
    let mut daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");
    daemon.commit_artifact("shop", writer());
    let data_dir = PathBuf::from(instance_env(&daemon, "shop", "HOME"));

    // A rotation, which still reaches the running Instance and its R2 proxy.
    let pid = running_instance(&daemon, "shop");
    let (old, _, _) = instance_key(&daemon, "shop");
    outside.plant(&data_dir, &["credentials"]);
    let (status, body) = daemon.request("POST", "/apps/shop/storage-credentials/rotate", None);
    outside.assert_untouched("rotation");
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    assert_ne!(instance_key(&daemon, "shop").0, old);
    assert_eq!(running_instance(&daemon, "shop"), pid);
    assert_eq!(wait_to_serve(&daemon, "shop", "/r2?k=rotated"), "ok");
    let count =
        |daemon: &Daemon| -> u64 { wait_to_serve(daemon, "shop", "/do?name=a").parse().unwrap() };
    let rotated = count(&daemon);

    // A crash restart, which starts the same generation again.
    outside.plant(&data_dir, PLANTED);
    harness::signal(pid, libc::SIGKILL);
    wait_until("the Instance to restart", INSTANCE_TIMEOUT, || {
        let instance = view_of(&daemon, "shop")["instances"][0].clone();
        (instance["running"] == true && instance["pid"] != pid).then_some(())
    });
    outside.assert_untouched("crash restart");
    assert_eq!(
        instance_env(&daemon, "shop", "HOME"),
        data_dir.display().to_string()
    );
    // Its state comes back from the bucket. A request that timed out while
    // the killed Instance's ownership lapsed may have counted too.
    let restarted = count(&daemon);
    assert!(restarted > rotated, "{restarted} after {rotated}");

    // A Roll, onto a generation whose directory an earlier attempt left.
    let next = data_dir.with_file_name("1");
    std::fs::create_dir_all(&next).unwrap();
    outside.plant(&next, PLANTED);
    daemon.commit_artifact("shop", writer());
    outside.assert_untouched("Roll");
    assert_eq!(
        instance_env(&daemon, "shop", "HOME"),
        next.display().to_string()
    );

    // A daemon restart.
    daemon.stop();
    outside.plant(&next, PLANTED);
    let daemon = harness.daemon_with(&bucket, config());
    running_instance(&daemon, "shop");
    outside.assert_untouched("daemon restart");
    assert!(count(&daemon) > restarted);
    assert_eq!(wait_to_serve(&daemon, "shop", "/r2?k=restarted"), "ok");
}

#[test]
fn an_instances_credentials_file_is_outside_its_data_directory_and_goes_with_it() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = daemon(&harness, &bucket, prefix_mode());
    daemon.create_app("shop");
    daemon.commit_artifact("shop", greeter("hello"));
    let file =
        |daemon: &Daemon| PathBuf::from(instance_env(daemon, "shop", "AWS_CREDENTIALS_FILE"));
    let first = file(&daemon);
    assert!(first.is_file());
    assert!(
        !first.starts_with(instance_env(&daemon, "shop", "HOME")),
        "{}",
        first.display()
    );

    // A Roll retires the old generation's file with its data directory.
    daemon.commit_artifact("shop", greeter("howdy"));
    let second = file(&daemon);
    assert_ne!(first, second);
    assert!(second.is_file());
    wait_until(
        "the old credentials to be removed",
        INSTANCE_TIMEOUT,
        || (!first.parent().unwrap().exists()).then_some(()),
    );
    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{body}\n{}", daemon.logs());
    assert!(!second.exists());
}

/// workerd resolves paths against the Instance's data directory, not
/// organismd's working directory.
#[test]
fn an_instance_finds_its_credentials_under_a_relative_data_directory() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let current = tempfile::TempDir::new().unwrap();
    let identity = identity();
    let config = || DaemonConfig {
        current_dir: Some(current.path().to_path_buf()),
        data_dir: Some("data".into()),
        storage_credentials: prefix_mode(),
        secrets_identity: Some(identity.clone()),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");
    daemon.commit_artifact("shop", writer());
    let file = PathBuf::from(instance_env(&daemon, "shop", "AWS_CREDENTIALS_FILE"));
    let data = current.path().canonicalize().unwrap().join("data");
    assert!(file.starts_with(&data), "{}", file.display());
    assert_eq!(wait_to_serve(&daemon, "shop", "/do?name=a"), "1");
    assert_eq!(wait_to_serve(&daemon, "shop", "/r2?k=started"), "ok");

    let (status, body) = daemon.request("POST", "/apps/shop/storage-credentials/rotate", None);
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    assert_eq!(wait_to_serve(&daemon, "shop", "/r2?k=rotated"), "ok");

    daemon.stop();
    let daemon = harness.daemon_with(&bucket, config());
    let count: u64 = wait_to_serve(&daemon, "shop", "/do?name=a")
        .parse()
        .unwrap();
    assert!(count > 1, "{count}");
    assert_eq!(wait_to_serve(&daemon, "shop", "/r2?k=restarted"), "ok");
}

/// organismd once kept the credentials file in the Instance's data
/// directory; an App it left that way restarts and loses that copy.
#[test]
fn an_app_whose_credentials_file_is_in_its_data_directory_restarts() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let data = tempfile::TempDir::new().unwrap();
    let identity = identity();
    let config = || DaemonConfig {
        data_dir: Some(data.path().to_path_buf()),
        storage_credentials: prefix_mode(),
        secrets_identity: Some(identity.clone()),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");
    daemon.commit_artifact("shop", writer());
    assert_eq!(wait_to_serve(&daemon, "shop", "/do?name=a"), "1");
    let data_dir = PathBuf::from(instance_env(&daemon, "shop", "HOME"));
    let now = PathBuf::from(instance_env(&daemon, "shop", "AWS_CREDENTIALS_FILE"));
    let version = view_of(&daemon, "shop")["version"].clone();
    daemon.stop();

    let earlier = data_dir.join("credentials/aws-credentials");
    std::fs::create_dir_all(earlier.parent().unwrap()).unwrap();
    std::fs::rename(&now, &earlier).unwrap();
    std::fs::remove_dir_all(data.path().join("apps/shop/credentials")).unwrap();

    let daemon = harness.daemon_with(&bucket, config());
    let count: u64 = wait_to_serve(&daemon, "shop", "/do?name=a")
        .parse()
        .unwrap();
    assert!(count > 1, "{count}");
    assert_eq!(wait_to_serve(&daemon, "shop", "/r2?k=upgraded"), "ok");
    assert_eq!(view_of(&daemon, "shop")["version"], version);
    assert!(now.is_file());
    assert!(!earlier.exists());
}

#[test]
fn a_rotation_whose_old_key_cannot_be_revoked_finishes_when_the_daemon_restarts() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let data = tempfile::TempDir::new().unwrap();
    let identity = identity();
    let config = || DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        data_dir: Some(data.path().to_path_buf()),
        storage_credentials: prefix_mode(),
        secrets_identity: Some(identity.clone()),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");
    daemon.commit_artifact("shop", writer());
    let (access, secret, _) = instance_key(&daemon, "shop");

    // The new key is proved, stored and swapped in; the revoke of the old
    // one is refused, so the rotation stops half done.
    proxy.refuse_matching(Some("Action=DeleteAccessKey"));
    let (status, body) = daemon.request("POST", "/apps/shop/storage-credentials/rotate", None);
    assert_eq!(status, 500, "{body}\n{}", daemon.logs());
    assert!(bucket.allows(&access, &secret, KeyAccess::Write, "shop/old-still-works"));
    // The surviving old key shows in status, so an operator rotating over a
    // suspected leak sees it.
    let view = view_of(&daemon, "shop");
    assert_eq!(view["storageCredentials"]["state"], "error", "{view}");
    assert!(
        view["storageCredentials"]["error"]
            .as_str()
            .is_some_and(|error| error.contains("old storage credentials")),
        "{view}"
    );
    let (new_access, new_secret, _) = instance_key(&daemon, "shop");
    assert_ne!(new_access, access);
    assert!(
        bucket
            .keys("_organism/secrets/shop")
            .iter()
            .any(|key| key.ends_with("storage-rotation.age")),
        "the rotation is recorded until it settles"
    );
    // A clean stop leaves the same state a crash would: the record stays.
    daemon.stop();

    proxy.refuse_matching(None);
    let daemon = harness.daemon_with(&bucket, config());
    assert_eq!(wait_to_serve(&daemon, "shop", "/r2?k=restarted"), "ok");
    assert_eq!(instance_key(&daemon, "shop").0, new_access);
    assert_eq!(
        view_of(&daemon, "shop")["storageCredentials"],
        json!({ "state": "issued" })
    );
    assert!(!bucket.allows(&access, &secret, KeyAccess::Write, "shop/old-key"));
    assert!(bucket.allows(&new_access, &new_secret, KeyAccess::Write, "shop/new-key"));
    assert!(
        !bucket
            .keys("_organism/secrets/shop")
            .iter()
            .any(|key| key.ends_with("storage-rotation.age")),
        "the settled rotation is forgotten"
    );
}

/// The App's view, as `GET /apps/{name}` answers it.
fn view_of(daemon: &Daemon, app: &str) -> Value {
    let (status, view) = daemon.request("GET", &format!("/apps/{app}"), None);
    assert_eq!(status, 200, "{view}");
    view
}

#[test]
fn status_reports_the_mode_and_each_apps_credential_state_but_never_a_key() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = daemon(&harness, &bucket, prefix_mode());
    daemon.create_app("shop");
    daemon.commit_artifact("shop", greeter("hello"));
    let (access, secret, _) = instance_key(&daemon, "shop");

    let (status, body) = daemon.request("GET", "/status", None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["storageCredentials"],
        json!({ "mode": "prefix", "backend": "seaweedfs" })
    );
    assert_eq!(
        body["apps"][0]["storageCredentials"],
        json!({ "state": "issued" })
    );
    let view = view_of(&daemon, "shop");
    assert_eq!(view["storageCredentials"], json!({ "state": "issued" }));

    let printed = daemon.organismctl(&["status"]);
    let printed = String::from_utf8_lossy(&printed.stdout).into_owned();
    assert!(
        printed.contains("Storage credentials: prefix (seaweedfs)"),
        "{printed}"
    );
    let shown = daemon.organismctl(&["app", "show", "shop"]);
    let shown = String::from_utf8_lossy(&shown.stdout).into_owned();
    assert!(
        shown
            .lines()
            .any(|line| line.starts_with("STORAGE CREDENTIALS") && line.ends_with("issued")),
        "{shown}"
    );
    for text in [body.to_string(), view.to_string(), printed, shown] {
        for key in [&access, &secret, &harness.store.access_key] {
            assert!(!text.contains(key.as_str()), "{text}");
        }
    }
}

#[test]
fn shared_mode_has_no_key_to_rotate() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = daemon(&harness, &bucket, Some(json!({ "mode": "shared" })));
    daemon.create_app("shop");
    let (status, body) = daemon.request("POST", "/apps/shop/storage-credentials/rotate", None);
    assert_eq!(status, 409, "{body}");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|error| error.contains("shared")),
        "{body}"
    );
}

#[test]
fn a_commit_and_a_roll_run_on_the_apps_key() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = daemon(&harness, &bucket, prefix_mode());
    daemon.create_app("shop");
    daemon.commit_artifact("shop", greeter("hello"));
    let (access, secret, _) = instance_key(&daemon, "shop");

    let (status, body) = daemon.request(
        "PATCH",
        "/apps/shop",
        Some(json!({ "env": { "ROLLED": "yes" } })),
    );
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    let (rolled_access, rolled_secret, _) = instance_key(&daemon, "shop");
    assert_eq!((rolled_access, rolled_secret), (access, secret));
    assert_eq!(daemon.app_get("shop", "/"), (200, "hello".into()));

    daemon.commit_artifact("shop", greeter("hello again"));
    assert_eq!(daemon.app_get("shop", "/"), (200, "hello again".into()));
}

#[test]
fn a_restarted_daemon_reuses_the_stored_key() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let data = tempfile::TempDir::new().unwrap();
    let identity = identity();
    let config = || DaemonConfig {
        data_dir: Some(data.path().to_path_buf()),
        storage_credentials: prefix_mode(),
        secrets_identity: Some(identity.clone()),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");
    daemon.commit_artifact("shop", greeter("hello"));
    let (access, secret, _) = instance_key(&daemon, "shop");
    daemon.stop();

    let daemon = harness.daemon_with(&bucket, config());
    let (_, body) = wait_until("the restored App to serve", Duration::from_secs(60), || {
        Some(daemon.app_get("shop", "/")).filter(|(status, _)| *status == 200)
    });
    assert_eq!(body, "hello");
    // Not issued again: a new issue would replace the secret.
    let (restored_access, restored_secret, _) = instance_key(&daemon, "shop");
    assert_eq!((restored_access, restored_secret), (access, secret));
}

/// The App's Instance serves its restored Deployment.
fn wait_to_serve(daemon: &Daemon, app: &str, path: &str) -> String {
    let what = format!("App {app} to serve");
    wait_until(&what, INSTANCE_TIMEOUT, || {
        let address = daemon.app_address(app);
        try_http_get(&address, &address, path, Some(Duration::from_secs(5)))
            .ok()
            .filter(|response| response.status == 200)
            .map(|response| response.body)
    })
}

#[test]
fn switching_from_shared_to_prefix_moves_every_app_onto_its_own_key() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let data = tempfile::TempDir::new().unwrap();
    let identity = identity();
    let config = |storage| DaemonConfig {
        data_dir: Some(data.path().to_path_buf()),
        storage_credentials: storage,
        secrets_identity: Some(identity.clone()),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(&bucket, config(Some(json!({ "mode": "shared" }))));
    daemon.create_app("shop");
    daemon.create_app("shop-2");
    daemon.commit_artifact("shop", counter());
    daemon.commit_artifact("shop-2", greeter("howdy"));
    for expected in 1..=2 {
        assert_eq!(
            daemon.app_get("shop", "/?name=kept"),
            (200, expected.to_string())
        );
    }
    assert_eq!(instance_key(&daemon, "shop").0, harness.store.access_key);
    bucket.put("shop/seed", "mine");
    bucket.put("shop-2/seed", "theirs");
    daemon.stop();

    let daemon = harness.daemon_with(&bucket, config(prefix_mode()));
    // The Durable Object kept its count, and the Deployment is the same.
    assert_eq!(wait_to_serve(&daemon, "shop", "/?name=kept"), "3");
    assert_eq!(wait_to_serve(&daemon, "shop-2", "/"), "howdy");
    for (app, other) in [("shop", "shop-2"), ("shop-2", "shop")] {
        let (access, secret, _) = instance_key(&daemon, app);
        let allows = |what, key: &str| bucket.allows(&access, &secret, what, key);
        assert!(allows(KeyAccess::Read, &format!("{app}/seed")));
        assert!(!allows(KeyAccess::Read, &format!("{other}/seed")));
        assert!(!allows(KeyAccess::Read, "_organism/lease.json"));
    }
}

#[test]
fn a_second_rotation_never_leaks_the_key_a_failed_first_one_left_live() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = proxied_prefix(&harness, &bucket, &proxy);
    daemon.create_app("shop");
    daemon.commit_artifact("shop", writer());
    let (first, first_secret, _) = instance_key(&daemon, "shop");

    // The first rotation swaps in a second key but cannot revoke the first.
    proxy.refuse_matching(Some("Action=DeleteAccessKey"));
    let rotate = || daemon.request("POST", "/apps/shop/storage-credentials/rotate", None);
    assert_eq!(rotate().0, 500, "{}", daemon.logs());
    let (second, second_secret, _) = instance_key(&daemon, "shop");
    assert_ne!(second, first);
    assert!(bucket.allows(&first, &first_secret, KeyAccess::Write, "shop/first-live"));

    // A second one is refused while the first's old key can't be revoked,
    // and the App stays on the key it holds.
    assert_eq!(rotate().0, 500, "{}", daemon.logs());
    assert_eq!(instance_key(&daemon, "shop").0, second);

    // Once revoking works, rotating again retires every earlier key.
    proxy.refuse_matching(None);
    let (status, body) = rotate();
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    let (third, third_secret, _) = instance_key(&daemon, "shop");
    assert!(bucket.allows(&third, &third_secret, KeyAccess::Write, "shop/third"));
    assert!(!bucket.allows(&first, &first_secret, KeyAccess::Write, "shop/first-dead"));
    assert!(!bucket.allows(
        &second,
        &second_secret,
        KeyAccess::Write,
        "shop/second-dead"
    ));
    assert_eq!(daemon.app_get("shop", "/r2?k=after"), (200, "ok".into()));
}

/// The new key the App's pending rotation record holds, read through the
/// test's own copy of the secrets identity.
fn recorded_new_key(bucket: &TestBucket, identity: &str) -> (String, String) {
    let record = bucket
        .keys("_organism/secrets/shop")
        .into_iter()
        .find(|key| key.ends_with("storage-rotation.age"))
        .expect("the unused key stays recorded");
    let opened = age::decrypt(
        &identity.parse::<age::x25519::Identity>().unwrap(),
        &bucket.get_bytes(&record).unwrap(),
    )
    .unwrap();
    let pending: Value = serde_json::from_slice(&opened).unwrap();
    let field = |name: &str| pending["new"][name].as_str().unwrap().to_string();
    (field("accessKeyId"), field("secretAccessKey"))
}

#[test]
fn a_rotation_waiting_behind_a_takeover_is_refused() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = proxied_prefix(&harness, &bucket, &proxy);
    // One request under a Stack lease of the stage `stage`.
    let leased = |stage: &str, token: &str, method: &str, path: &str, body| {
        daemon.request_with(
            method,
            path,
            &[
                ("Organism-Stack-Lease", token),
                ("Organism-Stack", "shop"),
                ("Organism-Stage", stage),
            ],
            body,
        )
    };
    let take = |stage: &str| {
        let path = format!("/state/stacks/shop/stages/{stage}/lease");
        let (status, lease) = daemon.request("POST", &path, None);
        assert_eq!(status, 201, "{lease}");
        lease["token"].as_str().unwrap().to_string()
    };
    let (dev, prod) = (take("dev"), take("prod"));
    let app = json!({ "name": "shop", "owner": "alchemy:shop" });
    let (status, body) = leased("dev", &dev, "POST", "/apps", Some(app));
    assert_eq!(status, 201, "{body}");
    daemon.commit_artifact("shop", greeter("hello"));
    let rotate = || {
        let path = "/apps/shop/storage-credentials/rotate";
        leased("dev", &dev, "POST", path, None)
    };

    // The first rotation holds the App's changes back; a takeover and then
    // another rotation of the stage losing the App wait behind it.
    proxy.hold_first_matching("Action=CreateAccessKey");
    let (first, taken, second) = std::thread::scope(|scope| {
        let first = scope.spawn(rotate);
        wait_until("the first rotation", INSTANCE_TIMEOUT, || {
            proxy.holding().then_some(())
        });
        let taking = scope.spawn(|| {
            let adopt = json!({ "owner": "alchemy:other", "adopt": true });
            leased("prod", &prod, "PATCH", "/apps/shop", Some(adopt))
        });
        std::thread::sleep(Duration::from_millis(500));
        let second = scope.spawn(rotate);
        std::thread::sleep(Duration::from_millis(500));
        proxy.forward_held();
        (
            first.join().unwrap(),
            taking.join().unwrap(),
            second.join().unwrap(),
        )
    });
    assert_eq!(first.0, 200, "{}\n{}", first.1, daemon.logs());
    assert_eq!(taken.0, 200, "{}", taken.1);
    assert_eq!(second.0, 409, "{}", second.1);
    assert!(
        second.1["error"].as_str().unwrap().contains("prod"),
        "{}",
        second.1
    );
}

#[test]
fn a_key_minted_for_a_rotation_is_recorded_before_its_probe_and_revoked_by_the_next() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let identity = identity();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            storage_credentials: prefix_mode(),
            secrets_identity: Some(identity.clone()),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    daemon.commit_artifact("shop", writer());
    let (held, held_secret, _) = instance_key(&daemon, "shop");

    // The new key fails its probe and cannot be revoked: the record written
    // before the probe is all that remembers it.
    proxy.refuse_matching_either("/shop/organism-credentials-probe", "Action=DeleteAccessKey");
    let rotate = || daemon.request("POST", "/apps/shop/storage-credentials/rotate", None);
    assert_eq!(rotate().0, 500, "{}", daemon.logs());
    let (unused, unused_secret) = recorded_new_key(&bucket, &identity);
    assert!(bucket.allows(&unused, &unused_secret, KeyAccess::Write, "shop/unused"));
    assert_eq!(instance_key(&daemon, "shop").0, held);
    let view = view_of(&daemon, "shop");
    assert_eq!(view["storageCredentials"]["state"], "error", "{view}");

    // The next rotation settles it first.
    proxy.refuse_matching(None);
    let (status, body) = rotate();
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    assert!(!bucket.allows(&unused, &unused_secret, KeyAccess::Write, "shop/unused"));
    assert!(!bucket.allows(&held, &held_secret, KeyAccess::Write, "shop/held"));
    assert_eq!(
        view_of(&daemon, "shop")["storageCredentials"],
        json!({ "state": "issued" })
    );
}

#[test]
fn a_rotation_off_organismds_own_that_cannot_clean_up_still_revokes_its_key_on_restart() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let data = tempfile::TempDir::new().unwrap();
    let identity = identity();
    let config = |storage| DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        data_dir: Some(data.path().to_path_buf()),
        storage_credentials: storage,
        secrets_identity: Some(identity.clone()),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(&bucket, config(Some(json!({ "mode": "shared" }))));
    daemon.create_app("shop");
    daemon.commit_artifact("shop", greeter("hello"));
    daemon.stop();

    // The switch's key fails the probe, so the App stays on organismd's own.
    proxy.refuse_matching(Some("/shop/organism-credentials-probe"));
    let mut daemon = harness.daemon_with(&bucket, config(prefix_mode()));
    assert_eq!(wait_to_serve(&daemon, "shop", "/"), "hello");
    assert_eq!(instance_key(&daemon, "shop").0, harness.store.access_key);

    // A rotation whose new key can be neither stored nor revoked leaves it
    // live, recorded.
    proxy.refuse_matching_either("storage-credentials.age", "Action=DeleteAccessKey");
    let (status, body) = daemon.request("POST", "/apps/shop/storage-credentials/rotate", None);
    assert_eq!(status, 500, "{body}\n{}", daemon.logs());
    let (leaked, leaked_secret) = recorded_new_key(&bucket, &identity);
    assert!(bucket.allows(&leaked, &leaked_secret, KeyAccess::Write, "shop/leaked"));
    daemon.stop();

    // SeaweedFS's `issue` also wipes the App's old keys, so the restart's
    // migrate would revoke the key even without settle's own revoke; this
    // checks the end state and the record's removal.
    proxy.refuse_matching(None);
    let daemon = harness.daemon_with(&bucket, config(prefix_mode()));
    assert_eq!(wait_to_serve(&daemon, "shop", "/"), "hello");
    assert!(!bucket.allows(&leaked, &leaked_secret, KeyAccess::Write, "shop/leaked"));
    assert!(
        !bucket
            .keys("_organism/secrets/shop")
            .iter()
            .any(|key| key.ends_with("storage-rotation.age")),
        "the settled rotation is forgotten"
    );
}

#[test]
fn an_app_whose_key_fails_the_probe_on_the_switch_keeps_serving_on_organismds_own_until_rotated() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let data = tempfile::TempDir::new().unwrap();
    let identity = identity();
    let config = |storage| DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        data_dir: Some(data.path().to_path_buf()),
        storage_credentials: storage,
        secrets_identity: Some(identity.clone()),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(&bucket, config(Some(json!({ "mode": "shared" }))));
    daemon.create_app("shop");
    daemon.create_app("shop-2");
    daemon.commit_artifact("shop", greeter("hello"));
    daemon.commit_artifact("shop-2", greeter("howdy"));
    daemon.stop();

    // App shop's new key can't write its own Prefix.
    proxy.refuse_matching(Some("/shop/organism-credentials-probe"));
    let daemon = harness.daemon_with(&bucket, config(prefix_mode()));
    assert_eq!(wait_to_serve(&daemon, "shop-2", "/"), "howdy");
    // It serves on organismd's own, and says why.
    assert_eq!(wait_to_serve(&daemon, "shop", "/"), "hello");
    daemon.wait_for_log(
        "App shop stays on organismd's own storage credentials",
        INSTANCE_TIMEOUT,
    );
    assert_eq!(instance_key(&daemon, "shop").0, harness.store.access_key);
    let view = view_of(&daemon, "shop");
    assert_eq!(view["storageCredentials"]["state"], "error", "{view}");
    assert_eq!(
        view_of(&daemon, "shop-2")["storageCredentials"],
        json!({ "state": "issued" })
    );
    assert!(
        bucket
            .keys("_organism/secrets/shop/")
            .iter()
            .all(|key| !key.ends_with("storage-credentials.age")),
        "the failed key was revoked, not stored"
    );

    // A rotation, once the probe passes, moves it onto a key of its own.
    proxy.refuse_matching(None);
    let (status, body) = daemon.request("POST", "/apps/shop/storage-credentials/rotate", None);
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    let (access, secret, _) = instance_key(&daemon, "shop");
    assert_ne!(access, harness.store.access_key);
    bucket.put("shop/seed", "mine");
    assert!(bucket.allows(&access, &secret, KeyAccess::Read, "shop/seed"));
    assert!(!bucket.allows(&access, &secret, KeyAccess::Read, "shop-2/seed"));
    assert_eq!(wait_to_serve(&daemon, "shop", "/"), "hello");
}

#[test]
fn a_replacement_gets_a_key_of_its_own() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = daemon(&harness, &bucket, prefix_mode());
    daemon.create_app("shop");
    daemon.commit_artifact("shop", greeter("hello"));
    let (access, secret, _) = instance_key(&daemon, "shop");

    // Alchemy's Replacement creates the App anew under another name.
    daemon.create_app("shop-next");
    daemon.commit_artifact("shop-next", greeter("next"));
    let (replacement, _, _) = instance_key(&daemon, "shop-next");
    assert_ne!(replacement, access);

    // An App deleted and created again under its name is a new incarnation,
    // which never gets the old one's key back.
    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{body}");
    daemon.create_app("shop");
    daemon.commit_artifact("shop", greeter("again"));
    let (_, recreated, _) = instance_key(&daemon, "shop");
    assert_ne!(recreated, secret);
    assert!(
        !bucket.allows(&access, &secret, KeyAccess::List, "shop"),
        "the deleted incarnation's key still works"
    );
}

#[test]
fn an_app_whose_key_fails_the_probe_is_not_committed() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = proxied_prefix(&harness, &bucket, &proxy);
    // An App's credentials are issued with its first Commit, and its own key
    // can't write its own Prefix.
    daemon.create_app("shop");
    let artifact = daemon.stage(greeter("hello"));
    proxy.refuse_matching(Some("/shop/organism-credentials-probe"));
    let (status, body) = daemon.request(
        "POST",
        "/apps/shop/commit",
        Some(harness::only_worker("shop", &artifact)),
    );
    assert_ne!(status, 200, "{body}");
    assert!(
        daemon
            .logs()
            .contains("App shop's credentials can't write inside its Prefix")
            || body.to_string().contains("can't write inside its Prefix"),
        "{body}\n{}",
        daemon.logs()
    );
    let view = view_of(&daemon, "shop");
    assert_eq!(view["instances"], json!([]), "{view}");
    assert!(
        bucket.keys("_organism/secrets/shop").is_empty(),
        "no key was stored"
    );

    proxy.refuse_matching(None);
    daemon.commit("shop", &artifact);
    assert_eq!(daemon.app_get("shop", "/"), (200, "hello".into()));
}

#[test]
fn prefix_mode_needs_the_secrets_identity() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let output = harness.daemon_refusal(
        &bucket,
        DaemonConfig {
            storage_credentials: prefix_mode(),
            ..DaemonConfig::default()
        },
    );
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("storageCredentials.mode: prefix needs the secrets section"),
        "{stderr}"
    );
}

#[test]
fn a_fresh_install_with_storage_credentials_unset_is_refused_naming_the_choices() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let output = harness.daemon_refusal(
        &bucket,
        DaemonConfig {
            storage_credentials: None,
            secrets_identity: Some(identity()),
            ..DaemonConfig::default()
        },
    );
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("storageCredentials: unset on an Organism with no Apps yet"),
        "{stderr}"
    );
    for choice in [
        r#""prefix" with backend "minio", "aws" or "seaweedfs""#,
        r#""bucketPerApp" with backend "r2""#,
        r#""shared""#,
    ] {
        assert!(stderr.contains(choice), "{choice} in {stderr}");
    }
}

#[test]
fn an_existing_install_with_storage_credentials_unset_keeps_shared_with_the_warning() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut first = daemon(&harness, &bucket, Some(json!({ "mode": "shared" })));
    first.create_app("shop");
    first.commit_artifact("shop", greeter("hello"));
    first.stop();

    let daemon = daemon(&harness, &bucket, None);
    running_instance(&daemon, "shop");
    assert_eq!(instance_key(&daemon, "shop").0, harness.store.access_key);
    let (_, status) = daemon.request("GET", "/status", None);
    assert_eq!(
        status["storageCredentials"],
        json!({ "mode": "shared", "backend": null })
    );
    assert_eq!(
        view_of(&daemon, "shop")["storageCredentials"],
        json!({ "state": "shared" })
    );
    assert!(
        daemon
            .logs()
            .contains("every App's Instances hold organismd's own bucket credentials"),
        "{}",
        daemon.logs()
    );
}

#[test]
fn shared_mode_hands_every_app_organismds_own_credentials() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = daemon(&harness, &bucket, Some(json!({ "mode": "shared" })));
    daemon.create_app("shop");
    daemon.commit_artifact("shop", greeter("hello"));
    assert_eq!(instance_key(&daemon, "shop").0, harness.store.access_key);
    let (_, status) = daemon.request("GET", "/status", None);
    assert_eq!(
        status["storageCredentials"],
        json!({ "mode": "shared", "backend": null })
    );
    assert_eq!(
        view_of(&daemon, "shop")["storageCredentials"],
        json!({ "state": "shared" })
    );
    // An explicit shared mode is a choice, so it isn't warned about.
    assert!(
        !daemon
            .logs()
            .contains("every App's Instances hold organismd's own bucket credentials"),
        "{}",
        daemon.logs()
    );
    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{body}");
}

/// A 0600 file holding `secret`, as `adminSecretKeyFile` and
/// `apiTokenFile` must be.
fn private_file(dir: &tempfile::TempDir, name: &str, secret: &str) -> String {
    use std::os::unix::fs::PermissionsExt as _;

    let path = dir.path().join(name);
    std::fs::write(&path, secret).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    path.display().to_string()
}

#[test]
fn an_admin_identity_without_admin_rights_is_refused_at_startup() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    // It reaches every object, but not SeaweedFS's admin API.
    let user = bucket.user_without_admin();
    let dir = tempfile::tempdir().unwrap();
    let secret = private_file(&dir, "admin-secret", &user.secret_key);
    let output = harness.daemon_refusal(
        &bucket,
        DaemonConfig {
            storage_credentials: Some(json!({
                "mode": "prefix",
                "backend": "seaweedfs",
                "adminAccessKeyId": user.access_key,
                "adminSecretKeyFile": secret,
            })),
            secrets_identity: Some(identity()),
            ..DaemonConfig::default()
        },
    );
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("storageCredentials: the startup check failed to issue throwaway storage credentials on SeaweedFS at http://"),
        "{stderr}"
    );
}

#[test]
fn bucket_per_app_is_refused_at_startup_while_apps_keep_their_data_in_prefixes() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let data = tempfile::TempDir::new().unwrap();
    let identity = identity();
    let mut daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            data_dir: Some(data.path().to_path_buf()),
            storage_credentials: prefix_mode(),
            secrets_identity: Some(identity.clone()),
            ..DaemonConfig::default()
        },
    );
    for app in ["shop", "shop-2"] {
        daemon.create_app(app);
        daemon.commit_artifact(app, counter());
        assert_eq!(daemon.app_get(app, "/?name=kept"), (200, "1".into()));
    }
    daemon.stop();

    // Refused before organismd ever calls Cloudflare.
    let dir = tempfile::tempdir().unwrap();
    let token = private_file(&dir, "cloudflare-token", "unused-token");
    let output = harness.daemon_refusal(
        &bucket,
        DaemonConfig {
            data_dir: Some(data.path().to_path_buf()),
            storage_credentials: Some(json!({
                "mode": "bucketPerApp",
                "backend": "r2",
                "accountId": "acct",
                "apiTokenFile": token,
            })),
            secrets_identity: Some(identity),
            ..DaemonConfig::default()
        },
    );
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    // The Registry lists the Apps in no particular order.
    let refused = ["shop, shop-2", "shop-2, shop"].iter().any(|apps| {
        stderr.contains(&format!(
            "storageCredentials.mode: bucketPerApp keeps each App in a bucket of its own, but Apps {apps} keep their data in Prefixes of this Organism's bucket, and organismd can't copy a Prefix into a bucket yet; keep mode \"prefix\" or \"shared\", or delete these Apps first"
        ))
    });
    assert!(refused, "{stderr}");
}

/// `bucketPerApp` against `cloudflare`, its API token kept in `dir`.
fn bucket_per_app(cloudflare: &FakeCloudflare, dir: &tempfile::TempDir) -> DaemonConfig {
    DaemonConfig {
        storage_credentials: Some(json!({
            "mode": "bucketPerApp",
            "backend": "r2",
            "accountId": "acct",
            "apiTokenFile": private_file(dir, "cloudflare-token", "api-token"),
            "apiUrl": cloudflare.url,
        })),
        secrets_identity: Some(identity()),
        ..DaemonConfig::default()
    }
}

#[test]
fn bucket_per_app_recreates_an_app_whose_deleted_bucket_still_seems_to_exist() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let cloudflare = FakeCloudflare::start();
    let dir = tempfile::tempdir().unwrap();
    let daemon = harness.daemon_with(&bucket, bucket_per_app(&cloudflare, &dir));
    daemon.create_app("shop");
    daemon.commit_artifact("shop", counter());
    assert_eq!(daemon.app_get("shop", "/?name=kept"), (200, "1".into()));
    let buckets = cloudflare.buckets();
    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{body}");
    assert_eq!(cloudflare.buckets(), Vec::<String>::new());

    cloudflare.stale_creates(2);
    daemon.create_app("shop");
    daemon.commit_artifact("shop", counter());
    assert_eq!(daemon.app_get("shop", "/?name=kept"), (200, "1".into()));
    assert_eq!(cloudflare.buckets(), buckets);
}

#[test]
fn bucket_per_app_finishes_deleting_an_app_whose_bucket_is_gone() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let cloudflare = FakeCloudflare::start();
    let dir = tempfile::tempdir().unwrap();
    let daemon = harness.daemon_with(&bucket, bucket_per_app(&cloudflare, &dir));
    daemon.create_app("shop");
    daemon.commit_artifact("shop", counter());
    assert_eq!(daemon.app_get("shop", "/?name=kept"), (200, "1".into()));
    cloudflare.lose_bucket(&cloudflare.buckets()[0]);

    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{body}");
    assert_eq!(daemon.request("GET", "/apps/shop", None).0, 404);
}

#[test]
fn bucket_per_app_finishes_a_stuck_delete_whose_bucket_is_gone_after_a_restart() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let cloudflare = FakeCloudflare::start();
    let dir = tempfile::tempdir().unwrap();
    let identity = identity();
    let config = || DaemonConfig {
        secrets_identity: Some(identity.clone()),
        ..bucket_per_app(&cloudflare, &dir)
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");
    daemon.commit_artifact("shop", counter());
    assert_eq!(daemon.app_get("shop", "/?name=kept"), (200, "1".into()));
    cloudflare.keep_tokens(true);
    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 500, "{body}");
    daemon.stop();
    cloudflare.lose_bucket(&cloudflare.buckets()[0]);
    cloudflare.keep_tokens(false);

    let daemon = harness.daemon_with(&bucket, config());
    wait_until("the stuck delete to finish", INSTANCE_TIMEOUT, || {
        (daemon.request("GET", "/apps/shop", None).0 == 404).then_some(())
    });
}

#[test]
fn bucket_per_app_restarts_with_an_app_in_a_bucket_of_its_own() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let cloudflare = FakeCloudflare::start();
    let data = tempfile::TempDir::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let token = private_file(&dir, "cloudflare-token", "api-token");
    let identity = identity();
    let start = || {
        harness.daemon_with(
            &bucket,
            DaemonConfig {
                data_dir: Some(data.path().to_path_buf()),
                storage_credentials: Some(json!({
                    "mode": "bucketPerApp",
                    "backend": "r2",
                    "accountId": "acct",
                    "apiTokenFile": token,
                    "apiUrl": cloudflare.url,
                })),
                secrets_identity: Some(identity.clone()),
                ..DaemonConfig::default()
            },
        )
    };
    let mut daemon = start();
    daemon.create_app("shop");
    daemon.commit_artifact("shop", counter());
    assert_eq!(daemon.app_get("shop", "/?name=kept"), (200, "1".into()));
    let (key, ..) = instance_key(&daemon, "shop");
    let buckets = cloudflare.buckets();
    assert_eq!(buckets.len(), 1, "{buckets:?}");
    assert_eq!(bucket.keys("shop"), Vec::<String>::new());
    daemon.stop();

    let daemon = start();
    daemon.wait_restored();
    // The same Durable Object in the same bucket, reached with the same key.
    assert_eq!(daemon.app_get("shop", "/?name=kept"), (200, "2".into()));
    assert_eq!(instance_key(&daemon, "shop").0, key);
    assert_eq!(cloudflare.buckets(), buckets);

    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{body}");
    assert_eq!(cloudflare.buckets(), Vec::<String>::new());
}
