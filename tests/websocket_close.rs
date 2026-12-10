//! Reproduces organismd #122 against a real celld Node.

mod harness;

use harness::Harness;
use serde_json::json;

#[test]
fn celld_rejects_going_away_on_an_accepted_websocket() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("socket");
    daemon.commit_artifact(
        "socket",
        json!({
            "module": {
                "name": "worker.js",
                "content": r#"
export default {
  fetch(request) {
    const [, server] = Object.values(new WebSocketPair());
    server.accept();
    const code = new URL(request.url).pathname === "/normal" ? 1000 : 1001;
    try {
      server.close(code, "going away");
      return new Response("closed");
    } catch (error) {
      return new Response(error.name);
    }
  },
};
"#,
            },
            "config": { "compatibility_date": "2026-09-01" },
        }),
    );

    assert_eq!(
        daemon.app_get("socket", "/normal"),
        (200, "closed".to_owned())
    );
    // Document the current upstream restriction, not the desired behavior.
    // Replace this with a close-frame assertion once celld supports 1001.
    assert_eq!(
        daemon.app_get("socket", "/going-away"),
        (200, "InvalidAccessError".to_owned())
    );
}
