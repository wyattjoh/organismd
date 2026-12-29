# Organism Alchemy provider

`@wyattjoh/organism-alchemy` supplies Alchemy providers and state for deploying Workers to organismd. It is published as TypeScript source for Bun consumers. Version 1 requires organismd's workerd Commit protocol (`workerdCommitVersion: 1` in `/status`). The live provider does not support organismd or Containers. See [Deploy to an Organism](https://github.com/wyattjoh/organismd/blob/main/docs/deploying.md) for setup, deployment and migration instructions.

## Alchemy beta.88 compatibility

The release-please configuration temporarily sets `release-as: 1.0.0` to create the workerd-only major release; the released manifest remains unchanged until its version PR is merged. Remove that one-shot override after the release PR updates `.release-please-manifest.json` to `1.0.0`, before preparing another release. Do not publish from this preparation branch.

The `1.0.0` release requires the coordinated dependency versions below:

- `alchemy`, `@alchemy.run/cloudflare` and any other `@alchemy.run/*` dependencies: `2.0.0-beta.88`.
- `effect` and any `@effect/*` dependencies or overrides: `4.2.1`.

Avoid `alchemy plan --detailed` for stacks declaring stock raw/JWK `SecretKey` props: Alchemy beta.88 unwraps those values before rendering the detailed plan, so they may be displayed. The default `alchemy state read` view masks values. This is the known INFRA-466 limitation; do not treat the default State masking as protection for detailed plans.

## Known limitations

These are accepted limitations of the pinned stock workerd and Alchemy, tracked as follow-ups; their stack assertions run as expected failures that fail loudly once the limitation is lifted.

- **Assets Range requests (INFRA-482):** pinned workerd `1.20261117.1` answers a Range request to its Assets service with HTTP 200 and the full body, not 206. Access still gates it (an unauthorized Range request gets 403). Do not rely on partial content from Assets.
- **Worker log capture (INFRA-483):** native workerd Worker `console` output is not ingested into organismd's log, so the ADR 0018 `[organism:<script>]` tag reaches no organismd log line. Read Worker output another way until capture lands.
- **`alchemy plan --detailed` (INFRA-466):** see the SecretKey note above.

Install `@alchemy.run/cloudflare` directly in stacks that import Cloudflare resources, and replace the removed Alchemy subpath:

```ts
// Before
import * as Cloudflare from "alchemy/Cloudflare";

// After
import * as Cloudflare from "@alchemy.run/cloudflare";
```

Keep `Organism.providers()` and `Organism.state()` in the stack configuration. This package augments the split Cloudflare package's Worker props with `organism`; importing the old subpath does not receive that augmentation. Preserve existing stack, stage, resource IDs, Worker names and state when upgrading: the dependency migration does not require replacing an App or its data.

Do not mix this provider with the Alchemy beta.83 / Effect 4.0.2 tuple used by the published 0.8.0 release. Keep a single compatible Effect installation, including consumer overrides, because Redacted values depend on module-local state.
