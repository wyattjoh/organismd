//! Module-scope timers exercised against the pinned celld on a real Node.

mod harness;

use harness::Harness;
use serde_json::json;

#[test]
fn module_scope_timeout_is_not_driven_by_requests() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let app = "timer";
    daemon.create_app(app);
    daemon.commit_artifact(
        app,
        json!({
            "module": {
                "name": "worker.js",
                "content": r#"
let moduleTimerFired = false;
setTimeout(() => { moduleTimerFired = true; }, 0);

export default {
  async fetch() {
    await new Promise(resolve => setTimeout(resolve, 10));
    return new Response(moduleTimerFired ? "fired" : "pending");
  },
};
"#,
            },
            "config": { "compatibility_date": "2026-09-01" },
        }),
    );

    for _ in 0..2 {
        let (status, body) = daemon.app_get(app, "/");
        assert_eq!(status, 200, "request-scoped timer must resolve: {body}");
        // Document celld 0.6.3's behavior. A working module timer would
        // return "fired" after the request timer has resolved.
        assert_eq!(body, "pending");
    }
}
