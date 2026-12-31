# Vendored workerd bundled-service sources

Copies of `queues.js`, `workflows.js`, `d1.js` and `kv.js` from workerd's
`src/workerd/server/` at commit 39627e2dfa9507bc87c279255bd04a2abffcad8c (the
`.claude/references/workerd` submodule at the time). `tests/export.rs` writes
them into the fixture workerd config. They are vendored because CI does not
check out the reference submodule. They belong to the workerd that reads the
fixtures back, 1.20261201.1, and stay as they are when the pinned one changes.
