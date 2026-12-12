# Legacy Registry capture

`legacy-registry.json` is the unmodified S3 GET body of
`_organism/apps/migration-fixture.json` (SHA-256
`af1a8716c8e2176204a6919863673d1a88695e0a579744dca5ee5e7d6c6da831`).
It was emitted by organismd built at legacy commit
`e51ca16bd5738a3a6c857907826cef665a3f2a77`, running celld 0.6.3 and
SeaweedFS 4.53 entirely on loopback with synthetic credentials. The App
was created under a Stack lease for `fixture-stack` / `fixture-stage`, a
single test Worker was staged and successfully Committed, and the daemon
was stopped before reading the Registry object. Keep the original bytes
(including the absence of a final newline).

Only the Registry body is frozen. The integration test independently
writes and seals App data with real celld Nodes in its disposable Bucket.
