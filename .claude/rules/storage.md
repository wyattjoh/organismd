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

Keep organismd's own bucket credentials out of every App's celld processes whenever `storageCredentials.mode` is `prefix`: a Worker that escapes V8 holds whatever its Node holds (ADR 0002's widest gap).

`src/storage.rs` owns the bucket credentials each App's Nodes, `celld deploy` and operator commands hold. Add a store or mode as a new `CredentialBackend`, never by branching in the lifecycle:

```rust
#[async_trait]
pub trait CredentialBackend: Send + Sync {
    async fn issue(&self, app: &str) -> anyhow::Result<Credentials>; // replaces any earlier secret
    async fn probe(&self, app: &str, credentials: &Credentials) -> anyhow::Result<()>;
    async fn revoke(&self, app: &str) -> anyhow::Result<()>; // Ok when nothing was issued
}
```

- **Backends.** `Shared` hands every App organismd's own credentials and issues, probes and revokes nothing; it is `storageCredentials` unset (organismd warns at startup) or `mode` `shared`. `MinioPrefix` (`src/storage/minio.rs`) is `prefix` with `backend` `minio`: a user and a canned policy per App, both `organism-<16 hex of sha256(organism id \n app)>`, through MinIO's admin API (`add-canned-policy`, `add-user`, `set-user-or-group-policy`, `remove-user`, `remove-canned-policy`), signed with SigV4 and, for `add-user`, a body encrypted as madmin's `EncryptData` does (PBKDF2-SHA256, 8192 rounds, AES-256-GCM in sio-go's stream format; id `0x02`). Never shell out to `mc`: devenv's segfaults on macOS. `bucketPerApp` is refused at config load until it has a backend.
- **Policy.** `prefix_policy` is PRO-272's: `GetObject`, `PutObject`, `DeleteObject` and `AbortMultipartUpload` on `<bucket>/<app>/*`, and `ListBucket` on the bucket conditioned on `s3:prefix` `<app>/*`. Never add `s3:ListMultipartUploadParts` (SeaweedFS rejects the whole policy) or put `ListBucket` on the object resource (SeaweedFS then refuses listing inside the Prefix).
- **Probe.** `storage::probe` takes any `&dyn ObjectStore`, so it is unit-tested against `InMemory` and a confining wrapper: inside the Prefix it must write, read, list and delete; writes to `_organism/`, the sibling `<app>_/` and the bucket root, and listings of the whole bucket, `<app>_/` and `_organism/`, must be refused (403). Any other outcome fails, and a write outside that landed is deleted. object_store reports a refused listing only as a generic error, so `refused` also accepts one carrying `403 Forbidden` and `<Code>AccessDenied</Code>`.
- **Lifecycle.** `AppCredentials::ensure` issues and probes on first use, caches the credentials in memory, and revokes them again when the probe fails; a `tokio` mutex spans the issue so one App is never issued twice. Every spawn path calls `Supervisor::node_base(app)`, which ensures the App's credentials before it builds the sandbox ruleset and before the `apps` lock; `Celld` holds the `AppCredentials` (`Celld::credentials`); `spawn_node` and `operator` read them synchronously (`Supervisor::app_credentials`), and a Commit's `celld deploy` ensures them. A failed create revokes them. `finish_delete` revokes them under `lease::guard` after the Prefix is deleted and before the secrets. A restarted daemon issues every App a fresh secret for the same user. organismd's own `Bucket` keeps organismd's credentials (a probe cleans up a write that landed outside with the probed ones); `adminAccessKeyId` with `adminSecretKeyFile` (a 0600 file owned by organismd's uid, `public::check_private_file`) names a separate admin identity, otherwise organismd's own issues.

## Tests

`tests/storage_credentials.rs` runs against devenv's MinIO: it reads each Node's `AWS_ACCESS_KEY_ID` with `process_environ` and the issued users and their policies' resources with `TestBucket::scoped_users` (`mc admin`), and makes the probe fail with `Proxy::refuse_matching` on the in-Prefix probe key. Pass the section as `DaemonConfig::storage_credentials`:

```rust
let daemon = harness.daemon_with(&bucket, DaemonConfig {
    storage_credentials: Some(json!({ "mode": "prefix", "backend": "minio" })),
    ..DaemonConfig::default()
});
```
