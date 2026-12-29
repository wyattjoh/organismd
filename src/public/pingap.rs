//! Pingap's side of the public endpoint: how organismd runs it and the
//! config files it reads, checked against Pingap 0.15.0's source.
//!
//! Pingap runs in separation mode (`-c "<dir>?separation"`): every
//! `**/*.toml` under the directory is read as one document, each file
//! holding full `[category.name]` tables. With `--autoreload` it polls the
//! files every `basic.auto_restart_check_interval` and applies upstreams,
//! locations and a server's `locations` list without a restart; a new
//! server, or a change to a server's own fields or to `basic`, needs one.
//! So `basic.toml` and the one server, `servers/public.toml`, are written
//! before Pingap starts, and each route is an upstream and a location,
//! listed by the server.
//!
//! A location's `host` takes effect only when the server's list changes, so
//! a route's name hashes its hostname too: a new hostname is a new name.
//! Pingap validates the whole set and keeps the old config when a step is
//! invalid, so files are written in an order that is valid at every step:
//! upstreams and locations before the server lists them, and the server
//! before the locations it dropped are deleted.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, bail};
use sha2::{Digest as _, Sha256};
use tokio::process::Command;

use super::{Routes, write_atomic};

/// How often Pingap reads its config files.
const POLL: &str = "2s";
/// How long Pingap may take to serve a changed route: its poll, with a
/// margin for reading and applying the files.
pub(super) const RELOAD_GRACE: Duration = Duration::from_secs(5);
/// The oldest Pingap whose separation mode and reload organismd relies on.
const MIN_VERSION: (u64, u64, u64) = (0, 15, 0);
/// The one server, which every route is a location of.
const SERVER: &str = "public";
/// Where Pingap keeps files that aren't config, beside its config dir.
const RUN_DIR: &str = "pingap-run";

