//! R2 binding behavior through a committed App and a real scoped SeaweedFS key.

mod harness;

use std::{thread, time::Duration};

use age::secrecy::ExposeSecret as _;
use harness::{DaemonConfig, Harness, only_worker, try_http_get, wait_until};
use serde_json::json;

#[test]
fn r2_operator_streams_objects_and_confines_deletes_to_bound_buckets() {
    use std::io::{Read as _, Write as _};
    use std::os::unix::net::UnixStream;
    use std::process::{Command, Stdio};

    let harness = Harness::start();
    let store = harness.bucket();
    let proxy = harness.proxy();
    let daemon = harness.daemon_with(
        &store,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            operator_body_limit: Some(131_072),
            storage_credentials: Some(json!({"mode":"prefix", "backend":"seaweedfs"})),
            secrets_identity: Some(
                age::x25519::Identity::generate()
                    .to_string()
                    .expose_secret()
                    .to_owned(),
            ),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    let bucket = "/apps/shop/r2/photos";
    let path = format!("{bucket}/objects/raw%2F%E9%9B%AA%20%3F%23%25%2Bname");
    assert_eq!(daemon.request("HEAD", &path, None).0, 503);
    let artifact = daemon.stage(json!({
        "module":{"name":"worker.js", "content": r#"
            export default {async fetch(request, env) {
                const key = 'raw/雪 ?#%+name';
                if (new URL(request.url).pathname === '/seed') {
                    await env.OTHER.put(key, 'other');
                    await env.PHOTOS.put('also', 'worker');
                    const gzip = Uint8Array.from(atob('H4sIAAAAAAACA8tIzcnJBwCGphA2BQAAAA=='), (c) => c.charCodeAt(0));
                    await env.PHOTOS.put('encoded', gzip, {httpMetadata: {contentEncoding: 'gzip'}});
                    return new Response('seeded');
                }
                const found = await env.PHOTOS.head(key);
                return Response.json(found && {size: found.size, type: found.httpMetadata.contentType});
            }};
        "# },
        "config":{"compatibility_date":"2026-11-17", "r2_buckets":[
            {"binding":"PHOTOS", "bucket_name":"photos"}, {"binding":"OTHER", "bucket_name":"other"}
        ]}
    }));
    let (status, body) = daemon.request(
        "POST",
        "/apps/shop/commit",
        Some(only_worker("shop", &artifact)),
    );
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    assert_eq!(daemon.app_get("shop", "/seed"), (200, "seeded".into()));
    let cli = |args: &[&str]| {
        let output = daemon.organismctl(args);
        assert!(
            output.status.success(),
            "{args:?}: {}\n{}",
            String::from_utf8_lossy(&output.stderr),
            daemon.logs()
        );
        output.stdout
    };
    let key = "raw/雪 ?#%+name";
    daemon.create_app("second");
    let (status, body) = daemon.request(
        "POST",
        "/apps/second/commit",
        Some(only_worker("second", &artifact)),
    );
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    cli(&["r2", "second", "put", "photos", key, "second App"]);
    assert_eq!(daemon.request("HEAD", &path, None).0, 404);
    let input: Vec<u8> = (0..=255).cycle().take(131_072).collect();
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(&input).unwrap();
    let uploaded = cli(&[
        "r2",
        "shop",
        "put",
        "photos",
        key,
        "--file",
        file.path().to_str().unwrap(),
        "--content-type",
        "application/octet-stream",
    ]);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&uploaded).unwrap()["size"],
        131_072
    );
    assert_eq!(cli(&["r2", "shop", "get", "photos", key]), input);
    let gzip_hello = [
        31, 139, 8, 0, 0, 0, 0, 0, 2, 3, 203, 72, 205, 201, 201, 7, 0, 134, 166, 16, 54, 5, 0, 0, 0,
    ];
    assert_eq!(cli(&["r2", "shop", "get", "photos", "encoded"]), gzip_hello);
    assert_eq!(
        cli(&[
            "r2",
            "shop",
            "get",
            "photos",
            "encoded",
            "--range",
            "bytes=2-5"
        ]),
        [8, 0, 0, 0]
    );
    assert_eq!(
        cli(&["r2", "shop", "get", "photos", key, "--range", "bytes=17-20"]),
        [17, 18, 19, 20]
    );
    let head = String::from_utf8(cli(&["r2", "shop", "head", "photos", key])).unwrap();
    assert!(head.contains("content-length: 131072"), "{head}");
    assert!(
        head.contains("content-type: application/octet-stream"),
        "{head}"
    );
    assert!(head.contains("etag: "), "{head}");
    assert_eq!(
        daemon.app_get("shop", "/"),
        (
            200,
            "{\"size\":131072,\"type\":\"application/octet-stream\"}".into()
        )
    );
    // Refuse the advertised length without waiting for any payload bytes.
    let mut oversized = UnixStream::connect(&daemon.socket).unwrap();
    oversized
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(oversized, "PUT {path} HTTP/1.1\r\nHost: organismd\r\nConnection: close\r\nContent-Length: 131073\r\n\r\n").unwrap();
    let mut refused = String::new();
    oversized.read_to_string(&mut refused).unwrap();
    assert!(refused.starts_with("HTTP/1.1 413"), "{refused}");
    assert_eq!(cli(&["r2", "shop", "get", "photos", key]), input);

    let batch = |args: &[&str], bytes: &[u8]| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_organismctl"))
            .args(args)
            .env("ORGANISM_SOCKET", &daemon.socket)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(bytes).unwrap();
        child.wait_with_output().unwrap()
    };
    let too_large = batch(&["r2", "shop", "put", "photos", "oversized"], &[7; 131_073]);
    assert!(!too_large.status.success());
    assert!(String::from_utf8_lossy(&too_large.stderr).contains("413"));
    assert_eq!(
        daemon
            .request("HEAD", &format!("{bucket}/objects/oversized"), None)
            .0,
        404
    );
    let piped = batch(&["r2", "shop", "put", "photos", "piped"], b"\x00\xffpipe");
    assert!(
        piped.status.success(),
        "{}",
        String::from_utf8_lossy(&piped.stderr)
    );
    assert_eq!(
        cli(&["r2", "shop", "get", "photos", "piped"]),
        b"\x00\xffpipe"
    );
    assert_eq!(
        daemon
            .request("DELETE", &format!("{bucket}/objects/piped"), None)
            .0,
        204
    );
    let (_, page) = daemon.request("GET", &format!("{bucket}/list?prefix=raw"), None);
    assert_eq!(page["objects"][0]["name"], key);
    assert_eq!(
        daemon.request("GET", "/apps/shop/r2/PHOTOS/list", None).0,
        404
    );
    assert_eq!(
        daemon
            .request("GET", "/apps/shop/r2/constructor/list", None)
            .0,
        404
    );
    let deleted = batch(
        &["r2", "shop", "multi-delete", "photos"],
        &serde_json::to_vec(&json!({"keys":[key,"also","missing"]})).unwrap(),
    );
    assert!(
        deleted.status.success(),
        "{}",
        String::from_utf8_lossy(&deleted.stderr)
    );
    assert_eq!(daemon.request("HEAD", &path, None).0, 404);
    assert_eq!(
        daemon
            .request("HEAD", &format!("{bucket}/objects/also"), None)
            .0,
        404
    );
    assert_eq!(cli(&["r2", "shop", "get", "other", key]), b"other");
    assert_eq!(cli(&["r2", "second", "get", "photos", key]), b"second App");

    // A disconnected PUT caller does not release its App's Roll hold
    // while workerd is still waiting for the store's acknowledgement.
    let detached = format!("{bucket}/objects/detached");
    proxy
        .hold_first_response_matching(&format!("PUT /{}/shop/buckets/photos/detached", store.name));
    let mut caller = UnixStream::connect(&daemon.socket).unwrap();
    write!(
        caller,
        "PUT {detached} HTTP/1.1\r\nHost: organismd\r\nContent-Length: 4\r\n\r\nkept"
    )
    .unwrap();
    wait_until(
        "detached PUT acknowledgement",
        Duration::from_secs(5),
        || proxy.holding_response().then_some(()),
    );
    drop(caller);
    assert_eq!(daemon.request("HEAD", &detached, None).0, 409);
    proxy.forward_held_response();
    wait_until("finished detached PUT", Duration::from_secs(5), || {
        (daemon.request("HEAD", &detached, None).0 == 200).then_some(())
    });
    assert_eq!(cli(&["r2", "shop", "get", "photos", "detached"]), b"kept");

    // The App's only object has a key that needs escaping.
    assert_eq!(
        store.keys("second/buckets"),
        ["second/buckets/photos/raw/雪 ?#%+name"]
    );
    let (status, body) = daemon.request("DELETE", "/apps/second", None);
    assert_eq!(status, 204, "{body}\n{}", daemon.logs());
    assert!(store.keys("second").is_empty());
}

