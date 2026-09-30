//! WebSockets through Ingress: a Worker's own socket, a Durable Object's
//! hibernatable one, a clean close, an unknown Host, and a Node replaced
//! under an open socket.

mod harness;

use std::net::TcpStream;
use std::time::{Duration, Instant};

use harness::{Daemon, Harness};
use serde_json::{Value, json};
use tungstenite::protocol::CloseFrame;
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::{Message, WebSocket};

const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// A Worker that echoes on its own socket at `/`, and at `/room` hands the
/// upgrade to a Durable Object that accepts it as hibernatable and answers
/// each message with a count kept in its storage.
const WORKER: &str = r#"
export class Room {
  constructor(state) { this.state = state; }
  async fetch(request) {
    const pair = new WebSocketPair();
    this.state.acceptWebSocket(pair[0]);
    return new Response(null, { status: 101, webSocket: pair[1] });
  }
  async webSocketMessage(ws, message) {
    const count = ((await this.state.storage.get("count")) ?? 0) + 1;
    await this.state.storage.put("count", count);
    ws.send(`room ${count}: ${message}`);
  }
  async webSocketClose(ws, code, reason) { ws.close(code, reason); }
}

export default {
  async fetch(request, env) {
    if (request.headers.get("Upgrade")?.toLowerCase() !== "websocket") {
      return new Response("websocket upgrade required", { status: 426 });
    }
    if (new URL(request.url).pathname === "/room") {
      return env.ROOM.get(env.ROOM.idFromName("room")).fetch(request);
    }
    const pair = new WebSocketPair();
    const server = pair[1];
    server.accept();
    server.addEventListener("message", (event) => server.send(`echo: ${event.data}`));
    server.addEventListener("close", (event) => server.close(event.code, event.reason));
    return new Response(null, { status: 101, webSocket: pair[0] });
  },
};
"#;

fn artifact() -> Value {
    json!({
        "module": { "name": "worker.js", "content": WORKER },
        "config": {
            "compatibility_date": "2026-09-01",
            "durable_objects": { "bindings": [{ "name": "ROOM", "class_name": "Room" }] },
            "migrations": [{ "tag": "v1", "new_sqlite_classes": ["Room"] }],
        },
    })
}

fn deploy(daemon: &Daemon, name: &str, hosts: &[&str]) {
    let (status, body) = daemon.request(
        "POST",
        "/apps",
        Some(json!({ "name": name, "hosts": hosts })),
    );
    assert_eq!(status, 201, "create {name}: {body}\n{}", daemon.logs());
    let (status, body) = daemon.request("POST", "/artifacts", Some(artifact()));
    assert_eq!(status, 201, "stage: {body}");
    let (status, body) = daemon.request(
        "POST",
        &format!("/apps/{name}/commit"),
        Some(json!({ "artifact": body["id"] })),
    );
    assert_eq!(status, 200, "commit: {body}\n{}", daemon.logs());
}

fn connect(
    daemon: &Daemon,
    host: &str,
    path: &str,
) -> Result<WebSocket<TcpStream>, tungstenite::Error> {
    let stream = TcpStream::connect(daemon.ingress_address()).expect("connect to Ingress");
    stream.set_read_timeout(Some(READ_TIMEOUT)).unwrap();
    let request = tungstenite::http::Request::builder()
        .uri(format!("ws://{host}{path}"))
        .header("Host", host)
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header(
            "Sec-WebSocket-Key",
            tungstenite::handshake::client::generate_key(),
        )
        .body(())
        .unwrap();
    match tungstenite::client(request, stream) {
        Ok((socket, response)) => {
            assert_eq!(response.status(), 101);
            Ok(socket)
        }
        Err(tungstenite::HandshakeError::Failure(error)) => Err(error),
        Err(tungstenite::HandshakeError::Interrupted(_)) => panic!("a blocking handshake"),
    }
}