/// Refuses a `pingap` on PATH older than [`MIN_VERSION`].
pub(super) fn check_version() -> anyhow::Result<()> {
    let output = std::process::Command::new("pingap")
        .arg("--version")
        .output()
        .context("run `pingap --version`; is pingap on PATH?")?;
    if !output.status.success() {
        bail!(
            "`pingap --version` failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    // `pingap 0.15.0 (<sha>, tls=…)`
    let stdout = String::from_utf8_lossy(&output.stdout);
    let found = stdout.split_whitespace().nth(1).unwrap_or("");
    let mut parts = found.split(['.', '-']).map(str::parse::<u64>);
    let version = match (parts.next(), parts.next(), parts.next()) {
        (Some(Ok(major)), Some(Ok(minor)), Some(Ok(patch))) => (major, minor, patch),
        _ => bail!("`pingap --version` printed no version organismd understands: {stdout:?}"),
    };
    if version < MIN_VERSION {
        let (major, minor, patch) = MIN_VERSION;
        bail!(
            "pingap on PATH is version {found}, but organismd needs {major}.{minor}.{patch} or newer; install a newer pingap"
        );
    }
    Ok(())
}

/// Points `command` at the config in `config_dir`, writing the files Pingap
/// reads only at start first; Pingap itself must not be running yet.
pub(super) fn prepare(
    command: &mut Command,
    config_dir: &Path,
    listen: &SocketAddr,
) -> anyhow::Result<()> {
    let run = config_dir.with_file_name(RUN_DIR);
    for dir in [config_dir, &config_dir.join("servers"), &run] {
        create_dir(dir)?;
    }
    write_if_changed(&config_dir.join("basic.toml"), &basic(&run))?;
    let server = config_dir.join("servers").join(format!("{SERVER}.toml"));
    if !server.exists() {
        write_if_changed(&server, &server_file(listen, &[]))?;
    } else {
        // Keeps the routes it lists, with the listener as configured now.
        let names = listed(config_dir)?;
        write_if_changed(&server, &server_file(listen, &names))?;
    }
    command
        .arg("-c")
        .arg(format!("{}?separation", config_dir.display()))
        .arg("--autoreload")
        // No certificate is Pingap's to manage: the tunnel terminates TLS.
        .env("PINGAP_DISABLE_ACME", "1");
    Ok(())
}

/// `basic.toml`: a short poll, a quick stop (the Instances have drained before
/// Pingap stops), and Pingap's own files kept out of `/run` and `/tmp`.
fn basic(run: &Path) -> String {
    format!(
        "# Written by organismd.\n[basic]\npid_file = {pid}\nupgrade_sock = {sock}\ngrace_period = \"1s\"\ngraceful_shutdown_timeout = \"5s\"\nauto_restart_check_interval = \"{POLL}\"\nlog_level = \"INFO\"\n",
        pid = quote(&run.join("pingap.pid").display().to_string()),
        sock = quote(&run.join("pingap_upgrade.sock").display().to_string()),
    )
}

/// The server listening on `listen` with the locations `names`.
fn server_file(listen: &SocketAddr, names: &[String]) -> String {
    let locations: Vec<String> = names.iter().map(|name| quote(name)).collect();
    format!(
        "# Written by organismd.\n[servers.{SERVER}]\naddr = {addr}\naccess_log = \"combined\"\nlocations = [{locations}]\n",
        addr = quote(&listen.to_string()),
        locations = locations.join(", "),
    )
}

/// The name of App `app`'s route to `hostname`: its location's and its
/// upstream's. Hashed, since a name may hold no dot, and with the hostname
/// in it, since Pingap takes up a changed host only under a new name.
fn route_name(app: &str, hostname: &str) -> String {
    format!("{}-{}", app_prefix(app), &hash(hostname)[..8])
}

/// What every route name of App `app` starts with.
fn app_prefix(app: &str) -> String {
    format!("app-{}", &hash(app)[..12])
}

fn hash(text: &str) -> String {
    crate::token::hex(&Sha256::digest(text.as_bytes()))
}

/// The headers Tailscale Serve sets to name a tailnet caller. Nothing
/// reaching a Worker through Pingap came through Serve, so each route sets
/// them empty: Pingap can only overwrite a header, and a client (or
/// another process on this host, such as an unconfined Instance) could
/// otherwise forge one.
const IDENTITY_HEADERS: [&str; 6] = [
    "tailscale-user-login",
    "tailscale-user-name",
    "tailscale-user-profile-pic",
    "tailscale-app-capabilities",
    "tailscale-headers-info",
    "tailscale-funnel-request",
];

/// The location proxying `hostname` to the upstream of the same name. The
/// tunnel speaks plain HTTP to Pingap, so the scheme is set, a client's own
/// `X-Forwarded-For` is replaced with the address Cloudflare saw, and the
/// [`IDENTITY_HEADERS`] are blanked.
fn location_file(app: &str, name: &str, hostname: &str) -> String {
    let headers = [
        "x-forwarded-proto:https",
        "x-forwarded-for:$http_cf_connecting_ip",
    ]
    .into_iter()
    .map(str::to_string)
    .chain(IDENTITY_HEADERS.iter().map(|header| format!("{header}:")))
    .map(|header| quote(&header))
    .collect::<Vec<_>>()
    .join(", ");
    format!(
        "# Written by organismd: App {app}, {hostname}.\n[locations.{name}]\nhost = {host}\nupstream = {upstream}\nproxy_set_headers = [{headers}]\n",
        host = quote(hostname),
        upstream = quote(name),
    )
}

/// The upstream: the App's Instance on its loopback public port.
fn upstream_file(app: &str, name: &str, port: u16) -> String {
    format!(
        "# Written by organismd: App {app}.\n[upstreams.{name}]\naddrs = [\"127.0.0.1:{port}\"]\nconnection_timeout = \"3s\"\n"
    )
}

/// A TOML basic string. Everything organismd writes is a DNS name, an
/// address, a path or a hex name, so only quotes and backslashes need
/// escaping.
fn quote(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Writes the routes into `config_dir`, leaving every other route's files
/// gone. A draining route is kept only while its files exist, never added:
/// its App's delete removes it once the Instance has stopped.
pub(super) fn write(config_dir: &Path, listen: &SocketAddr, routes: &Routes) -> anyhow::Result<()> {
    let locations = config_dir.join("locations");
    let upstreams = config_dir.join("upstreams");
    for dir in [&locations, &upstreams, &config_dir.join("servers")] {
        create_dir(dir)?;
    }
    let mut wanted = BTreeMap::new();
    for (app, route) in routes {
        for hostname in &route.hostnames {
            let name = route_name(app, hostname);
            if route.draining && !locations.join(format!("{name}.toml")).exists() {
                continue;
            }
            wanted.insert(name, (app, route.port, hostname));
        }
    }
    for (name, (app, port, hostname)) in &wanted {
        write_if_changed(
            &upstreams.join(format!("{name}.toml")),
            &upstream_file(app, name, *port),
        )?;
        write_if_changed(
            &locations.join(format!("{name}.toml")),
            &location_file(app, name, hostname),
        )?;
    }
    let names: Vec<String> = wanted.keys().cloned().collect();
    write_if_changed(
        &config_dir.join("servers").join(format!("{SERVER}.toml")),
        &server_file(listen, &names),
    )?;
    for dir in [&locations, &upstreams] {
        remove_unwanted(dir, |name| wanted.contains_key(name))?;
    }
    Ok(())
}

/// Drops App `app`'s routes from `config_dir`: from the server's list, then
/// their files. Returns whether it had any.
pub(super) fn remove(config_dir: &Path, listen: &SocketAddr, app: &str) -> anyhow::Result<bool> {
    let prefix = format!("{}-", app_prefix(app));
    let names = listed(config_dir)?;
    let kept: Vec<String> = (names.iter())
        .filter(|name| !name.starts_with(&prefix))
        .cloned()
        .collect();
    let server = config_dir.join("servers").join(format!("{SERVER}.toml"));
    if kept.len() != names.len() {
        write_if_changed(&server, &server_file(listen, &kept))?;
    }
    let mut removed = kept.len() != names.len();
    for dir in ["locations", "upstreams"] {
        removed |= remove_unwanted(&config_dir.join(dir), |name| !name.starts_with(&prefix))?;
    }
    Ok(removed)
}

/// The route names the location files in `config_dir` hold, sorted.
fn listed(config_dir: &Path) -> anyhow::Result<Vec<String>> {
    let dir = config_dir.join("locations");
    let mut names: Vec<String> = match std::fs::read_dir(&dir) {
        Ok(entries) => entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                Some(name.strip_suffix(".toml")?.to_string())
            })
            .collect(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error).with_context(|| format!("list {}", dir.display())),
    };
    names.sort();
    Ok(names)
}

/// Deletes every `.toml` file in `dir` whose name `keep` refuses; returns
/// whether it deleted any.
fn remove_unwanted(dir: &Path, keep: impl Fn(&str) -> bool) -> anyhow::Result<bool> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).with_context(|| format!("list {}", dir.display())),
    };
    let mut removed = false;
    for entry in entries.flatten() {
        let file = entry.file_name();
        let Some(name) = file.to_str().and_then(|file| file.strip_suffix(".toml")) else {
            continue;
        };
        if keep(name) {
            continue;
        }
        let path = entry.path();
        std::fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))?;
        removed = true;
    }
    Ok(removed)
}

