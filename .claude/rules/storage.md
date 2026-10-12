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

Keep organismd's own bucket credentials out of every App's celld processes whenever `storageCredentials.mode` is `prefix`: a Worker that escapes V8 holds whatever its Node holds. Read ADR 0015 (`docs/adr/0015-per-app-storage-credentials.md`) before changing who holds which credentials.

`src/storage.rs` owns the bucket credentials each App's Nodes, `celld deploy` and operator commands hold. Add a store or mode as a new `CredentialBackend`, never by branching in the lifecycle:

```rust
#[async_trait]
pub trait CredentialBackend: Send + Sync {
    async fn issue(&self, app: &str) -> anyhow::Result<Credentials>; // replaces any earlier secret
    async fn probe(&self, app: &str, credentials: &Credentials) -> anyhow::Result<()>;
    async fn revoke(&self, app: &str) -> anyhow::Result<()>; // Ok when nothing was issued
}
```

- **Backends.** `Shared` hands every App organismd's own credentials and issues, probes and revokes nothing; it is `storageCredentials` unset (organismd warns at startup) or `mode` `shared`. `MinioPrefix` (`src/storage/minio.rs`) is `prefix` with `backend` `minio`: a user and a canned policy per App, both `organism-<16 hex of sha256(organism id \n app)>`, through MinIO's admin API (`add-canned-policy`, `add-user`, `set-user-or-group-policy`, `remove-user`, `remove-canned-policy`), signed with SigV4 and, for `add-user`, a body encrypted as madmin's `EncryptData` does (PBKDF2-SHA256, 8192 rounds, AES-256-GCM in sio-go's stream format; id `0x02`). Never shell out to `mc`: devenv's segfaults on macOS. `seaweedfs::Prefix` (`src/storage/seaweedfs.rs`) is `prefix` with `backend` `seaweedfs`: an IAM user of the same name per App through SeaweedFS's embedded IAM API on the S3 port (form-encoded `POST /`, `Version=2010-05-08`, signed with `minio::sign`), issued as `DeleteUserPolicy` + `DeleteUser` (404 counts as done), `CreateUser`, `PutUserPolicy` (inline policy `organism-prefix`, before any key exists), `CreateAccessKey` (the server picks the key; its XML answer is parsed), and revoked as the first two. It needs SeaweedFS 4.32 or newer and a gateway run with `-s3.iam.readOnly=false`; on older releases the probe fails. `bucketPerApp` is refused at config load until it has a backend.
- **Policy.** `prefix_policy` is PRO-272's: `GetObject`, `PutObject`, `DeleteObject` and `AbortMultipartUpload` on `<bucket>/<app>/*`, and `ListBucket` on the bucket conditioned on `s3:prefix` `<app>/*`. Never add `s3:ListMultipartUploadParts` (SeaweedFS rejects the whole policy) or put `ListBucket` on the object resource (SeaweedFS then refuses listing inside the Prefix).
- **Probe.** `storage::probe` takes any `&dyn ObjectStore`, so it is unit-tested against `InMemory` and a confining wrapper: inside the Prefix it must write, read, list and delete; writes to `_organism/`, the sibling `<app>_/` and the bucket root, and listings of the whole bucket, `<app>_/` and `_organism/`, must be refused (403). Any other outcome fails, and a write outside that landed is deleted. object_store reports a refused listing only as a generic error, so `refused` also accepts one carrying `403 Forbidden` and `<Code>AccessDenied</Code>`.
- **Lifecycle.** `AppCredentials::ensure(app, created)` returns the credentials this process holds for that incarnation, else those stored for it, else issues, probes and stores new ones, revoking them again when the probe fails; a `tokio` mutex spans it so one App is never issued twice. They are stored encrypted to the secrets identity at `_organism/secrets/<app>/<created>/storage-credentials.age` (`Vault`), through the fenced `Bucket` that `AppCredentials::stored_in` hands over once the lease is taken, so a restart or a new lease holder reuses them and never re-issues; `prefix` mode therefore refuses to start without the `secrets` section. `Celld` holds the `AppCredentials` (`Celld::credentials`). Every spawn path calls `Supervisor::node_base(app, created)`, which ensures the App's credentials before it builds the sandbox ruleset and before the `apps` lock; `spawn_node` and `operator` read them synchronously (`Supervisor::app_credentials`), and a Commit's `celld deploy` ensures them. A failed create revokes them. `finish_delete` revokes them under `lease::guard` after the Prefix is deleted and before the secrets, whose deletion removes the stored copy (PRO-274 owns retry and rotation). organismd's own `Bucket` keeps organismd's credentials (a probe cleans up a write that landed outside with the probed ones); `adminAccessKeyId` with `adminSecretKeyFile` (a 0600 file owned by organismd's uid, `public::check_private_file`) names a separate admin identity, otherwise organismd's own issues.

## Tests

`src/storage/seaweedfs.rs`'s `issued_keys_stay_in_their_prefix_on_seaweedfs` starts a real SeaweedFS from `ORGANISM_TEST_WEED` (or `weed` on `PATH`) and checks that an issued key reads, writes, deletes and lists nowhere outside its Prefix, that a reissue cuts off the old key and that a revoke cuts off the new one; without a `weed` binary it prints `SKIPPED` and passes. devenv doesn't ship `weed`, so CI skips it.

`tests/storage_credentials.rs` runs against devenv's MinIO: it reads the key each Node holds from its environment with `process_environ` and exercises it with `TestBucket::allows` (`mc` as that key: `KeyAccess::Read`, `Write`, `List`, `Delete`), lists the issued users and their policies' resources with `TestBucket::scoped_users` (`mc admin`), and makes the probe fail with `Proxy::refuse_matching` on the in-Prefix probe key. `prefix` mode needs `DaemonConfig::secrets_identity`. Pass the section as `DaemonConfig::storage_credentials`:

```rust
let daemon = harness.daemon_with(&bucket, DaemonConfig {
    storage_credentials: Some(json!({ "mode": "prefix", "backend": "minio" })),
    secrets_identity: Some(identity()),
    ..DaemonConfig::default()
});
```