#[test]
fn committed_r2_binding_reads_and_writes_raw_keys_under_its_bucket() {
    let harness = Harness::start();
    let store = harness.bucket();
    let proxy = harness.proxy();
    let daemon = harness.daemon_with(
        &store,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            storage_credentials: Some(json!({"mode": "prefix", "backend": "seaweedfs"})),
            secrets_identity: Some(
                age::x25519::Identity::generate()
                    .to_string()
                    .expose_secret()
                    .to_owned(),
            ),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    let artifact = daemon.stage(json!({
        "module": { "name": "worker.js", "content": r#"
            export default { async fetch(request, env) {
                const key = 'raw/雪 ?#%+name';
                const path = new URL(request.url).pathname;
                if (path === '/options') {
                    try {
                    const bucket = env.PHOTOS;
                    const key = 'options';
                    const initial = await bucket.put(key, 'abcdefghij', {
                        onlyIf: { etagDoesNotMatch: '*' },
                        md5: 'a925576942e94b2ef57a066101b48876',
                        customMetadata: { 'Mixed-Case': '雪', 'key with spaces': 'works' },
                        httpMetadata: { contentType: 'text/plain', contentLanguage: 'en',
                            contentDisposition: 'attachment', cacheControl: 'max-age=60',
                            cacheExpiry: new Date('2030-01-02T00:00:00Z') },
                    });
                    const overwritten = await bucket.put(key, 'ignored', {onlyIf: {etagDoesNotMatch: '*'}});
                    const head = await bucket.head(key);
                    const conditional = await bucket.get(key, {onlyIf: { uploadedAfter: initial.uploaded }});
                    const ranged = await bucket.get(key, {
                        range: {offset: 2, length: 3}, onlyIf: { etagMatches: initial.etag },
                    });
                    const suffix = await bucket.get(key, {range: {suffix: 2}});
                    const fromHeader = await bucket.get(key, {range: new Headers({range: 'bytes=3-'})});
                    const invalidHeader = await bucket.get(key, {range: new Headers({range: 'bytes=0-1,3-5'})});
                    const sameSecond = await bucket.get(key, {onlyIf: new Headers({'if-unmodified-since': head.uploaded.toUTCString()})});
                    let unsatisfiable = false;
                    try { await bucket.get(key, {range: {offset:99}}); }
                    catch (error) { unsatisfiable = error.message.endsWith('(10039)'); }
                    const source = await bucket.get(key, {range: {offset:2, length:3}});
                    const copy = await bucket.put('stream-copy', source.body);
                    const match = await bucket.put(key, 'updated', {onlyIf: {etagMatches: head.etag}});
                    return Response.json({
                        copySize: copy.size, copy: await (await bucket.get('stream-copy')).text(),
                        overwritten, size: ranged.size, range: ranged.range, text: await ranged.text(),
                        suffix: await suffix.text(), fromHeader: await fromHeader.text(),
                        invalidHeader: await invalidHeader.text(), sameSecond: await sameSecond.text(), unsatisfiable,
                        condition: conditional.version === initial.version && !('body' in conditional),
                        metadata: head.customMetadata, http: head.httpMetadata,
                        md5: head.checksums.toJSON().md5,
                        uploaded: initial.uploaded.getTime() === head.uploaded.getTime(),
                        version: initial.version === head.version && match.version !== head.version,
                    });
                    } catch (error) { return new Response(String(error.stack), {status: 500}); }
                }
                if (path === '/list-delete') {
                    try {
                        const bucket = env.PHOTOS;
                        const opts = { prefix: 'page/', delimiter: '/', include: ['httpMetadata', 'customMetadata'] };
                        const a = await bucket.put('page/a & 雪', 'a', {
                            customMetadata: {Label:'雪'}, httpMetadata: {contentType:'text/plain'},
                        });
                        await bucket.put('page/deep/b', 'b');
                        await bucket.put('page/z', 'z');
                        await env.OTHER.put('page/c', 'other');
                        const first = await bucket.list({...opts, limit:1});
                        const rest = await bucket.list({...opts, cursor:first.cursor});
                        const after = await bucket.list({prefix:'page/', startAfter:'page/deep/b', include:[]});
                        let tooMany = false;
                        try { await bucket.delete(Array(1001).fill('page/z')); } catch { tooMany = true; }
                        const intact = (await bucket.head('page/z')) !== null;
                        const long = Array.from({length:1000}, (_, i) => `${i}/${'"'.repeat(200)}/${'"'.repeat(200)}/${'"'.repeat(200)}`);
                        await bucket.put(long[0], 'delete me');
                        await bucket.delete(long);
                        const fullBatch = (await bucket.get(long[0])) === null;
                        await bucket.delete(['page/a & 雪', 'page/deep/b', 'absent']);
                        await bucket.delete('page/z');
                        return Response.json({
                            first: first.objects.map(o => [o.key, o.customMetadata.Label, o.httpMetadata.contentType, o.version === a.version]),
                            truncated:first.truncated, rest:rest.objects.map(o => o.key), prefixes:rest.delimitedPrefixes,
                            after: after.objects.map(o => [o.key, o.httpMetadata === undefined, o.customMetadata === undefined]),
                            remaining: (await bucket.list({prefix:'page/'})).objects.length,
                            other: (await env.OTHER.head('page/c')) !== null, tooMany, intact, fullBatch,
                        });
                    } catch (error) { return new Response(String(error.stack), {status: 500}); }
                }
                if (path === '/multipart') {
                    try {
                        const bucket = env.PHOTOS;
                        const upload = await bucket.createMultipartUpload('multipart/doc', {
                            customMetadata: {Folder:'archive'}, httpMetadata: {contentType: 'text/plain', contentEncoding: 'gzip'},
                        });
                        const initiated = Date.now();
                        const key = upload.key;
                        let wrongBucketRejected = false;
                        try { await env.OTHER.resumeMultipartUpload(key, upload.uploadId).uploadPart(1, 'wrong bucket'); }
                        catch { wrongBucketRejected = true; }
                        const resumed = bucket.resumeMultipartUpload(key, upload.uploadId);
                        const first = await resumed.uploadPart(1, new Uint8Array(5 * 1024 * 1024).fill(97));
                        const second = await resumed.uploadPart(2, 'tail');
                        const before = await bucket.head(key);
                        await new Promise(resolve => setTimeout(resolve, 1100));
                        const complete = await resumed.complete([first, second]);
                        const head = await bucket.head(key);
                        const conditional = await bucket.get(key, {onlyIf:{uploadedAfter:complete.uploaded}});
                        const ranged = await bucket.get(key, {range:{suffix:6}});
                        const abandoned = await bucket.createMultipartUpload('abandoned');
                        await abandoned.uploadPart(1, 'discard');
                        await abandoned.abort();
                        let aborted = false;
                        try { await abandoned.uploadPart(2, 'cannot write'); } catch { aborted = true; }
                        return Response.json({
                            before, aborted, wrongBucketRejected, absent: (await bucket.head('abandoned')) === null,
                            size: complete.size, version: complete.version === ranged.version,
                            timestamp: complete.uploaded.getTime() === head.uploaded.getTime() &&
                                complete.uploaded.getTime() <= initiated && !('body' in conditional),
                            metadata: complete.customMetadata, contentEncoding: ranged.httpMetadata.contentEncoding,
                            range: await ranged.text(),
                        });
                    } catch (error) { return new Response(String(error.stack), {status: 500}); }
                }
                if (path === '/write-race') {
                    await env.PHOTOS.put('condition-race', new URL(request.url).searchParams.get('value'));
                    return new Response('written');
                }
                if (path === '/read-race') {
                    try {
                        const result = await env.PHOTOS.get('condition-race', {range:{offset:1,length:2}, onlyIf:{etagMatches:'*'}});
                        return new Response('body' in result ? await result.text() : 'false precondition');
                    } catch (error) { return new Response(String(error.stack), {status:500}); }
                }
                if (path === '/complete-race') {
                    try {
                        const upload = await env.PHOTOS.createMultipartUpload('complete-race', {customMetadata:{revision:'original'}});
                        const part = await upload.uploadPart(1, 'hello');
                        const object = await upload.complete([part]);
                        return Response.json([object.size, object.customMetadata.revision]);
                    } catch (error) { return new Response(String(error.stack), {status:500}); }
                }
                if (path === '/delete-race') {
                    await env.PHOTOS.delete('complete-race');
                    return new Response('deleted');
                }
                if (path === '/path-shapes') {
                    try {
                        const keys = ['shape/%2e%2e', 'shape/trailing/'];
                        for (const [index, key] of keys.entries()) await env.PHOTOS.put(key, String(index));
                        const dot = await env.PHOTOS.get(keys[0]);
                        const trailing = await env.PHOTOS.get(keys[1]);
                        const rejected = [];
                        for (const key of ['../other/hidden', 'shape//double', '/shape/leading']) {
                            try { await env.PHOTOS.put(key, 'no'); } catch { rejected.push(key); }
                        }
                        const listed = (await env.PHOTOS.list({prefix:'shape/'})).objects.map(o => o.key);
                        return Response.json([await dot.text(), await trailing.text(), rejected, listed]);
                    } catch (error) { return new Response(String(error.stack), {status:500}); }
                }
                if (path === '/write') {
                    const result = await env.PHOTOS.put(key, 'hello');
                    return new Response(result.key);
                }
                if ((await env.OTHER.head(key)) !== null) return new Response('bucket leak', { status: 500 });
                const result = await env.PHOTOS.get(key);
                return result ? new Response(result.body) : new Response(null, {status: 404});
            } };
        "# },
        "config": {
            "compatibility_date": "2026-09-01",
            "r2_buckets": [
                {"binding": "PHOTOS", "bucket_name": "photos"},
                {"binding": "OTHER", "bucket_name": "other"},
            ],
        },
    }));
    let (status, response) = daemon.request(
        "POST",
        "/apps/shop/commit",
        Some(only_worker("shop", &artifact)),
    );
    assert_eq!(status, 200, "{response}\n{}", daemon.logs());
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(app["storageCredentials"]["state"], "issued");
    assert_eq!(daemon.app_get("shop", "/read"), (404, String::new()));
    assert_eq!(
        daemon.app_get("shop", "/write"),
        (200, "raw/雪 ?#%+name".into())
    );
    assert_eq!(daemon.app_get("shop", "/read"), (200, "hello".into()));
    assert_eq!(
        store.keys("shop/buckets/photos"),
        ["shop/buckets/photos/raw/雪 ?#%+name"]
    );
    let address = format!("127.0.0.1:{}", app["port"]);
    let read = |path| {
        try_http_get(&address, &address, path, Some(Duration::from_secs(15)))
            .unwrap_or_else(|error| panic!("{error}\n{}", daemon.logs()))
    };
    assert_eq!(read("/write-race?value=aaaa").status, 200);
    proxy.hold_first_response_matching(&format!(
        "HEAD /{}/shop/buckets/photos/condition-race",
        store.name
    ));
    thread::scope(|scope| {
        let pending = scope.spawn(|| read("/read-race"));
        wait_until("conditional HEAD response", Duration::from_secs(5), || {
            proxy.holding_response().then_some(())
        });
        let overwrite = read("/write-race?value=bbbb");
        proxy.forward_held_response();
        assert_eq!(overwrite.status, 200);
        let result = pending.join().unwrap();
        assert_eq!((result.status, result.body.as_str()), (200, "bb"));
    });
    proxy.hold_first_response_matching(&format!(
        "POST /{}/shop/buckets/photos/complete-race?uploadId=",
        store.name
    ));
    thread::scope(|scope| {
        let pending = scope.spawn(|| read("/complete-race"));
        wait_until(
            "successful CompleteMultipartUpload response",
            Duration::from_secs(5),
            || proxy.holding_response().then_some(()),
        );
        let deletion = read("/delete-race");
        proxy.forward_held_response();
        assert_eq!(deletion.status, 200);
        let result = pending.join().unwrap();
        assert_eq!(
            (result.status, result.body.as_str()),
            (200, r#"[5,"original"]"#)
        );
    });
    let response = try_http_get(
        &address,
        &address,
        "/path-shapes",
        Some(std::time::Duration::from_secs(15)),
    )
    .unwrap_or_else(|error| panic!("{error}\n{}", daemon.logs()));
    assert_eq!(response.status, 200, "{}\n{}", response.body, daemon.logs());
    assert_eq!(
        response.body,
        r#"["0","1",["../other/hidden","shape//double","/shape/leading"],["shape/%2e%2e","shape/trailing/"]]"#
    );
    let response = try_http_get(
        &address,
        &address,
        "/options",
        Some(std::time::Duration::from_secs(15)),
    )
    .unwrap_or_else(|error| panic!("{error}\n{}", daemon.logs()));
    assert_eq!(response.status, 200, "{}\n{}", response.body, daemon.logs());
    let options: serde_json::Value = serde_json::from_str(&response.body).unwrap();
    assert_eq!(
        options,
        json!({
            "overwritten": null, "size": 10, "range": {"offset": 2, "length": 3}, "text": "cde",
        "copySize": 3, "copy": "cde",
            "suffix": "ij", "fromHeader": "defghij", "invalidHeader": "abcdefghij",
            "sameSecond": "abcdefghij", "unsatisfiable": true, "condition": true,
            "metadata": {"Mixed-Case": "雪", "key with spaces": "works"},
            "http": {"contentType": "text/plain", "contentLanguage": "en", "contentDisposition": "attachment",
                "cacheControl": "max-age=60", "cacheExpiry": "2030-01-02T00:00:00.000Z"},
            "md5": "a925576942e94b2ef57a066101b48876", "uploaded": true, "version": true,
        })
    );
    let response = try_http_get(
        &address,
        &address,
        "/list-delete",
        Some(std::time::Duration::from_secs(15)),
    )
    .unwrap_or_else(|error| panic!("{error}\n{}", daemon.logs()));
    assert_eq!(response.status, 200, "{}\n{}", response.body, daemon.logs());
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&response.body).unwrap(),
        json!({
            "first": [["page/a & 雪", "雪", "text/plain", true]], "truncated": true,
            "rest": ["page/z"], "prefixes": ["page/deep/"], "after": [["page/z", true, true]],
            "remaining": 0, "other": true, "tooMany": true, "intact": true, "fullBatch": true,
        })
    );
    let response = try_http_get(
        &address,
        &address,
        "/multipart",
        Some(std::time::Duration::from_secs(25)),
    )
    .unwrap_or_else(|error| panic!("{error}\n{}", daemon.logs()));
    assert_eq!(response.status, 200, "{}\n{}", response.body, daemon.logs());
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&response.body).unwrap(),
        json!({
            "before": null, "aborted": true, "wrongBucketRejected": true, "absent": true, "size": 5 * 1024 * 1024 + 4,
            "version": true, "timestamp": true, "metadata": {"Folder":"archive"}, "contentEncoding": "gzip", "range":"aatail",
        })
    );
    wait_until("multipart receipt cleanup", Duration::from_secs(5), || {
        store.keys("shop/r2-multipart").is_empty().then_some(())
    });
}
