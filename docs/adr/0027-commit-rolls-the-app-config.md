---
status: accepted
supersedes: 0004
---

# A Commit Rolls the App onto a generated App Config

_Amends [ADR 0010](0010-services-proxy-to-one-node.md) and [ADR 0020](0020-d1-migrations-at-commit.md)._

A Commit builds one Config from the staged Artifacts and starts stock workerd with it ([ADR 0023](0023-stock-workerd-in-cluster-mode.md)). The first Commit starts the App in its original generation; subsequent Commits take the other Slot at generation + 1. Version identifies the encoded, secret-free Config, not all deployment inputs. In particular, different asset content can leave Version unchanged and still requires a Roll.

The candidate must stay alive, announce every listener and return 200 from `/ready`. Under the App's Roll lock, organismd conditionally records the deployed inputs, Version, generation, port and durable class assignments. Only after acknowledgment does it publish the new Instance to Serve and Pingap and send SIGTERM to the old one. Ingress reconciliation has the same bounded wait as a settings Roll ([ADR 0010](0010-services-proxy-to-one-node.md)). A failure before acknowledgment leaves the prior configuration authoritative. Workerd cannot hot-reload a Config; organismd no longer deploys individual Workers, follows celld's selector or issues `POST /reload`.

For an ordinary Roll the Slots share a private peer key unique to the App's live incarnation, which allows routing an object request to its current owner while the Slots overlap. If an effective class name or hosting service changes under one uniqueKey, that hop cannot resolve by name, so stop the old Instance before starting the candidate. There is no explicit Worker service rename operation: conservatively treat removing and adding service names in the same Commit as a possible rename. Validate and prepare the Config before stopping. If the replacement fails, restart the last acknowledged generation from the Registry. The App still owns that class's key and its SQL capability across renames, transfers and retirement ([ADR 0025](0025-durable-object-unique-keys.md)).

## Commit limits

One organismd serves every App, so what one Commit costs it is bounded by fixed limits. They are constants rather than configuration, so a stack that deploys to one Organism is not refused by another:

| Field | Limit |
| --- | --- |
| `workers` | 64 Workers |
| `workers[].service` | 64 Services |
| `workers[].public.hostnames` | 64 public hostnames across the Commit |
| `workers[].service.tags` | 16 tags per Service |
| `appTags` | 16 tags |
| `vars` | 8 MiB of names and values, counted once for each Worker, since each Worker's Config carries them all |
| `workers[].artifact` | 256 MiB of Artifacts as stored, counted once for each Worker, since the App Config embeds each Worker's modules on their own |

organismd counts all but the last before it reads any Artifact, and the Artifacts as it reads them, before it encodes the App Config. It refuses a Commit over one with a 400 naming the field and the limit. organismd reads each distinct Artifact once for a Commit, and Workers naming the same Artifact share it.

The limits apply to a Commit as it is requested, never to a recorded one. An App committed before them, or over one that a later release lowers, still restores, restarts after a crash and Rolls onto new settings. Only its next Commit must fit.

## Artifact limits

What one staged Artifact costs organismd is bounded in the same way, by constants:

| Field | Limit |
| --- | --- |
| `config` | 1 MiB, as sent, since decoded JSON can take far more memory than its text |
| `config.d1_databases` | 32 D1 databases, counted by binding |
| `config.durable_objects.bindings` | 256 distinct Durable Object classes, whether the Worker hosts them or another does |
| `d1Migrations` | 1,000 migration files |
| `wasm` | 64 wasm modules |

`POST /artifacts` measures `config` before it decodes the Artifact, and counts the rest before any other check. An Artifact over a limit is refused with a 400 naming the field and the limit, and nothing is stored.

These limits hold only as an Artifact is staged. One already stored, by an App committed before them, still restores, restarts and Rolls.

## Managed App settings

A Worker Commit can optionally include `settings: { memoryMb?, recordRequests?, env? }` under the same Roll lock and Stack claim as its Workers. Omitted fields preserve the current App value, `memoryMb: null` selects automatic allocation, and a supplied `env` replaces the map (including `{}` to clear it). This input cannot change ownership, legacy placement or exposure. The candidate is built from the prospective App; budget validation is repeated under the settings lock at Registry settlement, and the same acknowledged record installs the settings and Config together. The App env remains compatibility metadata on workerd, not Worker bindings or process environment.

Full and scoped `GET /status` advertise `workerdCommitSettings: true`. For a mixed update the provider sends only changed settings with the Worker Commit, or refuses before any settings PATCH if the capability is absent. A settings-only change still uses the independent App PATCH, and a pending Worker Artifact defers both. App creation and ownership takeover remain separate from Commit. This does not make Stack state, SQL migrations or ingress reconciliation transactional, or guarantee that a missing response means the Commit was refused.

## Registry migration handoff

The new record keeps the IDs of the Artifacts and the App Config inputs in `deployed`, and stores `classKeys` and `sqliteClassKeys` alongside `version`, `generation` and `port`. `sqliteClassKeys` holds uniqueKeys, not current class names. The migrator must read legacy records and celld artifacts separately and stage a settled workerd Commit; it must not copy selector intents, `committing`, `accessCommitPending`, or `rollingBack` into a new record. Records containing those old fields are not a recoverable workerd Commit. Converting celld data and deciding a legacy in-flight deployment's last good inputs are migration work, not a daemon fallback. After handoff, D1 migrations run through `__organism-operator` ([ADR 0020](0020-d1-migrations-at-commit.md), `d1.migrationTimeoutSeconds`).
