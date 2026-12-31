---
status: accepted
---

# Keep each App's deploy history in its own document

An App's record holds only its current Commit, so nothing says when it was deployed, by which stack, or what that changed.

## Decision

- **One document per App**, `_organism/deploys/<app>.json`: a format version, the App's incarnation (`created`) and its newest 50 entries. `GET /apps/{name}/deploys` reads it.
- **Outside the Prefix**, which the App's own storage credentials can write: an App could rewrite its own history.
- **Outside the Registry record**, which is rewritten on every App change, decides what is deployed, and should stay small. The history decides nothing.
- **One document of at most 50 entries**, so a read is one request and there is nothing to list or prune.
- **An entry is built from an allow-list**: time, generation, Version, stack and stage, each Worker's script, role and Artifact, and the scripts that changed. Never a var, Access data, or a secret's name, value or set.
- **A Commit may name its git commit and repository** (`source`), which only the entry keeps: it is no part of what is deployed, so it changes no Version and a Commit differing only in it adds no entry. organismd refuses a repository that isn't a plain https URL, so no credential is stored, and advertises `workerdCommitSource` so a provider never sends it to an organismd that would refuse the field. A recovered entry has none.
- **A Commit never waits for it.** Once the Commit is acknowledged, its entry joins an in-memory queue that one writer per App writes in order, retrying with the crash backoff. The write is conditional on the document's ETag, and a generation already there is skipped, so a write whose answer was lost is not repeated.
- **A Commit that changes nothing adds no entry**: the same Workers, exposure, Access, vars, default script, App settings and secret values. Secret sets have fresh ids, so their values are compared. If the previous set can't be read, the Commit counts as a change.
- **A restart repairs by Artifacts.** If the newest entry names other Artifacts than the App's record, organismd adds the record's Commit, marked `recovered`, with the time it found it.
- **A document organismd can't read**, such as one of a newer format, is never overwritten: its App records nothing more and the route answers 500.
- **Delete** ends the writer and removes the document. A write that lands later carries the old incarnation, so readers ignore it and the next write replaces it.

## Considered Options

- **Write it before acknowledging the Commit.** Rejected: a history would delay and could fail deploys.
- **One object per entry.** Rejected: reading would list and fetch, and trimming would delete.

## Consequences

- An entry still queued when organismd dies is lost if the next Commit's Artifacts equal the newest entry's (a change of vars or secrets alone), if the App had no entry yet, or if a later Commit replaced it before the restart. So is one still unwritten 5 s after a clean stop began, on the same terms.
- A recovered entry's time and stack are those found at the restart.
- Settings changes and restarts add no entry.
- A delete of the document is not conditional. One delayed in the bucket until after the App was created again and recorded a deploy would remove that history.
