# Operate an Organism

The website has the full guide: [install a host](https://organismd.dev/docs/install), then [configuration](https://organismd.dev/docs/configuration), [API tokens](https://organismd.dev/docs/api-tokens), [memory limits](https://organismd.dev/docs/resources), [backups and upgrades](https://organismd.dev/docs/maintenance) and [troubleshooting](https://organismd.dev/docs/troubleshooting). This page is the short version. The [`operate-organism` skill](../skills/operate-organism/SKILL.md) holds every detail, for agents and for anyone who needs it.

## Run it from this repository

You need an S3 bucket that supports conditional writes and strongly consistent listing, such as AWS S3 or SeaweedFS. Create `organism.jsonc`:

```jsonc
{
  "bucket": "my-organism-bucket",
  "region": "us-east-1",
  "api": { "listen": "127.0.0.1:8081" },
  "budget": { "memoryMb": 4096 },
  "secrets": { "identityFile": "/run/secrets/organism-identity" },
  "storageCredentials": { "mode": "prefix", "backend": "aws" },
}
```

```sh
devenv shell
export AWS_ACCESS_KEY_ID=... AWS_SECRET_ACCESS_KEY=...
cargo run -- daemon --config organism.jsonc
```

- **Kernel:** the sandbox needs Linux 7.1 or newer. Elsewhere, including macOS, set `"sandbox": { "mode": "none" }` for development.
- **Memory limits** need a delegated cgroup. From a shell, set `"limits": { "mode": "none" }`.
- **Storage credentials:** a new Organism must choose `prefix`, `bucketPerApp` or `shared`. [The skill's reference](../skills/operate-organism/references/storage-credentials.md) lists the permissions each store needs.
- **Secrets identity:** create it with `age-keygen`, mode 0600, and back it up. Without it, sealed secrets and the copies of App machines are lost.

## Everyday commands

Run these on the host. They use organismd's Unix socket, which gives full access. `d1` and `do` also work [from another machine](https://organismd.dev/docs/cli#from-another-machine).

```sh
organismctl status
organismctl app show shop
organismctl app update shop --memory-mb 512
organismctl app rotate-storage-credentials shop
organismctl token create --name shop-ci --stack Shop --stage prod
organismctl token revoke ID
organismctl d1 shop execute orders --command 'select count(*) from orders'
organismctl kv shop list cache --prefix images/
organismctl r2 shop get photos images/original > original.jpg
organismctl do shop export Room --out rooms.ndjson   # stops the App meanwhile
organismctl do shop import Room rooms.ndjson --check # changes nothing
organismctl do shop import Room rooms.ndjson         # stops the App meanwhile
```

Changing an App's memory or request recording starts a new Instance beside the old one and switches once it is ready. To restart an App by hand, change its memory limit.

organismd [counts each App's requests](https://organismd.dev/docs/observability#request-metrics), which costs an App some CPU, latency, throughput and memory. An App near its memory limit or serving very many small requests may want it off: `organismctl app update shop --record-requests off`. The next deploy that changes the App puts back the value the stack declares, on when it declares none, so set `organism: { recordRequests: false }` in the stack too.

`organismctl app errors shop` lists an App's errors by type with their messages. Cleaning the messages is best effort: a bare word, such as a user name, can stay, so only admins can read them.

**`organismctl do` [exports a class's Durable Objects](https://organismd.dev/docs/cli#do), and the App is down for the whole export.** A slow connection makes that longer. The file holds the App's data unencrypted.

**`import` [writes such a file into a class](https://organismd.dev/docs/cli#import), and the App is down for the whole import.** organismd checks the whole file before it stops the App. Until it begins to write, Ctrl-C cancels. After that organismd finishes the import without you, and starts the App.

**If an import fails while it writes, the App stays stopped,** also when a repeat is cancelled, and `organismctl app show shop` says why. Run the same import again, or give it up with `organismctl do shop discard`. If it needs more memory, raise `--memory-mb` first.

Before you go back to an older organismd, finish any import or export: a release without these commands skips an App that is marked for one, and neither starts nor lists it.

**`organismctl app delete` removes the App and all its data.** There is no undo.

## Back up

Copy the whole bucket, the secrets identity and the config, and keep the identity apart from the bucket copy. Never put a lifecycle or expiry rule on the bucket, except one that aborts incomplete multipart uploads.
