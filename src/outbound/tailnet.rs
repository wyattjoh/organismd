//! An App's calls to the tailnet, made by its own machine (ADR 0035): the
//! filter confirms the destination in LocalAPI's status, then asks
//! `tailscaled` to `dial` the address it found there.
//!
//! The confirmation is the boundary, not `dial`, which connects from the host
//! for some addresses it should decline and answers as for a success.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, UdpSocket};
use std::path::Path;

use base64::Engine as _;
use bytes::Bytes;
use http_body_util::Empty;
use hyper::header::{self, HeaderName};
use hyper::upgrade::Upgraded;
use hyper::{Method, Request, StatusCode};
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use tokio::net::UnixStream;

use super::Failure;
use super::policy::{Call, Policy, Reason, Target, tailnet_host};
use crate::tailscale::LOCALAPI_HOST;

/// More than the status of a tailnet of tens of thousands of machines.
const MAX_ANSWER: usize = 64 * 1024 * 1024;
const UNSEEN: Failure = Failure::Refused(Reason::Unseen);

/// Connects to `target` from the machine whose LocalAPI is at `socket`, and
/// returns its whole name too, which its certificate names, and the address it
/// dialed. The connection ends both ways as soon as either side ends it.
pub(super) async fn dial(
    policy: &Policy,
    socket: &Path,
    target: &Target,
    port: u16,
    call: Call,
) -> Result<(String, IpAddr, TokioIo<Upgraded>), Failure> {
    let (name, address) = confirm(policy, socket, target, port, call).await?;
    let request = Request::builder()
        .method(Method::POST)
        .uri("/localapi/v0/dial")
        .header(header::HOST, LOCALAPI_HOST)
        .header(header::CONNECTION, "upgrade")
        .header(header::UPGRADE, "ts-dial")
        .header("Dial-Host", address.to_string())
        .header("Dial-Port", port)
        .header("Dial-Network", "tcp")
        .body(Empty::<Bytes>::new())
        .map_err(|_| Failure::Unreached)?;
    let stream = (UnixStream::connect(socket).await).map_err(|_| Failure::Unreached)?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|_| Failure::Unreached)?;
    // Ends with `sender` unless it is upgraded.
    tokio::spawn(connection.with_upgrades());
    let response = (sender.send_request(request).await).map_err(|_| Failure::Unreached)?;
    match response.status() {
        StatusCode::SWITCHING_PROTOCOLS => hyper::upgrade::on(response)
            .await
            .map(|stream| (name, address, TokioIo::new(stream)))
            .map_err(|_| Failure::Unreached),
        // "Dial it yourself", which would leave as the host.
        status if status.is_success() || response.headers().contains_key(DIAL_SELF) => Err(UNSEEN),
        _ => Err(Failure::Unreached),
    }
}

const DIAL_SELF: HeaderName = HeaderName::from_static("dial-self");

/// Whether an interface of this host has `address` now: only such a one can be
/// bound, unless the host allows others (`ip_nonlocal_bind`), where every
/// address passes for one. Any doubt counts as yes. A UDP socket, since the
/// Sandbox lets the filter bind no TCP port.
fn on_this_host(address: IpAddr) -> bool {
    match UdpSocket::bind((address, 0)) {
        Ok(_) => true,
        Err(error) => {
            error.kind() != ErrorKind::AddrNotAvailable
                // A host without IPv6 has none of its addresses.
                && error.raw_os_error() != Some(libc::EAFNOSUPPORT)
        }
    }
}

/// The whole name and the address of `target`, as the machine sees the
/// tailnet now.
async fn confirm(
    policy: &Policy,
    socket: &Path,
    target: &Target,
    port: u16,
    call: Call,
) -> Result<(String, IpAddr), Failure> {
    let mut status = Status::read(socket).await?;
    let name = status.name_of(target).ok_or(UNSEEN)?;
    let mut answers = Vec::new();
    if target.worker {
        answers = lookup(socket, &name).await?;
        // The status last, so nothing it lists is older than the lookup.
        status = Status::read(socket).await?;
    }
    status
        .confirmed(policy, target, &name, &answers, port, call)
        .map(|address| (name, address))
        .map_err(Failure::Refused)
}

