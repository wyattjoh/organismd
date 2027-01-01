//! S3 data operations and bucket lifecycle for the disposable SeaweedFS test store.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use futures::TryStreamExt as _;
use object_store::aws::AmazonS3Builder;
use object_store::path::Path as ObjectPath;
use object_store::{ObjectStore, ObjectStoreExt};
use tokio::runtime::Runtime;

use super::{KeyAccess, TestBucket, require_env};

static RUNTIME: OnceLock<Runtime> = OnceLock::new();

fn runtime() -> &'static Runtime {
    RUNTIME.get_or_init(|| Runtime::new().expect("create the test S3 runtime"))
}

fn store(bucket: &str, access_key: &str, secret_key: &str) -> Box<dyn ObjectStore> {
    Box::new(
        AmazonS3Builder::new()
            .with_bucket_name(bucket)
            .with_endpoint(require_env("ORGANISM_TEST_S3_ENDPOINT"))
            .with_region(require_env("ORGANISM_TEST_S3_REGION"))
            .with_access_key_id(access_key)
            .with_secret_access_key(secret_key)
            .with_allow_http(true)
            .build()
            .expect("build the SeaweedFS S3 client"),
    )
}

pub fn create_bucket(name: &str) {
    shell(&format!("s3.bucket.create -name {name}"));
}

pub fn delete_bucket(name: &str) {
    let client = admin_store(name);
    runtime().block_on(async {
        let objects = client
            .list(None)
            .try_collect::<Vec<_>>()
            .await
            .unwrap_or_else(|error| panic!("list test bucket objects: {error}"));
        for object in objects {
            client
                .delete(&object.location)
                .await
                .unwrap_or_else(|error| panic!("delete test bucket object: {error}"));
        }
    });
    shell(&format!("s3.bucket.delete -name {name}"));
}

/// Deletes the bucket `name` with whatever it holds.
pub fn remove_bucket(name: &str) {
    shell(&format!("s3.bucket.delete -name {name}"));
}

/// Creates a user whose key `id`/`secret` reaches the objects of `bucket` and
/// nothing else.
pub fn create_user(id: &str, secret: &str, bucket: &str) {
    let policy = serde_json::json!({
        "Version": "2012-10-17",
        "Statement": [
            {
                "Effect": "Allow",
                "Action": [
                    "s3:GetObject",
                    "s3:PutObject",
                    "s3:DeleteObject",
                    "s3:AbortMultipartUpload",
                ],
                "Resource": [format!("arn:aws:s3:::{bucket}/*")],
            },
            {
                "Effect": "Allow",
                "Action": ["s3:ListBucket"],
                "Resource": [format!("arn:aws:s3:::{bucket}")],
            },
        ],
    });
    let mut file = tempfile::NamedTempFile::new().expect("create the policy file");
    file.write_all(policy.to_string().as_bytes()).unwrap();
    shell(&format!(
        "s3.policy -put -name={id} -file={}",
        file.path().display()
    ));
    shell(&format!(
        "s3.user.create -name {id} -access_key {id} -secret_key {secret}"
    ));
    shell(&format!("s3.policy.attach -policy {id} -user {id}"));
}

/// Deletes the user and policy [`create_user`] made.
pub fn delete_user(id: &str) {
    shell(&format!("s3.user.delete -name {id}"));
    shell(&format!("s3.policy -delete -name={id}"));
}

pub fn bucket_exists(name: &str) -> bool {
    bucket_names().iter().any(|bucket| bucket == name)
}

