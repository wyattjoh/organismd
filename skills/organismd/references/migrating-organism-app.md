# Migrate from `Organism.App`

`@wyattjoh/organism-alchemy` 0.5 removes `Organism.App`. Upgrade organismd first: it refuses the old App fields and Commit shape, but keeps serving every App created the old way, with its old Tailscale Services and public hostname, until that App's first new Commit. Then move each stack over, keeping its App's Prefix, data and Durable Objects:

1. Delete the `Organism.App` declaration, and return the Worker's own `url` (or read `Organism.attributesOf(worker)`) instead of the App's attributes.
2. Pin the old Primary Worker's `name` to the old App's name (`organismctl status` lists it), so it becomes the primary Worker of an App of that name. Leave its other Workers' names as they were; their script names were already their `workerName`s.
3. Move the App's props onto the Worker:

   | `Organism.App` prop | On the Worker |
   | --- | --- |
   | `name` | the primary Worker's `name` |
   | `memoryMb` | `organism: { memoryMb }` |
   | `env` | `organism: { nodeEnv }` |
   | `tailscale: { tags }` | `organism: { tailscale: { tags } }`, on each Worker with a service |
   | `public: { hostname }` | `domain: hostname` (`public: {}` used `<app>.<first domain>`: name it explicitly) |
   | `workerServices` | implicit: every Worker with `workersDev` on (the default) has a service named after its script; set `workersDev: false` on the ones that had none |

4. Review `alchemy plan --adopt` first, confirming the existing App name, Prefix and actual primary script stay unchanged. Then run `alchemy deploy --adopt`. The primary Worker finds the App owned by the old `Organism.App` resource and takes it over. Without `--adopt` the plan fails, naming the App and the flag.

The old provider could record a generated primary `workerName` and namespace identifiers even though organismd actually deployed that primary under the App's name. Pinning it to that App name preserves its existing script and Durable Objects; it is not an ordinary rename. Provider releases 0.5.0 and 0.6.0 incorrectly refuse this case: use a release containing the legacy-primary compatibility fix before migrating such a stack. The fix permits the mismatch only when the same stack/stage's persisted Worker identity and exactly one legacy App row prove that its primary references that old Worker name and its recorded App name equals the new valid pin. Planning and reconcile both check the evidence. A cohost, wrong App, missing or ambiguous evidence, or an already-migrated Worker receives no exception. Stop on a refusal; do not delete or fabricate state to bypass it.

The same deploy drops the `Organism.App` row from the stack's state without touching its App: the package keeps a provider for such rows that never deletes an App, since the row goes because the package removed the resource, not because you chose to delete the App. If no Worker took the App over, the deploy warns, naming it; adopt it later, or delete it with `organismctl app delete <name>` once its data is no longer needed.

A Worker Service the old App named differently from its Worker's script name now goes by the script name.

Known gaps in 0.5 (see ADR 0013):

- A routed Worker with assets serves them first and ignores `runWorkerFirst`.
- A routed asset-only Worker ignores its bindings at runtime.
- The 5-minute wait for a root of a multi-root App that never arrives is untested.
- An interrupted destroy can leave an App behind.
- A Worker that doesn't Commit its App (a callee, or a root a deploy leaves unchanged) records the App's Version and port as of before that deploy's Commit; its `url` is current.
- Ordinary changes to a deployed Worker's pinned `name` are now refused in both planning and reconcile to avoid stranding Durable Object data. Only the proven legacy-primary alias correction described above is allowed.
