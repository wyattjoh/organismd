---
status: accepted
---

# Workers tag their console output with their script name

Workerd's console output does not identify the Worker's script. The Alchemy Entry wrapper tags each code Worker's own console output before its modules evaluate. The wrapper has no other runtime behavior: it re-exports Alchemy's generated entry unchanged. The App Config supplies native bindings, the Assets service and cron dispatch (ADRs [0023](0023-stock-workerd-in-cluster-mode.md) and [0027](0027-commit-rolls-the-app-config.md)).

_Amended by [ADR 0023](0023-stock-workerd-in-cluster-mode.md) (2026-12-14): under stock workerd the wrapper only applies this console tag. It no longer fetches secrets or builds an env view ([ADR 0028](0028-secrets-are-bindings-in-the-app-config.md)), wraps Durable Objects, or fans out crons. Ingesting tagged lines from workerd's output is open (INFRA-483)._

## Tag format

The wrapper prefixes every line passed to the original workerd `console.debug`, `console.error`, `console.info`, `console.log` or `console.warn` method:

```
message = tag text
tag     = "[organism:" script "] "
script  = 1 to 63 bytes matching [a-z0-9]([a-z0-9-]*[a-z0-9])?
text    = the rest of the line, possibly empty
```

Arguments are rendered as strings, Error stacks, or JSON (falling back to string conversion). Each newline-delimited line is a separate call to the original console method. Other methods and raw process output are not wrapped. The script name is fixed at build time and contributes to the Artifact digest. The daemon's generated router and asset-only Workers have no tagged user code. A parser must verify that the tag names an actual member of the App before attributing the line.

## Considered Options

- **Tag only some Workers.** Leaves the other Workers' logs anonymous.
- **One call per multi-line message.** Leaves continuation lines without their script tag.
- **Read the script name at runtime.** Introduces another binding; the script name is already known to the provider when it builds the entry.

## Consequences

A tag is in-band: an App's Worker can print another member's tag. All members share a trust boundary (ADR [0019](0019-app-workers-share-one-trust-boundary.md)), so this is accepted.