/// Whether `address`, which was dialed for `target`, is the one the machine
/// would dial for it now; not when its status can't be read. This is
/// [`confirm`] with one read: the lookup that gave a Service's address isn't
/// repeated, only that an approved host still serves it there.
pub(super) async fn still_at(
    policy: &Policy,
    socket: &Path,
    target: &Target,
    address: IpAddr,
    port: u16,
    call: Call,
) -> bool {
    let Ok(status) = Status::read(socket).await else {
        return false;
    };
    let Some(name) = status.name_of(target) else {
        return false;
    };
    status.confirmed(policy, target, &name, &[address], port, call) == Ok(address)
}

/// The parts of `GET /localapi/v0/status` a confirmation takes.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Status {
    backend_state: String,
    #[serde(rename = "MagicDNSSuffix", default)]
    magic_dns_suffix: String,
    #[serde(rename = "Self", default)]
    own: Option<Peer>,
    #[serde(default)]
    peer: Option<BTreeMap<String, Peer>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Peer {
    #[serde(rename = "DNSName", default)]
    dns_name: String,
    #[serde(rename = "TailscaleIPs", default)]
    addresses: Option<Vec<IpAddr>>,
    /// The prefixes routed to it, its own addresses among them.
    #[serde(rename = "AllowedIPs", default)]
    routes: Option<Vec<String>>,
    #[serde(default)]
    in_network_map: bool,
    /// Listed only because it may call this machine.
    #[serde(default)]
    sharee_node: bool,
}

impl Status {
    async fn read(socket: &Path) -> Result<Self, Failure> {
        let status: Self = get(socket, "/localapi/v0/status").await?;
        match status.backend_state.as_str() {
            "Running" => Ok(status),
            _ => Err(Failure::Unreached),
        }
    }

    /// The whole name of `target`, if the tailnet's suffix is the one the
    /// call gave.
    fn name_of(&self, target: &Target) -> Option<String> {
        let suffix = self.magic_dns_suffix.trim_matches('.').to_ascii_lowercase();
        let given = target.suffix.as_deref().unwrap_or(&suffix);
        (!suffix.is_empty() && given == suffix).then(|| format!("{}.{suffix}", target.label))
    }

    fn peers(&self) -> impl Iterator<Item = &Peer> {
        (self.peer.iter().flat_map(BTreeMap::values))
            .filter(|peer| peer.in_network_map && !peer.sharee_node)
    }

    /// Whether `address` may be dialed for a peer or Service that has it:
    /// never the machine's own, which leads to the host's loopback.
    fn may_dial(&self, address: IpAddr) -> bool {
        let own = self
            .own
            .iter()
            .flat_map(|own| own.addresses.iter().flatten());
        // Without its own addresses nothing can be told from them.
        let mut own = own.peekable();
        own.peek().is_some() && !own.any(|own| *own == address) && tailnet_host(address)
    }

    /// The address to dial for `target`, whose whole name is `name` and, for
    /// a Worker, resolves to `answers`, or why it is refused.
    ///
    /// A Worker has a Service, or is the Primary Worker of an App whose
    /// machine has its name. Anyone who may add a machine to the tailnet
    /// chooses its name, so one that holds a Worker's is believed only when
    /// organismd runs it, whether or not the lookup found a Service.
    fn confirmed(
        &self,
        policy: &Policy,
        target: &Target,
        name: &str,
        answers: &[IpAddr],
        port: u16,
        call: Call,
    ) -> Result<IpAddr, Reason> {
        let Some(machine) = self.machine(name) else {
            return match target.worker {
                true => self.service_address(answers).ok_or(Reason::Unseen),
                false => Err(Reason::Unseen),
            };
        };
        let addresses = machine.addresses.as_deref().unwrap_or_default();
        if target.worker {
            let believed = policy
                .app_machine(&target.label)
                .is_some_and(|own| own.addresses.iter().any(|own| addresses.contains(own)));
            if !believed {
                return Err(Reason::Ambiguous);
            }
        }
        if let Some(reason) = policy.refuse_peer(target, addresses, port, call) {
            return Err(reason);
        }
        // The host's own `tailscaled`, which organismd doesn't run.
        if let Some(reason) = policy.refuse_port(port)
            && addresses.iter().any(|address| on_this_host(*address))
        {
            return Err(reason);
        }
        (addresses.iter().copied())
            .find(|address| self.may_dial(*address))
            .ok_or(Reason::Unseen)
    }

