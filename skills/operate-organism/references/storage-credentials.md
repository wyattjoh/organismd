# Scope storage credentials

In `shared` mode every App's Instances hold organismd's own bucket credentials, which reach every other App's Prefix and organismd's state under `_organism/`. A fresh install has to choose a mode: while `storageCredentials` is unset and the Registry holds no live App, organismd refuses to start (`storageCredentials: unset on an Organism with no Apps yet; …`), naming the choices. An existing Organism, one with Apps, that leaves it unset keeps running in `shared` mode, as before, and organismd logs a warning at startup; set `"mode": "shared"` to keep that deliberately and silence the warning. On MinIO, AWS S3 and SeaweedFS, `prefix` mode gives each App credentials of its own that reach only its Prefix:

```jsonc
"storageCredentials": {
  "mode": "prefix", // or "shared", or "bucketPerApp" (below)
  "backend": "minio", // or "aws" or "seaweedfs"; "r2" with "bucketPerApp"
  // Optional: the admin identity that issues them. Unset, organismd uses its
  // own AWS_* credentials. The secret lives only in a 0600 file.
  "adminAccessKeyId": "organism-admin",
  "adminSecretKeyFile": "/run/secrets/organism-minio-admin"
}
```

Before an App's first Instance starts, organismd creates a MinIO user and canned policy for it through MinIO's admin API (both named `organism-<16 hex>` from the Organism's id and the App's name), granting `s3:GetObject`, `s3:PutObject`, `s3:DeleteObject` and `s3:AbortMultipartUpload` on `<bucket>/<app>/*` and `s3:ListBucket` on the bucket only for the `<app>/*` prefix. It then proves the key: it must write, read, list and delete inside the Prefix, and be refused writing `_organism/`, a sibling Prefix and the bucket root, reading and deleting under `_organism/` and a sibling Prefix, and listing the whole bucket, a sibling Prefix and `_organism/`. An App whose key fails is not created (or, when an existing Organism switches to `prefix`, stays on organismd's own credentials, below), and the key is removed again. organismd stores the key encrypted to the secrets identity in the App's secrets namespace (`_organism/secrets/<app>/<created>/storage-credentials.age`), so a restart or a new lease holder reuses it; `prefix` mode therefore needs the `secrets` section. Deleting an App removes its user and policy after its Prefix; should MinIO refuse, the delete fails and is retried with the App's cleanup backoff, and the stored key goes only once the key is revoked. See [ADR 0015](https://github.com/wyattjoh/organismd/blob/main/docs/adr/0015-per-app-storage-credentials.md). The admin identity needs MinIO's `admin:CreateUser`, `admin:DeleteUser`, `admin:CreatePolicy`, `admin:DeletePolicy` and `admin:AttachUserOrGroupPolicy`.

As it starts in `prefix` or `bucketPerApp` mode, after it takes the Bucket lease and before it restores any App, organismd checks the admin identity: it issues, probes and revokes throwaway credentials under the name `organism.startup-check`, which no App can have (an App name holds only lowercase letters, digits and dashes), and on R2 removes their bucket too. If any step fails it refuses to start, naming the store and the step, such as `storageCredentials: the startup check failed to issue throwaway storage credentials on MinIO at http://…`.

To replace an App's key, say after a suspected leak, run `organismctl app rotate-storage-credentials APP_NAME` (`POST /apps/{name}/storage-credentials/rotate`): organismd issues and proves a second key beside the App's, stores it, signs the Instance's cluster requests with it from then on and replaces the running Instance's credentials file, which its R2 proxy rereads (so there is no Roll or restart and the PID and generation stay), and revokes the old key once the Instance is confirmed on the new one. If organismd stops mid-rotation, its next start finishes it. The second key is, on MinIO, a second user, `organism-<16 hex>-1`, under the same policy (each rotation alternates between the two); on AWS and SeaweedFS, a second access key of the App's user (on AWS, any third key a rotation cut short left is deleted first, since a user holds at most two); and on R2, a second token of the App's name. A swap that fails leaves the App, and the stored key, on the old one, and revokes the new. An App left on organismd's own credentials by a failed switch from `shared` (below) is issued a key of its own instead, and organismd's own simply stop being used. A rotation in `shared` mode is refused (409).

`GET /status` reports the mode and backend as `storageCredentials` (`{"mode": "prefix", "backend": "minio"}`), and `organismctl status` prints them (`Storage credentials: prefix (minio)`). Each App's view (`GET /apps/{name}`, `/status`, `/events`) reports `storageCredentials`: `state` is `shared` in `shared` mode, else `pending` before the App's key is issued, `issued` once it holds it, `revoking` while its delete revokes it, and `error` when issuing failed, with the last error as `error`; `organismctl app show` prints `STORAGE CREDENTIALS` and `STORAGE CREDENTIALS ERROR`, and `organismctl status` prints the error. Neither ever reports a key, a secret or an access key id.

## Switch an existing Organism from `shared` to `prefix`

No data is copied: each App keeps its Prefix and its Durable Objects, and only the key its Instances hold changes.

1. Add the `secrets` section if the Organism has none, then the `storageCredentials` section above.
2. Restart organismd. As it restores the Apps, one at a time, it issues and proves each App's key and starts the App's Instance on it, so no App is down longer than any restart takes.
3. Read the log or `organismctl status`. An App whose key fails the probe logs `App <name> stays on organismd's own storage credentials: <why>`, keeps serving on organismd's own credentials, and its key is removed again; status reports its storage credentials as `error` with that reason. The other Apps still move. Fix the cause, then rotate the App's credentials or restart organismd to move it.
4. Confirm each App holds its own key: `mc admin user list <alias>` lists one `organism-<16 hex>` user per App.

Switching back to `shared` hands every App organismd's own credentials again but removes no MinIO user; remove them with `mc admin user remove` and `mc admin policy remove`. Switching an Organism to `bucketPerApp` while any App has data in its Prefix is refused at startup (`storageCredentials.mode: bucketPerApp keeps each App in a bucket of its own, but Apps <names> keep their data in Prefixes of this Organism's bucket, and organismd can't copy a Prefix into a bucket yet`), since nothing copies a Prefix into a bucket of its own yet.

On AWS S3, set `"backend": "aws"` (no `endpoint` needed). For each App organismd creates an IAM user under the path `/organism/` (named `organism-<16 hex>` as on MinIO), gives it the same policy as an inline policy named `organism-prefix`, deletes any access key the user already has and creates a new one, all through IAM's global endpoint (`iam.amazonaws.com`). IAM takes a few seconds to honour a new key, so organismd repeats a failing probe for up to about 30 seconds before it gives up. Deleting an App deletes the user's access keys, its policy and the user. The admin identity needs this IAM policy, with your account id:

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Effect": "Allow",
      "Action": [
        "iam:CreateUser",
        "iam:DeleteUser",
        "iam:PutUserPolicy",
        "iam:DeleteUserPolicy",
        "iam:CreateAccessKey",
        "iam:DeleteAccessKey",
        "iam:ListAccessKeys"
      ],
      "Resource": "arn:aws:iam::<account>:user/organism/organism-*"
    }
  ]
}
```

`iam:PutUserPolicy` lets whoever holds the admin identity give those users any policy, so keep it confined to the `/organism/` path and out of every Instance's reach (organismd never hands it to a workerd process).

On SeaweedFS, set `"backend": "seaweedfs"` and point `endpoint` at the S3 gateway. organismd issues each App's key through the embedded IAM API on the S3 port: it deletes any earlier user of that name, then creates the user (`organism-<16 hex>`, as on MinIO), puts the same policy on it as the inline policy `organism-prefix`, and creates its access key; deleting the App deletes the policy and the user with its keys. SeaweedFS must be 4.32 or newer (older releases either refuse listing inside the Prefix or let the key list the whole bucket, so the probe fails every create), and the gateway must run with `-s3.iam.readOnly=false` (`weed s3` or `weed server -s3`; the default `true` refuses every IAM write). The admin identity needs the `Admin` action in the gateway's `-s3.config`. To move an existing Organism over, check the version with `weed version`, upgrade if needed, add the flag, restart SeaweedFS, set `storageCredentials`, and restart organismd.

Cloudflare R2 can't confine a key to a prefix, so on R2 use `bucketPerApp`, which gives each App a bucket of its own and an API token that reaches only that bucket's objects:

```jsonc
"storageCredentials": {
  "mode": "bucketPerApp",
  "backend": "r2",
  "accountId": "<your Cloudflare account id>",
  // A 0600 file holding a Cloudflare API token with "Workers R2 Storage
  // Write" and "Account API Tokens Write" on the account.
  "apiTokenFile": "/run/secrets/organism-cloudflare-api-token"
}
```

organismd's own `AWS_*` credentials (an R2 token's S3 credentials, with `endpoint` `https://<account id>.r2.cloudflarestorage.com` and `region` `auto`) must reach every bucket of the account, since organismd reads and deletes each App's bucket. Each App's bucket and token are named `organism-<16 hex>`; the App's Prefix lives in it under the App's name, and `_organism/` stays in organismd's bucket. The key is proved as in `prefix` mode: inside its bucket it must reach the Prefix, and in organismd's bucket it must be refused. A new bucket can take a moment to appear, or to be made again just after a delete, so organismd waits up to about 30 seconds for it, then fails naming `NoSuchBucket`. Deleting an App deletes its token, then empties and deletes its bucket; a bucket that is already gone doesn't hold the delete up. Use `bucketPerApp` only for a new Organism: switching one that has Apps would strand their data in organismd's bucket.
