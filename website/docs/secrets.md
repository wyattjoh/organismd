# Secrets

A worker reads its secrets from `env`, as it does on Cloudflare. You declare them in your Alchemy stack, Organism encrypts them before writing them to the bucket, and workerd receives them when the app starts. There is no separate secret store or command for setting a secret.

## Declare a secret

Wrap the value in `Redacted`. That marks it as secret to both Alchemy and Organism.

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

```ts
export default {
  fetch(request: Request, env: { API_KEY: string }) {
    return fetch("https://api.example.com/items", {
      headers: { Authorization: `Bearer ${env.API_KEY}` },
    });
  },
};
```

Secrets are ordinary workerd bindings, so a Durable Object can read them in its constructor. Secret text and secret keys (raw or JWK) are supported.

> A plain string is not a secret. `GREETING` above is stored unencrypted with the worker's configuration, and observer tokens can read it. Structured JSON values reach the worker through the encrypted path, but a copy that is not wrapped in `Redacted` stays readable in Alchemy's state. Wrap anything sensitive.

Redacted values are not passed to website builds, even under a name with a public prefix.

## How a value travels

1. Alchemy resolves the value on your machine or in CI.
2. The deploy sends it to the Organism API with the rest of the commit. Use HTTPS or a private network, because the daemon's own TCP listener is plain HTTP.
3. The daemon encrypts all of the app's secrets as one new set and writes it to the bucket.
4. The daemon starts a new instance and writes its configuration, including the decrypted values, to workerd's standard input.
5. When the new version is accepted, the app's record points at the new set. The old set is deleted after the old instance stops.

Values are not written to a configuration file, put in the process environment, or included in the uploaded worker code. The app's version is calculated with secret values blanked out, so it reveals nothing about them.

If a deploy fails, the previous version keeps its own set. The daemon can still restart it with the old values. See [Deploys](/docs/deploys).

## The secrets identity

Encryption uses [age](https://age-encryption.org) with one X25519 key pair, called the secrets identity. Create it once:

```sh
install -d -m 700 /etc/organism
(umask 077 && age-keygen -o /etc/organism/identity)
```

```jsonc
{ "secrets": { "identityFile": "/etc/organism/identity" } }
```

The file must be readable by the daemon's user and should be readable by nobody else. The daemon does not check its mode for you. Under systemd, set `"secrets": {}` and provide a credential named `organism-secrets-identity` instead. The daemon refuses to start if the key is in the `ORGANISM_SECRETS_IDENTITY` environment variable.

The same identity protects three things in the bucket:

- Each app's set of secrets.
- Redacted values in [Alchemy state](/docs/state-and-recovery).
- Each app's storage key, in the scoped [storage credential modes](/docs/security).

Each encrypted value records where it belongs. The daemon refuses one that was copied to another app, stack, stage or field. This does not detect an older value put back in the same place.

Without an identity, Organism refuses a deploy that carries secrets and refuses state that holds redacted values. It does not fall back to storing plaintext.

### Back it up

Keep a copy of the identity somewhere other than the bucket. If you lose it, nothing can decrypt the stored secrets. Apps with secrets or their own storage keys cannot start again, and Alchemy cannot read or deploy the stacks that hold redacted values. A bucket backup alone is not enough to recover.

## Who can see a value

| Who | Can they read it? |
| --- | --- |
| The worker, and code that takes over its process | Yes |
| The daemon and root on the host | Yes |
| An admin API token, or the daemon's Unix socket | Yes, through the state API |
| A deploy token | Yes, for the stack and stages in its scope |
| An observer token | No, unless the worker itself exposes it |
| Someone with only a copy of the bucket | No, for values that were sealed |
| Someone with the bucket and the identity | Yes |

Alchemy needs to read back the state it wrote, so the state API returns decrypted values. Treat a deploy token as access to the secrets of the stages it covers.

Two other places need care:

- `alchemy state read` masks secret values by default, but its `--reveal` option prints them.
- `alchemy plan --detailed` can print secret key material. Do not run it in shared CI logs for a stack that declares secret keys.

A worker can also leak its own secrets in a response or an outbound request. Encryption at rest cannot prevent that.

## Rotate a secret

Change the value at its source and deploy again:

```sh
API_KEY="$NEW_KEY" bunx --bun alchemy deploy --stage prod
```

Organism writes a new set and rolls the app onto it. During the roll, the old instance may still serve requests with the old value, so keep both values valid at the provider until the deploy finishes. Then revoke the old one.

Backups may still contain the old encrypted set. Revoking the value at the provider is what makes it useless.

Storage keys are separate. Rotate one with `organismctl app rotate-storage-credentials shop`, which does not restart the app.

## Rotating the identity

Organism has no command to rotate the secrets identity. It reads exactly one, and it cannot re-encrypt existing data to another. Replacing the file makes everything sealed under the old key unreadable.

If the identity leaks and the attacker may also have read the bucket, rotate every secret and storage key it protected. That limits the damage from the leaked values, but new values are still sealed to the same identity. There is currently no supported way to move an existing Organism to a new identity.

## After upgrading an old installation

Early releases stored redacted state in plaintext. When a daemon with an identity starts, it seals those older values in the background. `organismctl status` shows the progress, and `organismctl status --json` lists the names of affected secrets under `stateReseal.rotate`. Rotate each one, because older bucket backups may still hold the plaintext.
