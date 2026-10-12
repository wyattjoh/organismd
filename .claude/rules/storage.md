---
paths:
  - "src/storage.rs"
  - "src/storage/**"
  - "src/config.rs"
  - "src/celld.rs"
  - "src/supervisor.rs"
  - "src/supervisor/commit.rs"
  - "tests/storage_credentials.rs"
---

# Storage credentials

Keep organismd's own bucket credentials out of every App's celld processes whenever `storageCredentials.mode` is `prefix` or `bucketPerApp`: a Worker that escapes V8 holds whatever its Node holds. Read ADR 0015 (`docs/adr/0015-per-app-storage-credentials.md`) before changing who holds which credentials.

`src/storage.rs` owns the bucket credentials each App's Nodes, `celld deploy` and operator commands hold. Add a store or mode as a new `CredentialBackend`, never by branching in the lifecycle:

```rust
#[async_trait]
pub trait CredentialBackend: Send + Sync {
    async fn issue(&self, app: &str) -> anyhow::Result<Credentials>; // replaces any earlier secret
    async fn probe(&self, app: &str, credentials: &Credentials) -> anyhow::Result<()>;
    async fn revoke(&self, app: &str) -> anyhow::Result<()>; // Ok when nothing was issued
    fn bucket(&self, app: &str) -> Option<String> { None } // the App's own bucket, if any
    async fn remove_bucket(&self, app: &str) -> anyhow::Result<()> { Ok(()) } // after organismd empties it
}
```

- **Backends.** `Shared` hands every App organismd's own credentials and issues, probes and revokes nothing; it is `storageCredentials` unset (organismd warns at startup) or `mode` `shared`. `MinioPrefix` (`src/storage/minio.rs`) is `prefix` with `backend` `minio`: a user and a canned policy per App, both `organism-<16 hex of sha256(organism id \n app)>`, through MinIO's admin API (`add-canned-policy`, `add-user`, `set-user-or-group-policy`, `remove-user`, `remove-canned-policy`), signed with SigV4 and, for `add-user`, a body encrypted as madmin's `EncryptData` does (PBKDF2-SHA256, 8192 rounds, AES-256-GCM in sio-go's stream format; id `0x02`). Never shell out to `mc`: devenv's segfaults on macOS. `R2Buckets` (`src/storage/r2.rs`) is `bucketPerApp` with `backend` `r2` (`accountId`, and `apiTokenFile`, a 0600 file read with `read_private`): through Cloudflare's API a bucket and an account-owned token per App, both `scoped_name` (the same `organism-<16 hex>`), the token's one policy granting "Workers R2 Storage Bucket Item Write" (`2efd5506f9c8494dacb1fa10a3e7d5b6`) on `com.cloudflare.edge.r2.bucket.<account>_default_<bucket>`; its S3 key is the token's `id` and the hex SHA-256 of its `value`. `issue` creates the bucket (409 is created), deletes every token of that name, then creates one; `revoke` deletes every token of that name; `remove_bucket` deletes the bucket (404 is deleted). `r2` is refused with `prefix`, and `bucketPerApp` with any other backend.
- **Policy.** `prefix_policy` is PRO-272's: `GetObject`, `PutObject`, `DeleteObject` and `AbortMultipartUpload` on `<bucket>/<app>/*`, and `ListBucket` on the bucket conditioned on `s3:prefix` `<app>/*`. Never add `s3:ListMultipartUploadParts` (SeaweedFS rejects the whole policy) or put `ListBucket` on the object resource (SeaweedFS then refuses listing inside the Prefix).
- **App bucket.** `AppCredentials::bucket` names an App's own bucket, if its backend gives it one; the Prefix keeps the App's name inside it. Reach an App's Prefix only through `AppCredentials::prefix_bucket(app, &self.bucket)` (organismd's credentials, `self.bucket`'s fence; `self.bucket` itself unless the App has a bucket), as `Supervisor::fleet_bucket`, `read_selector`, `served_deployment` and `finish_delete` do. `finish_delete` deletes the Prefix, then `AppCredentials::remove_bucket` empties the App's bucket (`Bucket::delete_all`) and has the backend delete it, then revokes; all under `lease::guard`.
- **Probe.** `storage::probe` takes any `&dyn ObjectStore`, so it is unit-tested against `InMemory` and a confining wrapper: inside the Prefix it must write, read, list and delete; writes to `_organism/`, the sibling `<app>_/` and the bucket root, and listings of the whole bucket, `<app>_/` and `_organism/`, must be refused (403). Any other outcome fails, and a write outside that landed is deleted. It is `probe_inside` then `probe_outside`; `R2Buckets` runs the first on the App's bucket (retried for up to `R2_PROBE_RETRIES` seconds while a new token propagates) and the second on organismd's. object_store reports a refused listing only as a generic error, so `refused` also accepts one carrying `403 Forbidden` and `<Code>AccessDenied</Code>`.
- **Lifecycle.** `AppCredentials::ensure(app, created)` returns the credentials this process holds for that incarnation, else those stored for it, else issues, probes and stores new ones, revoking them again when the probe fails; a `tokio` mutex spans it so one App is never issued twice. They are stored encrypted to the secrets identity at `_organism/secrets/<app>/<created>/storage-credentials.age` (`Vault`), through the fenced `Bucket` that `AppCredentials::stored_in` hands over once the lease is taken, so a restart or a new lease holder reuses them and never re-issues; `prefix` and `bucketPerApp` therefore refuse to start without the `secrets` section. `Celld` holds the `AppCredentials` (`Celld::credentials`). Every spawn path calls `Supervisor::node_base(app, created)`, which ensures the App's credentials before it builds the sandbox ruleset and before the `apps` lock; `spawn_node` and `operator` read them synchronously (`Supervisor::app_credentials`), and a Commit's `celld deploy` ensures them. A failed create revokes them. `finish_delete` revokes them under `lease::guard` after the Prefix is deleted and before the secrets, whose deletion removes the stored copy (PRO-274 owns retry and rotation). organismd's own `Bucket` keeps organismd's credentials (a probe cleans up a write that landed outside with the probed ones); `adminAccessKeyId` with `adminSecretKeyFile` (a 0600 file owned by organismd's uid, `public::check_private_file`) names a separate admin identity, otherwise organismd's own issues.

## Tests

`R2Buckets` and `r2::Api` have no live test: `src/storage/r2.rs`'s `cloudflare(answers)` serves Cloudflare's recorded answers in order on a loopback port and records each request (`Received`: method and path, `Authorization`, JSON body), and the storage tests assert the requests `issue`, `revoke` and `remove_bucket` make.

`tests/storage_credentials.rs` runs against devenv's MinIO: it reads the key each Node holds from its environment with `process_environ` and exercises it with `TestBucket::allows` (`mc` as that key: `KeyAccess::Read`, `Write`, `List`, `Delete`), lists the issued users and their policies' resources with `TestBucket::scoped_users` (`mc admin`), and makes the probe fail with `Proxy::refuse_matching` on the in-Prefix probe key. `prefix` mode needs `DaemonConfig::secrets_identity`. Pass the section as `DaemonConfig::storage_credentials`:

```rust
let daemon = harness.daemon_with(&bucket, DaemonConfig {
    storage_credentials: Some(json!({ "mode": "prefix", "backend": "minio" })),
    secrets_identity: Some(identity()),
    ..DaemonConfig::default()
});
```