fn exchange(socket: &mut WebSocket<TcpStream>, message: &str) -> String {
    socket.send(Message::text(message)).expect("send");
    loop {
        match socket.read().expect("read the answer") {
            Message::Text(text) => return text.to_string(),
            Message::Ping(_) | Message::Pong(_) => {}
            other => panic!("expected a text answer, got {other:?}"),
        }
    }
}

/// Closes with 1000 and waits for the peer's Close, which ends the stream.
fn close_cleanly(mut socket: WebSocket<TcpStream>) {
    socket
        .close(Some(CloseFrame {
            code: CloseCode::Normal,
            reason: "done".into(),
        }))
        .expect("send Close");
    loop {
        match socket.read() {
            Ok(Message::Close(frame)) => {
                let frame = frame.expect("the Close has a code");
                assert_eq!(frame.code, CloseCode::Normal);
            }
            Ok(_) => {}
            Err(tungstenite::Error::ConnectionClosed) => return,
            Err(error) => panic!("a clean close failed: {error}"),
        }
    }
}

#[test]
fn a_worker_websocket_echoes_through_ingress() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    deploy(&daemon, "chat", &["chat.test"]);

    let mut socket = connect(&daemon, "chat.test", "/").expect("upgrade");
    assert_eq!(exchange(&mut socket, "hello"), "echo: hello");
    assert_eq!(exchange(&mut socket, "again"), "echo: again");
    close_cleanly(socket);

    // Plain requests still reach the same Worker.
    let (status, body) = daemon.ingress("chat.test", "/");
    assert_eq!(status, 426, "{body}");
}

#[test]
fn a_durable_object_websocket_echoes_through_ingress() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    deploy(&daemon, "rooms", &["rooms.test"]);

    let mut first = connect(&daemon, "rooms.test", "/room").expect("upgrade");
    assert_eq!(exchange(&mut first, "one"), "room 1: one");
    let mut second = connect(&daemon, "ROOMS.test", "/room").expect("upgrade");
    assert_eq!(exchange(&mut second, "two"), "room 2: two");
    assert_eq!(exchange(&mut first, "three"), "room 3: three");
    close_cleanly(first);
    close_cleanly(second);
}

#[test]
fn an_upgrade_to_an_unknown_host_is_refused() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);

    match connect(&daemon, "nobody.test", "/") {
        Err(tungstenite::Error::Http(response)) => assert_eq!(response.status(), 404),
        Err(error) => panic!("expected a 404, got {error}"),
        Ok(_) => panic!("an unknown Host upgraded"),
    }
}

#[test]
fn replacing_a_node_closes_its_websockets() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    deploy(&daemon, "live", &["live.test"]);

    let mut worker = connect(&daemon, "live.test", "/").expect("upgrade");
    assert_eq!(exchange(&mut worker, "before"), "echo: before");
    let mut room = connect(&daemon, "live.test", "/room").expect("upgrade");
    assert_eq!(exchange(&mut room, "before"), "room 1: before");

    // A changed env replaces the App's only Node. Its drain must not wait on
    // the open sockets, and each ends as the old Node stops.
    let started = Instant::now();
    let (status, body) = daemon.request(
        "PATCH",
        "/apps/live",
        Some(json!({ "env": { "CHANGED": "1" } })),
    );
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    assert!(
        started.elapsed() < Duration::from_secs(60),
        "the replacement took {:?}",
        started.elapsed()
    );
    // celld closes a stopping Node's sockets with 1012 when it sends a Close
    // at all; a single-Node replacement ends them with the connection.
    for socket in [&mut worker, &mut room] {
        loop {
            match socket.read() {
                Ok(Message::Close(frame)) => {
                    if let Some(frame) = frame {
                        assert_eq!(frame.code, CloseCode::Restart, "{}", daemon.logs());
                    }
                }
                Ok(_) => {}
                Err(tungstenite::Error::Io(error))
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    panic!("the socket stayed open after its Node was replaced");
                }
                Err(_) => break,
            }
        }
    }

    // A client reconnects to the new Node.
    let mut room = connect(&daemon, "live.test", "/room").expect("reconnect");
    assert_eq!(exchange(&mut room, "after"), "room 2: after");
    close_cleanly(room);
}