fn write_if_changed(path: &Path, contents: &str) -> anyhow::Result<()> {
    if std::fs::read_to_string(path).is_ok_and(|current| current == contents) {
        return Ok(());
    }
    write_atomic(path, contents.as_bytes())
}

fn create_dir(dir: &Path) -> anyhow::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("create {}", dir.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::public::Route;

    fn route(hostname: &str, port: u16, draining: bool) -> Route {
        Route {
            hostnames: vec![hostname.to_string()],
            port,
            draining,
        }
    }

    fn files(dir: &Path, sub: &str) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir.join(sub))
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn writes_one_location_and_upstream_per_route_and_lists_them() {
        let dir = tempfile::TempDir::new().unwrap();
        let config = dir.path().join("pingap");
        let listen: SocketAddr = "127.0.0.1:8787".parse().unwrap();
        let mut command = Command::new("pingap");
        prepare(&mut command, &config, &listen).unwrap();
        let basic = std::fs::read_to_string(config.join("basic.toml")).unwrap();
        assert!(
            basic.contains("auto_restart_check_interval = \"2s\""),
            "{basic}"
        );

        let routes = Routes::from([
            ("shop".to_string(), route("shop.example.com", 20000, false)),
            ("blog".to_string(), route("blog.example.com", 20004, false)),
        ]);
        write(&config, &listen, &routes).unwrap();
        let shop = route_name("shop", "shop.example.com");
        let location =
            std::fs::read_to_string(config.join(format!("locations/{shop}.toml"))).unwrap();
        assert!(
            location.contains("host = \"shop.example.com\""),
            "{location}"
        );
        // Pingap reads `name:` as the header set to an empty value.
        let headers = location
            .lines()
            .find_map(|line| line.strip_prefix("proxy_set_headers = "));
        assert_eq!(
            headers,
            Some(concat!(
                r#"["x-forwarded-proto:https", "x-forwarded-for:$http_cf_connecting_ip", "#,
                r#""tailscale-user-login:", "tailscale-user-name:", "#,
                r#""tailscale-user-profile-pic:", "tailscale-app-capabilities:", "#,
                r#""tailscale-headers-info:", "tailscale-funnel-request:"]"#,
            )),
            "{location}"
        );
        let upstream =
            std::fs::read_to_string(config.join(format!("upstreams/{shop}.toml"))).unwrap();
        assert!(
            upstream.contains("addrs = [\"127.0.0.1:20000\"]"),
            "{upstream}"
        );
        let server = std::fs::read_to_string(config.join("servers/public.toml")).unwrap();
        assert!(server.contains(&format!("\"{shop}\"")), "{server}");
        assert!(server.contains("addr = \"127.0.0.1:8787\""), "{server}");
        assert_eq!(files(&config, "locations").len(), 2);

        // A new hostname is a new name; the old one's files go.
        let routes = Routes::from([("shop".to_string(), route("store.example.com", 20002, false))]);
        write(&config, &listen, &routes).unwrap();
        let store = route_name("shop", "store.example.com");
        assert_eq!(files(&config, "locations"), [format!("{store}.toml")]);
        assert_eq!(files(&config, "upstreams"), [format!("{store}.toml")]);
        let server = std::fs::read_to_string(config.join("servers/public.toml")).unwrap();
        assert!(!server.contains(&shop), "{server}");
    }

    #[test]
    fn a_draining_route_is_kept_but_never_added_and_removal_drops_it() {
        let dir = tempfile::TempDir::new().unwrap();
        let config = dir.path().join("pingap");
        let listen: SocketAddr = "127.0.0.1:8787".parse().unwrap();
        let draining = Routes::from([("shop".to_string(), route("shop.example.com", 20000, true))]);
        write(&config, &listen, &draining).unwrap();
        assert!(files(&config, "locations").is_empty());

        let live = Routes::from([("shop".to_string(), route("shop.example.com", 20000, false))]);
        write(&config, &listen, &live).unwrap();
        write(&config, &listen, &draining).unwrap();
        assert_eq!(files(&config, "locations").len(), 1);

        assert!(remove(&config, &listen, "shop").unwrap());
        assert!(files(&config, "locations").is_empty());
        assert!(files(&config, "upstreams").is_empty());
        let server = std::fs::read_to_string(config.join("servers/public.toml")).unwrap();
        assert!(server.contains("locations = []"), "{server}");
        write(&config, &listen, &draining).unwrap();
        assert!(files(&config, "locations").is_empty());
        assert!(!remove(&config, &listen, "shop").unwrap());
    }

    #[test]
    fn route_names_are_per_app_and_hostname() {
        let a = route_name("a", "a.example.com");
        assert!(a.starts_with(&format!("{}-", app_prefix("a"))));
        assert!(!route_name("a-b", "a.example.com").starts_with(&app_prefix("a")));
        assert!(!a.contains('.'));
    }
}
