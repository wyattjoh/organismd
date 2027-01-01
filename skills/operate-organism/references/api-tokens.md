# API tokens

organismd keeps the TCP API's tokens itself, as SHA-256 hashes in `_organism/api-tokens.json`, and an operator mints them over the Unix socket ([ADR 0016](https://github.com/wyattjoh/organismd/blob/main/docs/adr/0016-scoped-api-tokens.md)). Each has a role:

```sh
organismctl token create --name shop-ci --stack Shop --stage prod      # deploy: one stack's stages
organismctl token create --name shop-ci --stack Shop --stage prod --stage 'pr-*' --allow create,delete
organismctl token create --name console --observer                     # read-only, for the console
organismctl token create --name laptop --admin [--expires 2027-10-13]  # everything
organismctl token list
organismctl token revoke ID
```

`create` prints the token's value alone on stdout, once. Revoking a token, or its expiry, refuses its next request and any still unfinished, and ends the event and log streams, KV and R2 downloads and exports of Durable Objects it has open, an import of them that hasn't begun to write, and the Stack leases it took, so another deploy can take the stage at once. A KV or R2 write already sent to the App still finishes. A **deploy** token's Scope is one Alchemy stack and its stages, each exact or a prefix ending in `*`: it reaches only Apps those stages manage (an App's `managedBy`, recorded by the deploy that created it), their State and Stack leases, and content-addressed Artifacts, and must present a Stack lease of its Scope on every request that changes an App. It creates, deletes or runs Operator commands (D1, KV and R2, and the export, import and discard of Durable Objects) only with `--allow create`, `delete` or `operator`, and `--app PATTERN` limits the names a create may take. With `operator` it can take its Apps down, since [an export](apps.md#export-a-classs-durable-objects) or [an import](apps.md#import-a-classs-durable-objects) stops the App, and overwrite their Durable Objects. Its `GET /status` lists only its Apps, and everything else, `/events` included, is 403. An **observer** reads status, events, and Apps' views and Workers. An **admin** token reaches everything. `ORGANISM_API_TOKEN` in organismd's environment, if set, is a break-glass admin token. An App no stack manages (created by an operator, or before leased creates) is an admin's alone; bind it to its stack with an admin's `alchemy deploy --adopt`. Until then a deploy that keeps its state in the Organism (`Organism.state()`) refuses to change or delete it, an admin's included; `organismctl` still can, and so can an admin's deploy that keeps its state elsewhere, which holds no Stack lease and whose Apps no stack ever manages. Give each repository's CI its own deploy token, and the console an observer token. Public hostnames are not limited per token yet (PRO-480).
