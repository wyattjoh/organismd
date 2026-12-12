---
status: accepted
supersedes: 0004
---

# A Commit Rolls the App onto a generated App Config

A Commit builds one Config from the staged Artifacts and starts stock workerd with it ([ADR 0023](0023-stock-workerd-in-cluster-mode.md)). The first Commit starts the App in its original generation; subsequent Commits take the other Slot at generation + 1. Version identifies the encoded, secret-free Config, not all deployment inputs. In particular, different asset content can leave Version unchanged and still requires a Roll.

The candidate must stay alive, announce every listener and return 200 from `/ready`. Under the App's Roll lock, organismd conditionally records the deployed inputs, Version, generation, port and durable class assignments. Only after acknowledgment does it publish the new Instance to Serve and Pingap and send SIGTERM to the old one. Ingress reconciliation has the same bounded wait as a settings Roll ([ADR 0010](0010-services-proxy-to-one-node.md)). A failure before acknowledgment leaves the prior configuration authoritative. Workerd cannot hot-reload a Config; organismd no longer deploys individual Workers, follows celld's selector or issues `POST /reload`.

For an ordinary Roll the Slots share a private peer key unique to the App's live incarnation, which allows routing an object request to its current owner while the Slots overlap. If an effective class name or hosting service changes under one uniqueKey, that hop cannot resolve by name, so stop the old Instance before starting the candidate. There is no explicit Worker service rename operation: conservatively treat removing and adding service names in the same Commit as a possible rename. Validate and prepare the Config before stopping. If the replacement fails, restart the last acknowledged generation from the Registry. The App still owns that class's key and its SQL capability across renames, transfers and retirement ([ADR 0025](0025-durable-object-unique-keys.md)).

## Registry migration handoff

The new record keeps the IDs of the Artifacts and the App Config inputs in `deployed`, and stores `classKeys` and `sqliteClassKeys` alongside `version`, `generation` and `port`. `sqliteClassKeys` holds uniqueKeys, not current class names. The migrator must read legacy records and celld artifacts separately and stage a settled workerd Commit; it must not copy selector intents, `committing`, `accessCommitPending`, or `rollingBack` into a new record. Records containing those old fields are not a recoverable workerd Commit. Converting celld data and deciding a legacy in-flight deployment's last good inputs are migration work, not a daemon fallback. A Commit carrying D1 migrations hands off the old Instance and runs the migrations through the ready candidate's private Operator socket before writing its record ([ADR 0020](0020-d1-migrations-at-commit.md)).
