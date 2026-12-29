# API tokens

API tokens decide who can manage Organism over the network: deploy apps, read status and change data. There are three kinds. An admin token can do everything, a deploy token is limited to one Alchemy stack, and an observer token can only read.

Tokens do not control who can visit your apps. For that, see [Limit who can reach a worker](/docs/tailscale#limit-who-can-reach-a-worker).

## The API address

The daemon serves its API in two places. The Unix socket is for `organismctl` on the host. It is readable only by the daemon's user, and every request on it has admin rights. The TCP listener is for Alchemy, CI and the console. It is off until you set `api.listen`, and every request on it needs a bearer token.

```jsonc
{ "api": { "listen": "127.0.0.1:8081" } }
```

The TCP listener does not provide TLS. Keep it on loopback or a private network. [Tailscale](/docs/tailscale) can serve it over HTTPS with `tailscale.apiService`. The address is then `https://<apiService>.your-tailnet.ts.net`.

With the default [sandbox](/docs/security), apps cannot connect to the listener's port unless you name them in `sandbox.apiApps`. Those apps still need a token. The rule covers that port only, so an app may still reach the API through a proxy on another port. Such a request also needs a token.

## Token roles

| Role | Can do |
| --- | --- |
| Admin | Everything, including managing tokens |
| Observer | Read status, events, app details, worker configurations and logs |
| Deploy | Deploy and read the apps and state of one Alchemy stack, for the stages you name |

## Create and revoke tokens

Create tokens on the host:

```sh
organismctl token create --name laptop --admin
organismctl token create --name console --observer
organismctl token create --name shop-ci --stack Shop --stage prod
```

The token is printed once. Organism stores only its SHA-256 hash. List and revoke tokens by ID:

```sh
organismctl token list
organismctl token revoke 0123456789abcdef
```

A revoked token stops working when the command succeeds. Tokens do not expire by default. Add `--expires 2027-06-30` to stop one from working at the start of that day in UTC.

An observer cannot read encrypted secrets, but it can read plain worker variables and an app's `env` settings. Do not put sensitive values there. See [Secrets](/docs/secrets).

You can also set `ORGANISM_API_TOKEN` in the daemon's environment as a recovery admin token. It does not appear in `token list`, and removing it requires a restart. Leave it unset if you do not need it.

## Deploy token scopes

A deploy token belongs to exactly one stack and one or more stages. A stage is an exact name or a prefix ending in `*`:

```sh
organismctl token create --name shop-ci \
  --stack Shop --stage prod --stage 'pr-*' \
  --app 'shop*' --allow create,delete
```

By default a deploy token can update apps that already exist, but it cannot create or delete them. `--allow` adds capabilities:

| Capability | Adds |
| --- | --- |
| `create` | Create apps |
| `delete` | Delete apps and their data |
| `operator` | Read and write D1, KV and R2 data through the management API |

`--app` limits the names a token may use when it creates an app. It does not limit which existing apps it can reach. That is decided by the stack and stage that manage each app.

Every change to an app must also hold the stack's lease, which Alchemy acquires for you. This ties the change to the token's scope and prevents two deploys from changing one stage at the same time. An app that no stack manages is reachable only by an admin.

### What a scope does not limit

- A deploy token can read the secrets in its own stages' state.
- It can deploy any code to its apps, and that code runs with the app's data and secrets.
- It can claim any free public hostname under the Organism's configured domains.
- With `create` and no `--app`, it can take any free app name.

## Tokens in CI

Give each repository its own token. A first deploy needs `create`. After that, you can replace the token with one that has no extra capabilities. Preview stages usually need both `create` and `delete`.

Set both variables in CI:

```yaml
- run: bunx --bun alchemy deploy --stage prod --yes
  env:
    ORGANISM_URL: https://organism-api.your-tailnet.ts.net
    ORGANISM_API_TOKEN: ${{ secrets.ORGANISM_API_TOKEN }}
```

The runner must be able to reach that address. Do not expose production tokens to jobs that run code from untrusted pull requests.
