//! Worker Artifacts shared by several test files, as `POST /artifacts` bodies.

use serde_json::{Value, json};

/// A Worker answering every request with its `GREETING` var, set to
/// `greeting`.
pub fn greeter(greeting: &str) -> Value {
    json!({
        "module": {
            "name": "worker.js",
            "content": "export default { fetch(request, env) { return new Response(env.GREETING); } };",
        },
        "config": {
            "compatibility_date": "2026-09-01",
            "vars": { "GREETING": greeting },
        },
    })
}

/// A Worker that counts requests in one Durable Object per `name` query
/// parameter, so a request gives its Instance a cell to own, and a count that
/// skips or restarts shows a Durable Object lost or reset.
pub fn counter() -> Value {
    json!({
        "module": {
            "name": "worker.js",
            "content": r#"
export class Counter {
  constructor(state) { this.state = state; }
  async fetch() {
    const n = ((await this.state.storage.get("n")) ?? 0) + 1;
    await this.state.storage.put("n", n);
    return new Response(String(n));
  }
}
export default {
  fetch(request, env) {
    const name = new URL(request.url).searchParams.get("name");
    return env.COUNTER.get(env.COUNTER.idFromName(name)).fetch(request);
  },
};
"#,
        },
        "config": {
            "compatibility_date": "2026-09-01",
            "durable_objects": { "bindings": [{ "name": "COUNTER", "class_name": "Counter" }] },
            "migrations": [{ "tag": "v1", "new_sqlite_classes": ["Counter"] }],
        },
    })
}
