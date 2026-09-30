//! Staging static asset bodies, Committing an Artifact that serves them
//! beside its Worker, and reaching both through Ingress.

mod harness;

use harness::{Daemon, Harness};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

fn digest(body: &[u8]) -> String {
    Sha256::digest(body)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn put_asset(daemon: &Daemon, body: &[u8]) -> String {
    let sha256 = digest(body);
    let (status, response) =
        daemon.request_bytes("PUT", &format!("/artifacts/assets/{sha256}"), body);
    assert_eq!(status, 204, "stage asset: {response}");
    sha256
}

fn missing(daemon: &Daemon, digests: &[&str]) -> Value {
    let (status, body) = daemon.request(
        "POST",
        "/artifacts/assets/missing",
        Some(json!({ "digests": digests })),
    );
    assert_eq!(status, 200, "{body}");
    body["missing"].clone()
}

/// A Worker that answers `/api/hello` itself, `/via-binding` through its
/// `ASSETS` binding, and anything else with a 404 of its own.
fn site(assets: &[(&str, &[u8])]) -> Value {
    let manifest: Vec<Value> = assets
        .iter()
        .map(|(path, body)| json!({ "path": path, "sha256": digest(body), "size": body.len() }))
        .collect();
    json!({
        "module": {
            "name": "worker.js",
            "content": r#"export default {
  fetch(request, env) {
    const url = new URL(request.url);
    if (url.pathname === "/api/hello") return new Response("hello from the Worker");
    if (url.pathname === "/via-binding") return env.ASSETS.fetch(new URL("/style.css", url));
    return new Response("the Worker has no " + url.pathname, { status: 404 });
  },
};"#,
        },
        "config": {
            "compatibility_date": "2026-09-01",
            "assets": { "binding": "ASSETS" },
        },
        "assets": manifest,
    })
}

#[test]
fn an_app_serves_its_assets_beside_its_worker() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let (status, body) = daemon.request(
        "POST",
        "/apps",
        Some(json!({ "name": "site", "hosts": ["site.test"] })),
    );
    assert_eq!(status, 201, "{body}");

    let index: &[u8] = b"<h1>version one</h1>";
    let style: &[u8] = b"body { color: red; }";
    let first = site(&[("index.html", index), ("style.css", style)]);

    // An Artifact whose asset bodies aren't staged is refused, naming them.
    let (status, body) = daemon.request("POST", "/artifacts", Some(first.clone()));
    assert_eq!(status, 409, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains(&digest(index)),
        "{body}"
    );
    assert_eq!(
        missing(&daemon, &[&digest(index), &digest(style)]),
        json!([digest(index), digest(style)])
    );

    // A body must match the digest it is staged under.
    let (status, body) = daemon.request_bytes(
        "PUT",
        &format!("/artifacts/assets/{}", digest(b"something else")),
        index,
    );
    assert_eq!(status, 400, "{body}");

    put_asset(&daemon, index);
    put_asset(&daemon, style);
    assert_eq!(
        missing(&daemon, &[&digest(index), &digest(style)]),
        json!([])
    );
    let (status, body) = daemon.request("POST", "/artifacts", Some(first));
    assert_eq!(status, 201, "{body}");
    let artifact = body["id"].as_str().unwrap().to_string();
    let (status, body) = daemon.request(
        "POST",
        "/apps/site/commit",
        Some(json!({ "artifact": artifact })),
    );
    assert_eq!(status, 200, "commit: {body}\n{}", daemon.logs());

    assert_eq!(
        daemon.ingress("site.test", "/"),
        (200, "<h1>version one</h1>".to_string())
    );
    assert_eq!(
        daemon.ingress("site.test", "/style.css"),
        (200, "body { color: red; }".to_string())
    );
    assert_eq!(
        daemon.ingress("site.test", "/api/hello"),
        (200, "hello from the Worker".to_string())
    );
    assert_eq!(
        daemon.ingress("site.test", "/via-binding"),
        (200, "body { color: red; }".to_string())
    );
    assert_eq!(
        daemon.ingress("site.test", "/nothing.css"),
        (404, "the Worker has no /nothing.css".to_string())
    );

    // A redeploy stages only the body that changed.
    let changed: &[u8] = b"<h1>version two</h1>";
    assert_eq!(
        missing(&daemon, &[&digest(changed), &digest(style)]),
        json!([digest(changed)])
    );
    put_asset(&daemon, changed);
    let (status, body) = daemon.request(
        "POST",
        "/artifacts",
        Some(site(&[("index.html", changed), ("style.css", style)])),
    );
    assert_eq!(status, 201, "{body}");
    let second = body["id"].as_str().unwrap().to_string();
    assert_ne!(second, artifact);
    let (status, body) = daemon.request(
        "POST",
        "/apps/site/commit",
        Some(json!({ "artifact": second })),
    );
    assert_eq!(status, 200, "commit: {body}\n{}", daemon.logs());
    assert_eq!(
        daemon.ingress("site.test", "/"),
        (200, "<h1>version two</h1>".to_string())
    );

    // Staged bodies sit beside the Artifacts, never in the Registry.
    let staged = bucket.keys("_organism/artifacts/assets");
    assert_eq!(staged.len(), 3, "{staged:?}");
    let record = bucket.get("_organism/apps/site.json").unwrap_or_default();
    assert!(!record.contains("version two"), "{record}");
}
