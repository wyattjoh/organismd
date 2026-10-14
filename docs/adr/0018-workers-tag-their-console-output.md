---
status: accepted
---

# Workers tag their console output with their script name

celld writes a Worker's `console.*` output to its Node's stdout as `<ts> INFO cell_console: [ERROR |WARN ]<msg>` (`op_log` in celld's `js.rs`). The line names no script, so organismd can't tell which Worker of an App printed it, and stock celld can't be changed to say (ADR 0001).

So every Worker the Alchemy provider builds tags its own output. This amends [ADR 0005](0005-brokered-secrets-entry-wrapper.md): the generated entry is now built for every Worker, not only those with Brokered secrets or `json` env values. Its first import patches `console.debug`, `console.error`, `console.info`, `console.log` and `console.warn` (`tagConsole` in `packages/alchemy/src/runtime.ts`) before the Effect stdin shim and every module of the Worker evaluate, so even module-scope output is tagged. The env view, the secret fetch and the Durable Object wrapping still apply only to a Worker that needs them, so a Worker without secrets or `json` values behaves as before apart from the tag. The script name is fixed at build time, so it is part of the Artifact and its digest. A provider release with this change therefore plans an update for every Worker once.

## Tag format

The patched method formats its arguments exactly as celld's console does: a string as it is, an `Error` as its `stack` (else `name: message`), anything else as `JSON.stringify`, else `String`, all joined with a space. It splits the result on `\n` and `\r\n` and calls celld's original method once per line, with the tag in front of each line. So every line of a multi-line message, a stack trace among them, is a journal line of its own that carries celld's level prefix and the tag. An empty message, or the empty last line of a message ending in a newline, is a tag alone.

A tagged journal line's message, after celld's `cell_console: ` target, is:

```
message = [ "ERROR " | "WARN " ] tag text
tag     = "[organism:" script "] "
script  = 1 to 63 bytes matching [a-z0-9]([a-z0-9-]*[a-z0-9])?
text    = the rest of the line, possibly empty
```

`script` follows celld's script-name rules (`isScriptName` in `packages/alchemy/src/name.ts`, `validate_name` in `src/app.rs`), and the build refuses a Worker whose script name breaks them, so it never holds `]`, a space or anything outside lowercase ASCII letters, digits and `-`. The first `]` after `[organism:` therefore ends the tag, and the space after it belongs to the tag, not the text. `ERROR ` marks `console.error` and `WARN ` marks `console.warn`; `log`, `info` and `debug` lines have no prefix and can't be told apart. Only the five methods are tagged. `console.trace` and the other methods celld makes no-ops print nothing, and `process.stdout.write` and `process.stderr.write` go through celld untagged. Every Worker built from code is tagged: an ordinary or Effect-native Worker, a Vite or Astro Website, a routed Worker serving its assets first, and one exporting the router's scheduled entrypoint. The App's router (ADR 0012), organism's own fixed module, and an asset-only Worker, which runs no code of its own, carry no tag, so their lines read as Node lines.

A parser should check the tagged script against the App's Workers and treat a line with an unknown script as an untagged Node line.

## Considered Options

- **Tag only in Workers that already have the wrapper.** Leaves most Workers anonymous.
- **Wrap every Worker in the env view too.** Makes every handler async and proxies every instance for no gain, changing behaviour this change doesn't need.
- **One console call per message, with newlines inside.** celld would write one journal line with raw continuation lines that carry no timestamp, level prefix or tag.
- **Read the script name at runtime.** celld exposes no script name to a Worker, and a reserved var would be one more value a Commit has to inject.
- **celld's `CELLD_OTEL` logs.** They are batched and sampled, and they still lack the script name.

## Consequences

- A tag is in-band, so a Worker can print another Worker's tag and be mistaken for it. Every Worker of an App is equally trusted, so this is accepted. Output that is not a Worker's own can only be taken for a Worker's when it starts with `[organism:` and a real script name of the App.
- A multi-line message reaches celld's tail log and OTLP export as one record per line rather than one record.
- celld's journal writer is lossy under bursts, so a tagged line can still be dropped.