fn bucket_names() -> Vec<String> {
    let output = run_shell("s3.bucket.list");
    assert!(
        output.status.success(),
        "weed shell s3.bucket.list failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.split_whitespace().next().map(str::to_owned))
        .collect()
}

pub fn list(bucket: &TestBucket, prefix: Option<&str>) -> Vec<String> {
    list_as(
        bucket,
        &require_env("ORGANISM_TEST_S3_ACCESS_KEY_ID"),
        &require_env("ORGANISM_TEST_S3_SECRET_ACCESS_KEY"),
        prefix,
    )
}

pub fn list_as(
    bucket: &TestBucket,
    access_key: &str,
    secret_key: &str,
    prefix: Option<&str>,
) -> Vec<String> {
    try_list_as(bucket, access_key, secret_key, prefix)
        .unwrap_or_else(|error| panic!("list objects in test bucket: {error}"))
}

fn try_list_as(
    bucket: &TestBucket,
    access_key: &str,
    secret_key: &str,
    prefix: Option<&str>,
) -> Result<Vec<String>, object_store::Error> {
    let client = store(&bucket.name, access_key, secret_key);
    let prefix = prefix.map(ObjectPath::from);
    runtime().block_on(async {
        Ok(client
            .list(prefix.as_ref())
            .try_collect::<Vec<_>>()
            .await?
            .into_iter()
            .map(|object| object.location.to_string())
            .collect())
    })
}

/// The size of every object under `prefix`, from the listing alone, so an
/// object deleted meanwhile is no error.
pub fn sizes(bucket: &TestBucket, prefix: &str) -> BTreeMap<String, u64> {
    let client = admin_store(&bucket.name);
    let prefix = ObjectPath::from(prefix);
    runtime()
        .block_on(client.list(Some(&prefix)).try_collect::<Vec<_>>())
        .unwrap_or_else(|error| panic!("list objects in test bucket: {error}"))
        .into_iter()
        .map(|object| (object.location.to_string(), object.size))
        .collect()
}

pub fn versions(bucket: &TestBucket, prefix: &str) -> BTreeMap<String, (Vec<u8>, String)> {
    let client = admin_store(&bucket.name);
    let prefix = ObjectPath::from(prefix);
    runtime().block_on(async {
        let objects = client
            .list(Some(&prefix))
            .try_collect::<Vec<_>>()
            .await
            .unwrap_or_else(|error| panic!("list objects in test bucket: {error}"));
        let mut versions = BTreeMap::new();
        for object in objects {
            let read = client
                .get(&object.location)
                .await
                .unwrap_or_else(|error| panic!("read test bucket object: {error}"));
            let etag = read.meta.e_tag.clone().expect("the object has an ETag");
            let body = read.bytes().await.expect("read the object's body");
            versions.insert(object.location.to_string(), (body.to_vec(), etag));
        }
        versions
    })
}

pub fn get(bucket: &TestBucket, key: &str) -> Option<String> {
    get_as(
        bucket,
        &require_env("ORGANISM_TEST_S3_ACCESS_KEY_ID"),
        &require_env("ORGANISM_TEST_S3_SECRET_ACCESS_KEY"),
        key,
    )
}

pub fn get_bytes(bucket: &TestBucket, key: &str) -> Option<Vec<u8>> {
    let client = store(
        &bucket.name,
        &require_env("ORGANISM_TEST_S3_ACCESS_KEY_ID"),
        &require_env("ORGANISM_TEST_S3_SECRET_ACCESS_KEY"),
    );
    runtime().block_on(async {
        let result = client.get(&ObjectPath::from(key)).await.ok()?;
        Some(result.bytes().await.ok()?.to_vec())
    })
}

pub fn get_as(
    bucket: &TestBucket,
    access_key: &str,
    secret_key: &str,
    key: &str,
) -> Option<String> {
    let client = store(&bucket.name, access_key, secret_key);
    runtime().block_on(async {
        let result = client.get(&ObjectPath::from(key)).await.ok()?;
        Some(String::from_utf8_lossy(&result.bytes().await.ok()?).into_owned())
    })
}

pub fn put(bucket: &TestBucket, key: &str, body: &str) {
    put_bytes(bucket, key, body.as_bytes());
}

/// Writes `body` to `key` as it is: `ObjectPath::from` percent-encodes some
/// characters, and so names another object.
pub fn put_exact(bucket: &TestBucket, key: &str, body: &str) {
    let client = admin_store(&bucket.name);
    let path = ObjectPath::parse(key).expect("a key the store client can name");
    runtime()
        .block_on(client.put(&path, body.as_bytes().to_vec().into()))
        .unwrap_or_else(|error| panic!("write {key:?} to test bucket: {error}"));
}

pub fn delete(bucket: &TestBucket, key: &str) {
    let access_key = require_env("ORGANISM_TEST_S3_ACCESS_KEY_ID");
    let secret_key = require_env("ORGANISM_TEST_S3_SECRET_ACCESS_KEY");
    assert!(delete_as(bucket, &access_key, &secret_key, key), "{key}");
}

pub fn put_bytes(bucket: &TestBucket, key: &str, body: &[u8]) {
    put_bytes_as(
        bucket,
        &require_env("ORGANISM_TEST_S3_ACCESS_KEY_ID"),
        &require_env("ORGANISM_TEST_S3_SECRET_ACCESS_KEY"),
        key,
        body,
    );
}

pub fn put_bytes_as(
    bucket: &TestBucket,
    access_key: &str,
    secret_key: &str,
    key: &str,
    body: &[u8],
) -> bool {
    let client = store(&bucket.name, access_key, secret_key);
    runtime().block_on(async {
        client
            .put(&ObjectPath::from(key), body.to_vec().into())
            .await
            .is_ok()
    })
}

pub fn delete_as(bucket: &TestBucket, access_key: &str, secret_key: &str, key: &str) -> bool {
    let client = store(&bucket.name, access_key, secret_key);
    runtime().block_on(async { client.delete(&ObjectPath::from(key)).await.is_ok() })
}

pub fn allows(
    bucket: &TestBucket,
    access_key: &str,
    secret_key: &str,
    access: KeyAccess,
    key: &str,
) -> bool {
    match access {
        KeyAccess::Write => put_bytes_as(bucket, access_key, secret_key, key, b"probe"),
        KeyAccess::Read => get_as(bucket, access_key, secret_key, key).is_some(),
        KeyAccess::List => try_list_as(bucket, access_key, secret_key, Some(key))
            .is_ok_and(|objects| !objects.is_empty()),
        KeyAccess::Delete => delete_as(bucket, access_key, secret_key, key),
    }
}

fn admin_store(bucket: &str) -> Box<dyn ObjectStore> {
    store(
        bucket,
        &require_env("ORGANISM_TEST_S3_ACCESS_KEY_ID"),
        &require_env("ORGANISM_TEST_S3_SECRET_ACCESS_KEY"),
    )
}

fn run_shell(command: &str) -> std::process::Output {
    let mut child = Command::new(weed())
        .args([
            "shell",
            &format!("-master={}", require_env("ORGANISM_TEST_STORE_MASTER")),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run weed shell for test bucket management");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{command}\n").as_bytes())
        .unwrap();
    child.wait_with_output().expect("wait for weed shell")
}

fn shell(command: &str) {
    let output = run_shell(command);
    assert!(
        output.status.success(),
        "weed shell {command} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn weed() -> String {
    std::env::var("ORGANISM_TEST_WEED").unwrap_or_else(|_| "weed".into())
}
