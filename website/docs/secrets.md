# Secrets

You declare secrets in your Alchemy stack, and a worker reads them from `env`, as it does on Cloudflare. Organism encrypts them before writing them to the bucket.

## Declare a secret

Wrap the value in `Redacted`:

```ts
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Redacted from "effect/Redacted";

const api = yield* Cloudflare.Worker("Api", {
  main: "./worker.ts",
  env: {
    API_KEY: Redacted.make(process.env.API_KEY!),
    GREETING: "hello",
  },
});
```

Secret text and secret keys (raw or JWK) are supported. Redacted values are not passed to website builds, even under a name with a public prefix.

> A plain string is not a secret. `GREETING` above is stored unencrypted, and observer tokens can read it. A JSON value that is not wrapped in `Redacted` stays readable in Alchemy's state. Wrap anything sensitive.

The deploy sends secrets to the Organism API, whose own listener is plain HTTP. Use HTTPS or a private network.

## The secrets identity

Organism encrypts with one [age](https://age-encryption.org) key pair, called the secrets identity. Create it once, as root, with `age-keygen` from the age package (`nix shell nixpkgs#age`):

```sh
install -d -m 700 /etc/organism
(umask 077 && age-keygen -o /etc/organism/identity)
```

```jsonc
{ "secrets": { "identityFile": "/etc/organism/identity" } }
```

The daemon checks the file before it reads it, and refuses to start unless it is a regular file, owned by the daemon's user, that gives group and others no access (mode `600` or `400`). The commands above leave it owned by root, so if the daemon runs as another user, give that user the file, and let it into the directory:

```sh
chown organism /etc/organism /etc/organism/identity
chmod 600 /etc/organism/identity
```

<!-- agents -->
Those commands are for the dedicated `/etc/organism` directory. Before you upgrade a daemon whose `secrets.identityFile` is more open than this, or owned by someone else, change only the file, or the daemon will not start:

```sh
chown organism /path/to/identity
chmod 600 /path/to/identity
```

Use your daemon's user and your file's path, and make sure that user can traverse the file's directory. This applies only to `secrets.identityFile`, not to a file that `LoadCredential=` reads. If your `identityFile` names a file in systemd's credential directory, set `"secrets": {}` instead, or the daemon will refuse it.
<!-- /agents -->

Under systemd, you can set `"secrets": {}` and provide a credential named `organism-secrets-identity` instead. The file that `LoadCredential=` reads can stay owned by root.<!-- agents --> The credential systemd makes from it must be a regular file, owned by root or the daemon's user, that gives others no access; group access is allowed.<!-- /agents --><!-- agents --> The daemon refuses to start if the key is in the `ORGANISM_SECRETS_IDENTITY` environment variable.<!-- /agents -->

The identity also protects redacted Alchemy state and, in the scoped [storage credential modes](/docs/security#storage-credentials), each app's storage key. It also encrypts the copies of [app machines](/docs/tailscale#app-machines) in your bucket. Without one, Organism refuses a deploy that carries secrets. It never falls back to plaintext.

### Back it up

Keep a copy of the identity somewhere other than the host and the bucket. **If you lose it, nothing can decrypt the stored secrets.** Apps with secrets or their own storage keys cannot start again, and Alchemy cannot deploy the stacks that hold redacted values. A bucket backup alone is not enough to recover.

## Who can see a value

| Who | Can they read it? |
| --- | --- |
| The worker, and code that takes over its process | Yes |
| The daemon and root on the host | Yes |
| An admin API token, or the daemon's Unix socket | Yes |
| A deploy token | Yes, for the stack and stages in its scope |
| An observer token | No, unless the worker itself exposes it |
| Someone with only a copy of the bucket | No, for values that were encrypted |
| Someone with the bucket and the identity | Yes |

`alchemy state read` masks secret values unless you pass `--reveal`. `alchemy plan --detailed` can print secret key material, so do not run it in shared CI logs for a stack that declares secret keys.

## Rotate a secret

Change the value and deploy again:

```sh
API_KEY="$NEW_KEY" bunx --bun alchemy deploy --stage prod
```

The old version may serve requests with the old value until the deploy finishes, and keeps using it if the deploy fails. Keep both values valid at the provider until the deploy succeeds, and then revoke the old one. Backups may still hold the old value in encrypted form.

Storage keys are separate. Rotate one with `organismctl app rotate-storage-credentials shop`.

## Rotating the identity

> There is no supported way to move an existing Organism to a new identity. Replacing the file makes everything encrypted under the old key unreadable.

If the identity leaks and the attacker may also have read the bucket, rotate every secret and storage key it protected. New values are still encrypted to the same identity, so this only limits the damage.

## After upgrading an old installation

Early releases stored redacted state in plaintext. A daemon with an identity encrypts those values in the background, and `organismctl status` shows the progress. Rotate each secret that `organismctl status --json` lists under `stateReseal.rotate`, because older bucket backups may still hold the plaintext.
