<picture>
  <source media="(prefers-color-scheme: dark)" srcset="website/public/brand/organism-on-dark.svg">
  <img src="website/public/brand/organism.svg" alt="The Organism mascot: a round purple cell with one large eye" width="160">
</picture>

# Organism

Run many Cloudflare Workers apps side by side on one host you own. Organism is a daemon (`organismd`), a CLI (`organismctl`) and an [Alchemy](https://alchemy.run) provider, built on [workerd](https://github.com/cloudflare/workerd).

It supports Workers, Durable Objects, KV, D1, R2, Queues, Cron Triggers, static assets and service bindings. Containers are not supported yet.

## Install

You need x86_64 Linux 7.1 or newer, [Nix](https://nixos.org/download) and an S3 bucket.

```sh
nix profile install github:wyattjoh/organismd#organismctl github:wyattjoh/organismd#workerd
```

There is also a [NixOS module](docs/nix.md#nixos-service).

## Get started

1. Write `organism.jsonc`:

   ```jsonc
   {
     "bucket": "my-organism-bucket",
     "region": "us-east-1",
     "api": { "listen": "127.0.0.1:8081" },
     "budget": { "memoryMb": 4096 },
     // Simplest to start with. See docs/operating.md before you rely on it.
     "storageCredentials": { "mode": "shared" },
     "limits": { "mode": "none" },
   }
   ```

2. Start the daemon, with your bucket's credentials in the environment:

   ```sh
   export AWS_ACCESS_KEY_ID=... AWS_SECRET_ACCESS_KEY=...
   organismctl daemon --config organism.jsonc
   ```

3. In your app, run `bun add @wyattjoh/organism-alchemy`, and use `Organism.providers()` and `Organism.state()` in `alchemy.run.ts`.

4. Create a token on the host, then save it in your Alchemy profile with the API address, `http://127.0.0.1:8081`. You only do this once per machine:

   ```sh
   organismctl token create --name laptop --admin
   bunx --bun alchemy profile edit --add Organism
   ```

5. Deploy:

   ```sh
   bunx --bun alchemy deploy --stage prod
   ```

## Documentation

- [Deploy an app](docs/deploying.md)
- [Operate a host](docs/operating.md): configuration, tokens, storage credentials, sandbox, backups
- [Tailscale and public hostnames](docs/networking.md)
- [How it works](docs/architecture.md), the [vocabulary](CONTEXT.md) and the [decisions](docs/adr/)
- [Contributing](docs/contributing.md)

Using a coding agent? Point it at [`skills/`](skills/).

## License

[MIT](LICENSE)