    /// The visible machine called `name`.
    fn machine(&self, name: &str) -> Option<&Peer> {
        self.peers().find(|peer| {
            peer.dns_name
                .trim_end_matches('.')
                .eq_ignore_ascii_case(name)
        })
    }

    /// The one of `answers`, the addresses a Service's name has, that an
    /// approved host of it serves. From Tailscale's source, not yet seen on a
    /// real tailnet: status names no Service, but control routes its addresses
    /// to each approved host that the machine may see, one by one.
    fn service_address(&self, answers: &[IpAddr]) -> Option<IpAddr> {
        let routed = |address: IpAddr| {
            let route = format!("{address}/{}", if address.is_ipv4() { 32 } else { 128 });
            self.peers()
                .any(|peer| peer.routes.iter().flatten().any(|listed| *listed == route))
        };
        let machine = |address: IpAddr| {
            (self.peer.iter().flat_map(BTreeMap::values))
                .any(|peer| peer.addresses.iter().flatten().any(|own| *own == address))
        };
        (answers.iter().copied())
            .find(|address| self.may_dial(*address) && routed(*address) && !machine(*address))
    }
}

/// The addresses the machine's own MagicDNS gives `name`, never the host's.
/// They only say which address to look for in the status.
async fn lookup(socket: &Path, name: &str) -> Result<Vec<IpAddr>, Failure> {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Answer {
        #[serde(default)]
        bytes: Option<String>,
    }
    let mut addresses = Vec::new();
    for kind in ["A", "AAAA"] {
        let path = format!("/localapi/v0/dns-query?name={name}&type={kind}");
        let answer: Answer = get(socket, &path).await?;
        let message = (base64::engine::general_purpose::STANDARD)
            .decode(answer.bytes.unwrap_or_default())
            .map_err(|_| Failure::Unreached)?;
        addresses.extend(answered(&message).unwrap_or_default());
    }
    Ok(addresses)
}

/// The A and AAAA records a DNS message answers with; `None` when it is cut
/// short.
fn answered(message: &[u8]) -> Option<Vec<IpAddr>> {
    let u16_at = |at: usize| {
        Some(u16::from_be_bytes(
            message.get(at..at + 2)?.try_into().ok()?,
        ))
    };
    let after_name = |mut at: usize| loop {
        match *message.get(at)? {
            0 => return Some(at + 1),
            // A pointer ends the name.
            length if length & 0xc0 == 0xc0 => return Some(at + 2),
            length => at += 1 + usize::from(length),
        }
    };
    let mut at = 12;
    for _ in 0..u16_at(4)? {
        at = after_name(at)? + 4;
    }
    let mut addresses = Vec::new();
    for _ in 0..u16_at(6)? {
        at = after_name(at)?;
        let kind = u16_at(at)?;
        let length = usize::from(u16_at(at + 8)?);
        let data = message.get(at + 10..at + 10 + length)?;
        match kind {
            1 => addresses.push(Ipv4Addr::from(<[u8; 4]>::try_from(data).ok()?).into()),
            28 => addresses.push(Ipv6Addr::from(<[u8; 16]>::try_from(data).ok()?).into()),
            _ => {}
        }
        at += 10 + length;
    }
    Some(addresses)
}

