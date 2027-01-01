# Troubleshooting

Run `organismctl status` and read the daemon's log, `journalctl -u organism` on NixOS. An ellipsis (`…`) stands for a value that varies.

## The daemon does not start

### `bucket … is leased by another organismd (…) for …s more`

**Cause:** another daemon is using this bucket, or one crashed recently.

**Fix:** stop the other daemon, or wait for the time shown. Do not delete the lease.

### `read the Bucket lease: …`

**Cause:** the bucket is unreachable, or the address or keys are wrong.

**Fix:** check `bucket`, `endpoint`, `region` and the `AWS_*` keys in the [configuration](/docs/configuration).

### `read the secrets identity from …`

**Cause:** the daemon cannot use the identity file;<!-- agents --> the rest of the message says why. A file named by `secrets.identityFile` must be a regular file that belongs to the daemon's user and gives group and others no access. The systemd credential must be a regular file that belongs to root or the daemon's user and gives others no access. Either one must exist, be readable by the daemon and hold exactly one age identity.<!-- /agents -->

**Fix:** for `secrets.identityFile`, point it at the identity file itself, `chown` that file to the daemon's user, `chmod 600` it, and make sure the user can traverse its directory. For a credential, pass it with `LoadCredential=` or `LoadCredentialEncrypted=`, which set a safe owner and mode. If other users could read the file, treat the identity as [leaked](/docs/secrets#rotating-the-identity).

### `sandbox: this kernel has Landlock ABI …, but Instances need ABI 9 (Linux 7.1) or newer`

**Cause:** the kernel is too old for the [sandbox](/docs/security).

**Fix:** upgrade to Linux 7.1 or newer.

### `sandbox: Landlock is built but not enabled (EOPNOTSUPP)`

**Cause:** the kernel supports Landlock but did not turn it on at boot.

**Fix:** add `landlock` to the kernel's `lsm=` boot parameter.

### `workerd on PATH is version …, but organismd requires release …`

**Cause:** each organismd release needs one exact workerd release.

**Fix:** [install](/docs/install) the release named, and put it first on the daemon's `PATH`.

### `limits.mode is cgroup; delegate a cgroup v2 memory subtree or set limits.mode to none`

**Cause:** systemd has not given the daemon a cgroup, so it cannot limit memory.

**Fix:** use the unit settings from [install](/docs/install).

## A deploy fails

### `stack … stage … is being deployed by …; its Stack lease expires in …s unless renewed`

**Cause:** another deploy of this stage is running, or one crashed.

**Fix:** let it finish, or wait for the lease to expire, 60 seconds by default.

<!-- agents -->
### `portRange … has no free port block: other Apps hold or other processes bind every one`

**Cause:** each app needs a block of four free ports, and every block belongs to another app or has a port that another program uses.

**Fix:** widen `portRange` and restart the daemon, or free some ports.
<!-- /agents -->

### `wait for workerd candidate readiness: …`

**Cause:** the new version crashed or was not ready within `rollTimeoutSeconds`, 120 by default. The previous version is kept.

**Fix:** read the rest of the message, correct the worker's startup code, and deploy again.

### `workerd candidate exited (reason: oom)`

**Cause:** the new version passed its memory limit.

**Fix:** raise `memoryMb`. See [resources](/docs/resources).

### `D1 migrations for database …: apply …`

**Cause:** the named migration file failed. Files applied before it stay applied.

**Fix:** correct that file and deploy again. If the message says `its SQL may have run`, inspect the [database](/docs/d1) first.

<!-- agents -->
### `the old Instance could not be confirmed stopped, so no D1 migration ran; deploy again`

**Cause:** the daemon could not tell whether the app's old process had ended, so it did not touch the database.

**Fix:** deploy again.
<!-- /agents -->

### `Unable to get redacted value`

**Cause:** usually two copies of the `effect` package. One copy cannot read secrets made by the other.

**Fix:** run `bun why effect`, then use `overrides` to pin `effect` and `@effect/*` to the provider's version.

### `a valid bearer token is required`

**Cause:** the token is missing, wrong, expired or revoked.

**Fix:** create a new [API token](/docs/api-tokens).

## An app is unreachable

### `… is awaitingApproval; the Worker is deployed, but the tailnet hasn't approved this node to host the service`

**Cause:** the deploy worked, but Tailscale needs approval for the service.

**Fix:** approve it in the admin console, or set `autoApprovers` as shown in [Tailscale](/docs/tailscale).

<!-- agents -->
### An empty `403`

**Cause:** the worker's [access policy](/docs/tailscale#limit-who-can-reach-a-worker) does not admit the caller. It never admits public requests.

**Fix:** change the policy, or connect through your tailnet as an allowed user.
<!-- /agents -->

### `502` from a Tailscale address

**Cause:** the app's process is not answering.

**Fix:** check its health with `organismctl app show <app>`.

### `workerd Instance … failed its readiness probe for …s; killing it`

**Cause:** the app stopped answering, usually because a worker is in an endless loop or a long computation. The daemon [restarts it](/docs/resources#cpu).

**Fix:** correct the worker. If the work is legitimate, raise `unreadyRestartSeconds`, up to 60: workerd ends a blocked app after about 60 seconds itself.

### An app's stored data is in a layout organismd can't serve

**Cause:** another organismd release wrote or began to convert the app's data in a layout this one can't serve.

**Fix:** `organismctl status` names the layout; run an organismd release that knows it, since this one leaves the app stopped and its data untouched.

### `App … is converting its stored data to layout 2`

**Cause:** a newer workerd needs the app's data in another layout. The daemon converts it once and then starts the app.

**Fix:** wait. If it fails, `organismctl status` shows why.

### `App … stays stopped: an import of its … objects ended after at least … of …`

**Cause:** an import of Durable Objects failed while it was writing.

**Fix:** run the same import again, or [discard it](/docs/cli#if-an-import-fails).

## Every app stopped

### `…; killing every Instance`

**Cause:** the daemon lost the bucket's lease, because the bucket was unreachable or another daemon took over.

**Fix:** restore access to the bucket, or stop the other daemon. Then check that this one has restarted.
