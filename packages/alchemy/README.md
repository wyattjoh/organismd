# Organism Alchemy provider

`@wyattjoh/organism-alchemy` supplies Alchemy providers and state for deploying Workers to organismd. It is published as TypeScript source for Bun consumers. Version 1 requires organismd's workerd Commit protocol (`workerdCommitVersion: 1` in `/status`). The live provider does not support celld or Containers. See the [repository README](https://git.trex-neon.ts.net/wyattjoh/organismd#readme) for setup, deployment and migration instructions.

## Alchemy beta.87 compatibility

The next release after 0.8.0 requires the coordinated dependency versions below:

- `alchemy`, `@alchemy.run/cloudflare` and any other `@alchemy.run/*` dependencies: `2.0.0-beta.87`.
- `effect` and any `@effect/*` dependencies or overrides: `4.1.4`.

Install `@alchemy.run/cloudflare` directly in stacks that import Cloudflare resources, and replace the removed Alchemy subpath:

```ts
// Before
import * as Cloudflare from "alchemy/Cloudflare";

// After
import * as Cloudflare from "@alchemy.run/cloudflare";
```

Keep `Organism.providers()` and `Organism.state()` in the stack configuration. This package augments the split Cloudflare package's Worker props with `organism`; importing the old subpath does not receive that augmentation. Preserve existing stack, stage, resource IDs, Worker names and state when upgrading: the dependency migration does not require replacing an App or its data.

Do not mix this provider with the Alchemy beta.83 / Effect 4.0.2 tuple used by the published 0.8.0 release. Keep a single compatible Effect installation, including consumer overrides, because Redacted values depend on module-local state.
