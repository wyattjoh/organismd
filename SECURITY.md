# Security policy

Please report a vulnerability privately: open this repository's **Security** tab on GitHub and choose **Report a vulnerability**. Do not open a public issue for it.

Say which version or commit you tested, how to reproduce the problem, and what an attacker gains.

Fixes go into `main` and the next release. Older versions do not get their own fixes.

## What counts

Organism runs one operator's own apps on their own Linux host. It assumes that app code may have exploitable bugs. These are vulnerabilities:

- An app reaches another app's data, the daemon's credentials or the management API.
- An API token does more than its role or scope allows, or works after it is revoked or expires.
- A visitor gets past a worker's access policy.
- A secret is stored or logged unencrypted.

Organism is not a boundary between tenants who distrust each other. [The security page](website/docs/security.md) describes what it protects, and [the limitations page](website/docs/limitations.md) lists the known gaps.