async fn get<T: for<'de> Deserialize<'de>>(socket: &Path, path: &str) -> Result<T, Failure> {
    let stream = (UnixStream::connect(socket).await).map_err(|_| Failure::Unreached)?;
    let answer =
        crate::http::request_limited(stream, Method::GET, LOCALAPI_HOST, path, None, MAX_ANSWER)
            .await;
    match answer {
        Ok((StatusCode::OK, Some(body))) => {
            serde_json::from_slice(&body).map_err(|_| Failure::Unreached)
        }
        _ => Err(Failure::Unreached),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::outbound::policy::HostedMachine;
    use serde_json::json;

    fn target(label: &str, worker: bool) -> Target {
        Target {
            label: label.into(),
            suffix: None,
            worker,
        }
    }

    fn status() -> Status {
        let peer = |name: &str, addresses: &[&str], routes: &[&str]| {
            json!({
                "DNSName": format!("{name}.tailnet-1234.ts.net."),
                "TailscaleIPs": addresses,
                "AllowedIPs": routes,
                "InNetworkMap": true,
            })
        };
        let mut gone = peer("gone", &["100.64.0.8"], &[]);
        gone["InNetworkMap"] = json!(false);
        let mut sharee = peer("sharee", &["100.64.0.9"], &[]);
        sharee["ShareeNode"] = json!(true);
        serde_json::from_value(json!({
            "BackendState": "Running",
            "MagicDNSSuffix": "tailnet-1234.ts.net",
            "Self": peer("shop", &["100.64.0.1", "fd7a:115c:a1e0::1"], &["100.64.0.1/32"]),
            "Peer": {
                "nodekey:1": peer("db", &["100.64.0.2", "fd7a:115c:a1e0::2"], &[
                    "100.64.0.2/32", "fd7a:115c:a1e0::2/128", "100.99.0.1/32", "100.98.0.0/16",
                ]),
                "nodekey:2": peer("odd", &["192.168.1.1", "100.100.100.100", "fd7a:115c:a1e0::3"], &[]),
                "nodekey:3": peer("self", &["100.64.0.1"], &[]),
                "nodekey:4": gone,
                "nodekey:5": sharee,
            },
        }))
        .unwrap()
    }

    #[test]
    fn a_machine_is_dialed_only_at_an_address_its_peer_entry_lists() {
        let confirmed = |status: &Status, label: &str| {
            let name = format!("{label}.tailnet-1234.ts.net");
            let target = target(label, false);
            (status.confirmed(&Policy::default(), &target, &name, &[], 5432, Call::Connect))
                .map(|address| address.to_string())
        };
        let address = |label: &str| confirmed(&status(), label);
        assert_eq!(address("db").as_deref(), Ok("100.64.0.2"));
        assert_eq!(address("odd").as_deref(), Ok("fd7a:115c:a1e0::3"));
        // Its own name or address, one the map lost, one that only calls in,
        // and one that isn't listed.
        for name in ["shop", "self", "gone", "sharee", "hidden"] {
            assert_eq!(address(name), Err(Reason::Unseen), "{name}");
        }
        // A status that doesn't say what the machine's own addresses are.
        let mut blind = status();
        blind.own = None;
        assert_eq!(confirmed(&blind, "db"), Err(Reason::Unseen));
    }

    #[test]
    fn organisms_own_ports_are_refused_on_a_peer_that_is_this_host() {
        let policy = Policy {
            api_port: Some(7000),
            ..Policy::default()
        };
        // Loopback stands in for the address of the host's own tailscaled.
        let mut status = status();
        let host = Peer {
            dns_name: "host.tailnet-1234.ts.net.".into(),
            addresses: Some(vec![
                "127.0.0.1".parse().unwrap(),
                "100.64.0.10".parse().unwrap(),
            ]),
            routes: None,
            in_network_map: true,
            sharee_node: false,
        };
        (status.peer.as_mut().unwrap()).insert("nodekey:6".into(), host);
        let confirmed = |label: &str, port| {
            let name = format!("{label}.tailnet-1234.ts.net");
            let target = target(label, false);
            (status.confirmed(&policy, &target, &name, &[], port, Call::Connect))
                .map(|address| address.to_string())
        };
        assert_eq!(confirmed("host", 7000), Err(Reason::Api));
        assert_eq!(confirmed("host", 5432).as_deref(), Ok("100.64.0.10"));
        // Another host's port of that number is an ordinary one.
        assert_eq!(confirmed("db", 7000).as_deref(), Ok("100.64.0.2"));
    }

    #[test]
    fn a_machine_passes_for_a_worker_only_when_organismd_runs_it() {
        let confirmed = |hosted: &[(&str, bool, &str)], label: &str, answers: &[&str]| {
            let policy = Policy {
                hosted: (hosted.iter())
                    .map(|(name, app, address)| HostedMachine {
                        name: name.to_string(),
                        app: *app,
                        addresses: address.parse().into_iter().collect(),
                    })
                    .collect(),
                ..Policy::default()
            };
            let answers: Vec<IpAddr> = answers.iter().map(|ip| ip.parse().unwrap()).collect();
            let name = format!("{label}.tailnet-1234.ts.net");
            let target = target(label, true);
            (status().confirmed(&policy, &target, &name, &answers, 443, Call::Fetch))
                .map(|address| address.to_string())
        };
        let (service, machine) = ("100.99.0.1", "100.64.0.2");
        let found = |address: &str| Ok(address.to_string());
        assert_eq!(confirmed(&[], "reports", &[service]), found(service));
        assert_eq!(confirmed(&[], "reports", &[]), Err(Reason::Unseen));
        // Someone's machine has the name, whatever the lookup answers.
        let answers: [&[&str]; 4] = [&[service], &[machine, service], &[machine], &[]];
        for answers in answers {
            assert_eq!(confirmed(&[], "db", answers), Err(Reason::Ambiguous));
        }
        // The machine is the one organismd runs for the App of that name.
        let own = [("db", true, machine)];
        assert_eq!(confirmed(&own, "db", &[service]), found(machine));
        // It isn't: the shared node, one that took the name of the App's, and
        // one that may have, while the App's own address isn't known.
        for hosted in [
            ("db", false, machine),
            ("db", true, "100.64.0.77"),
            ("db", true, ""),
        ] {
            assert_eq!(
                confirmed(&[hosted], "db", &[service]),
                Err(Reason::Ambiguous),
                "{hosted:?}"
            );
        }
        assert_eq!(
            confirmed(&[("db", true, "100.64.0.77")], "db", &[machine]),
            Err(Reason::Ambiguous)
        );
    }

    #[test]
    fn a_service_is_dialed_only_at_an_address_routed_to_a_peer_by_itself() {
        let address = |answers: &[&str]| {
            let answers: Vec<IpAddr> = answers.iter().map(|ip| ip.parse().unwrap()).collect();
            (status().service_address(&answers)).map(|address| address.to_string())
        };
        assert_eq!(address(&["100.99.0.1"]).as_deref(), Some("100.99.0.1"));
        assert_eq!(
            address(&["fd7a:115c:a1e0::99", "100.99.0.1"]).as_deref(),
            Some("100.99.0.1")
        );
        for refused in [
            "100.99.0.2",        // no approved host
            "100.98.0.1",        // inside a route, not one of its own
            "100.64.0.2",        // a machine's
            "fd7a:115c:a1e0::2", // a machine's
            "100.64.0.1",        // the machine's own
            "100.100.100.100",
            "192.168.1.1",
            "fd7a:115c:a1e0::99", // unlisted
        ] {
            assert_eq!(address(&[refused]), None, "{refused}");
        }
    }

    #[test]
    fn a_name_takes_the_suffix_of_the_machines_own_tailnet() {
        let name = |suffix: Option<&str>| {
            status().name_of(&Target {
                label: "db".into(),
                suffix: suffix.map(str::to_string),
                worker: false,
            })
        };
        let whole = Some("db.tailnet-1234.ts.net".to_string());
        assert_eq!(name(None), whole);
        assert_eq!(name(Some("tailnet-1234.ts.net")), whole);
        assert_eq!(name(Some("example.ts.net")), None);
    }

    #[test]
    fn reads_the_addresses_of_a_dns_answer() {
        let mut message = vec![0, 1, 0x84, 0, 0, 1, 0, 3, 0, 0, 0, 0];
        message.extend(b"\x07reports\x02ts\x03net\0\0\x01\0\x01");
        // A CNAME, an A and an AAAA record, each pointing back at the name.
        message.extend([0xc0, 12, 0, 5, 0, 1, 0, 0, 0, 60, 0, 2, 0xc0, 12]);
        message.extend([0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 100, 99, 0, 1]);
        message.extend([0xc0, 12, 0, 28, 0, 1, 0, 0, 0, 60, 0, 16]);
        let v6: Ipv6Addr = "fd7a:115c:a1e0::99".parse().unwrap();
        message.extend(v6.octets());
        assert_eq!(
            answered(&message),
            Some(vec!["100.99.0.1".parse().unwrap(), v6.into()])
        );
        for cut in 0..message.len() {
            assert_eq!(answered(&message[..cut]), None, "{cut}");
        }
    }
}
