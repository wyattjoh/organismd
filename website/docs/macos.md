# macOS for development

The daemon runs on Apple silicon Macs without confinement or memory limits. There is no package, so build it from a checkout with Rust and the Cap'n Proto compiler:

```sh
npm install --prefix .workerd "@cloudflare/workerd-darwin-arm64@$(cat src/workerd-version)"
export PATH="$PWD/.workerd/node_modules/@cloudflare/workerd-darwin-arm64/bin:$PATH"
export AWS_ACCESS_KEY_ID=... AWS_SECRET_ACCESS_KEY=...
cargo run -- daemon --config organism.jsonc
```

The config must turn off both Linux features:

```jsonc
{
  "bucket": "my-dev-bucket",
  "api": { "listen": "127.0.0.1:8081" },
  "budget": { "memoryMb": 2048 },
  "storageCredentials": { "mode": "shared" },
  "sandbox": { "mode": "none" },
  "limits": { "mode": "none" }
}
```

If the daemon is killed outright on macOS, look for `workerd` and `tailscaled` processes it left running, and stop them before you start it again.
