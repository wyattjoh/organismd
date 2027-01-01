# API tokens

API tokens decide who can deploy apps, read status and change data over the network. They do not control who can visit your apps. For that, see [Limit who can reach a worker](/docs/tailscale#limit-who-can-reach-a-worker).

| Role | Can do |
| --- | --- |
| Admin | Everything, including managing tokens |
| Observer | Read status, events, app details, worker configurations and logs |
| Deploy | Deploy and read the apps and state of one Alchemy stack, for the stages you name |

## The API address

`organismctl` uses a Unix socket that needs no token, so anyone who can open it is an admin. Alchemy, CI, the console and remote `organismctl d1` and `do` use a TCP listener, which needs a token and is off until you set `api.listen`:

```jsonc
{ "api": { "listen": "127.0.0.1:8081" } }
```

The listener does not provide TLS, so keep it on loopback or a private network. [Tailscale](/docs/tailscale) can serve it over HTTPS at `https://<apiService>.your-tailnet.ts.net` if you set `tailscale.apiService`.

The [sandbox](/docs/security) stops apps from connecting to the listener's port unless you name them in `sandbox.apiApps`.<!-- agents --> An app may still reach the API through a proxy on another port. It needs a token either way.<!-- /agents -->

To run [`organismctl d1` or `do`](/docs/cli#from-another-machine) from another machine, set `ORGANISM_URL` to this address and `ORGANISM_API_TOKEN` to an admin token, or a deploy token with `operator`.

## Create and revoke tokens

Run these on the host:

```sh
organismctl token create --name laptop --admin
organismctl token create --name console --observer
organismctl token create --name shop-ci --stack Shop --stage prod
organismctl token list
organismctl token revoke 0123456789abcdef
```

The token is printed once. Tokens do not expire unless you add `--expires 2027-06-30`, which stops one from working at the start of that day in UTC.

Revoking a token takes effect at once, and so does its expiry.<!-- agents --> Requests it already started end too: event and log streams, KV and R2 downloads, exports of Durable Objects, imports that have not begun to write, and changes that have not finished. A deploy that runs with it stops, and the lease it took on its stack and stage is released, so another deploy can start. A change that was already recorded stays, and a KV or R2 write already sent to the app still finishes.<!-- /agents -->

An observer cannot read encrypted [secrets](/docs/secrets), but it can read plain worker variables and an app's `env` settings. Do not put sensitive values there.

You can also set `ORGANISM_API_TOKEN` in the daemon's environment as a recovery admin token.<!-- agents --> It does not appear in `token list`, and removing it requires a restart. Leave it unset if you do not need it.<!-- /agents -->

## Let a stack create its own token

A worker that reads the Organism API needs an observer token. Declare one in the stack, and you never have to create or store it yourself:

```ts
import * as Organism from "@wyattjoh/organism-alchemy";

const token = yield* Organism.ApiToken("Token", { role: "observer" });
// In the worker's env: { ORGANISM_API_TOKEN: token.value }
```

The first deploy creates the token, so it needs an admin token, and an Organism with a [secrets identity](/docs/secrets#the-secrets-identity). Later deploys reuse it, and a deploy token is enough for them. Destroying the stack revokes it, which needs an admin token again.

To replace the token, revoke it with `organismctl token revoke` and deploy with an admin token.<!-- agents --> A deploy with a deploy token cannot see that it was revoked, and keeps the old one.<!-- /agents -->

## Deploy token scopes

A deploy token belongs to one stack and one or more stages. A stage is an exact name or a prefix ending in `*`:

```sh
organismctl token create --name shop-ci \
  --stack Shop --stage prod --stage 'pr-*' \
  --app 'shop*' --allow create,delete
```

By default it can only update apps that already exist. `--allow` adds capabilities:

| Capability | Adds |
| --- | --- |
| `create` | Create apps |
| `delete` | Delete apps and their data |
| `operator` | Read and write D1, KV and R2 data through the management API, and [export, import and discard Durable Objects](/docs/cli#do) |

**A token with `operator` can take its apps down**, because an app is stopped while its Durable Objects are exported or imported. It can also overwrite them.

`--app` limits the names a token may use when it creates an app. It does not limit which existing apps it can reach. That depends on the stack and stage that manage each app. Only an admin can reach an app that no stack manages.

### What a scope does not limit

- A deploy token can read the secrets in its own stages' state.
- It can deploy any code to its apps, and that code runs with the app's data and secrets.
- It can claim any free public hostname under the Organism's configured domains.
- With `create` and no `--app`, it can take any free app name.

## Tokens in CI

Give each repository its own token. A first deploy needs `create`; after that, you can switch to a token without it. Preview stages usually need both `create` and `delete`.

```yaml
- run: bunx --bun alchemy deploy --stage prod --yes
  env:
    ORGANISM_URL: https://organism-api.your-tailnet.ts.net
    ORGANISM_API_TOKEN: ${{ secrets.ORGANISM_API_TOKEN }}
```

The runner must be able to reach that address. Do not expose production tokens to jobs that run code from untrusted pull requests.
