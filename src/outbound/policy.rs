//! What an App's Workers may not reach (ADR 0035). Pure: the filter resolves
//! and dials, this only judges.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::config::PortRange;

/// Why a call was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Reason {
    Tailnet,
    LinkLocal,
    Metadata,
    InstancePorts,
    Api,
    Pingap,
    Unseen,
    Ambiguous,
    WorkerConnect,
}

impl Reason {
    /// In declaration order, so `reason as usize` indexes it.
    pub const ALL: [Self; 9] = [
        Self::Tailnet,
        Self::LinkLocal,
        Self::Metadata,
        Self::InstancePorts,
        Self::Api,
        Self::Pingap,
        Self::Unseen,
        Self::Ambiguous,
        Self::WorkerConnect,
    ];

    /// How the filter reports it to organismd.
    pub fn byte(self) -> u8 {
        b'a' + self as u8
    }

    pub fn from_byte(byte: u8) -> Option<Self> {
        Self::ALL.into_iter().find(|reason| reason.byte() == byte)
    }

    /// The name status and the Worker see.
    pub fn name(self) -> &'static str {
        match self {
            Self::Tailnet => "tailnet",
            Self::LinkLocal => "linkLocal",
            Self::Metadata => "metadata",
            Self::InstancePorts => "instancePorts",
            Self::Api => "api",
            Self::Pingap => "pingap",
            Self::Unseen => "unseen",
            Self::Ambiguous => "ambiguous",
            Self::WorkerConnect => "workerConnect",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::Tailnet => "the destination is on the tailnet, and the App does not declare it",
            Self::LinkLocal => "the destination is a link-local address",
            Self::Metadata => "the destination is a cloud metadata service",
            Self::InstancePorts => "the port is in organismd's portRange",
            Self::Api => {
                "the port is organismd's API, which sandbox.apiApps does not grant this App"
            }
            Self::Pingap => "the port is the public endpoint's",
            Self::Unseen => "the App's machine sees no such machine or Service on the tailnet",
            Self::Ambiguous => "a machine on the tailnet holds the name of the declared Worker",
            Self::WorkerConnect => {
                "a declared Worker is called with fetch or a WebSocket, not with connect()"
            }
        }
    }
}

/// The port of a Worker's address on the tailnet.
const WORKER_PORT: u16 = 443;
/// How many destinations one App may declare.
const MAX_DESTINATIONS: usize = 128;
/// How many ports one destination may list.
const MAX_PORTS: usize = 128;

/// A tailnet destination a Commit declares its App may call: a Worker, by its
/// script, on 443, or a machine, by its name on the tailnet, on `ports`.
/// [`declared`] checks it is one of the two.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Destination {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ports: Option<Vec<u16>>,
}

impl Destination {
    fn name(&self) -> Option<&str> {
        self.worker.as_deref().or(self.machine.as_deref())
    }

    fn allows(&self, port: u16) -> bool {
        match &self.worker {
            Some(_) => port == WORKER_PORT,
            None => self.ports.iter().flatten().any(|allowed| *allowed == port),
        }
    }
}

/// The destinations a Commit declares, each machine's ports in order and
/// listed once, or why they are refused.
pub fn declared(mut destinations: Vec<Destination>) -> Result<Vec<Destination>, String> {
    if destinations.len() > MAX_DESTINATIONS {
        return Err(format!(
            "outbound: an App declares at most {MAX_DESTINATIONS} destinations"
        ));
    }
    for (index, destination) in destinations.iter_mut().enumerate() {
        let refused = |why: &str| Err(format!("outbound[{index}]: {why}"));
        let name = match (&destination.worker, &destination.machine) {
            (Some(name), None) | (None, Some(name)) => name,
            _ => return refused("name either a `worker` or a `machine`"),
        };
        if crate::app::validate_name(name).is_err() {
            return refused(&format!(
                "{name:?} is not a name; give the Worker's script or the machine's name on the tailnet, without `svc:` or the tailnet's own name"
            ));
        }
        match &mut destination.ports {
            Some(_) if destination.worker.is_some() => {
                return refused("a `worker` is called on 443; leave out `ports`");
            }
            Some(ports) if !ports.is_empty() && !ports.contains(&0) => {
                ports.sort_unstable();
                ports.dedup();
                if ports.len() > MAX_PORTS {
                    return refused(&format!("a `machine` lists at most {MAX_PORTS} ports"));
                }
            }
            None if destination.worker.is_some() => {}
            _ => return refused("a `machine` needs at least one TCP port, from 1 to 65535"),
        }
    }
    Ok(destinations)
}

/// A declared destination as a call names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    /// Its name on the tailnet.
    pub label: String,
    /// The MagicDNS suffix the call gave, if it gave one.
    pub suffix: Option<String>,
    /// Whether it is declared as a Worker, which may be a Tailscale Service.
    pub worker: bool,
}

/// How a Worker makes a call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Call {
    /// `fetch`, a WebSocket among it. The filter removes forged headers.
    Fetch,
    /// `connect()`, whose bytes the filter passes on as they are.
    Connect,
}

/// A machine on the tailnet that organismd runs, so on this host: the shared
/// node or an App's. `tailscaled` may pass a connection to one on to the
/// host's loopback.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostedMachine {
    /// The name it asks for, which the tailnet may have given to another.
    pub name: String,
    /// Whether it is an App's, and so its Primary Worker's address.
    pub app: bool,
    /// Empty until its running `tailscaled` told them.
    pub addresses: Vec<IpAddr>,
}

impl HostedMachine {
    fn has_any(&self, addresses: &[IpAddr]) -> bool {
        (self.addresses.iter()).any(|address| addresses.contains(address))
    }

    /// Whether the peer called `label` with `addresses` may be this machine.
    /// Until its addresses are known, it may also be one the tailnet renamed
    /// (`<name>-1`).
    fn may_be(&self, label: &str, addresses: &[IpAddr]) -> bool {
        let renamed = || {
            (label.strip_prefix(self.name.as_str()))
                .and_then(|rest| rest.strip_prefix('-'))
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|byte| byte.is_ascii_digit()))
        };
        self.has_any(addresses) || self.name == label || self.addresses.is_empty() && renamed()
    }
}

/// What one App's filter refuses. The ports are refused on every address, as
/// an Instance's Sandbox refuses them: a host has more addresses than
/// loopback, and they change.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Policy {
    /// Every Instance's ports.
    pub port_range: PortRange,
    /// The TCP API's port, unless `sandbox.apiApps` names the App.
    pub api_port: Option<u16>,
    pub pingap_port: Option<u16>,
    /// The bucket endpoint's port on loopback, permitted even in `port_range`,
    /// as the Sandbox permits it.
    pub store_port: Option<u16>,
    /// `None` until the Tailnet node knows it.
    pub magic_dns_suffix: Option<String>,
    /// The tailnet destinations the App declares.
    pub destinations: Vec<Destination>,
    /// The LocalAPI socket of the App's machine, if it has one.
    pub machine_socket: Option<PathBuf>,
    /// The machines organismd runs on this host.
    pub hosted: Vec<HostedMachine>,
    /// The Service that leads to the TCP API, unless `sandbox.apiApps` names
    /// the App.
    pub api_service: Option<String>,
}

/// The suffix of every tailnet Tailscale itself runs.
const TAILSCALE_SUFFIX: &str = "ts.net";

impl Policy {
    /// The declared tailnet destination `host` names, `None` when it names
    /// nothing of the tailnet, or why the call is refused. A declared name
    /// means the tailnet's without its suffix too, so nobody else resolves it.
    pub fn route(&self, host: &str, port: u16, call: Call) -> Result<Option<Target>, Reason> {
        let name = host.trim_end_matches('.').to_ascii_lowercase();
        let (label, suffix) = match name.split_once('.') {
            Some((label, suffix)) => (label, Some(suffix)),
            None => (name.as_str(), None),
        };
        let mut named = (self.destinations.iter())
            .filter(|destination| destination.name() == Some(label))
            .peekable();
        let on_tailnet = match suffix {
            Some(_) => self.refuse_name(host).is_some(),
            None => named.peek().is_some(),
        };
        if !on_tailnet {
            return Ok(None);
        }
        let allowed: Vec<_> = named
            .filter(|destination| destination.allows(port))
            .collect();
        if allowed.is_empty() {
            return Err(Reason::Tailnet);
        }
        if self.api_service.as_deref() == Some(label) {
            return Err(Reason::Api);
        }
        let worker = allowed.iter().any(|allowed| allowed.worker.is_some());
        // Declared as a machine too, it is a Worker's address all the same.
        if worker && call == Call::Connect {
            return Err(Reason::WorkerConnect);
        }
        Ok(Some(Target {
            label: label.to_string(),
            suffix: suffix.map(str::to_string),
            worker,
        }))
    }

    /// Why the App's machine must not dial `port` of `target`, which is the
    /// peer with `addresses`, if so. `tailscaled` passes a port it doesn't
    /// serve on to the host's loopback, so a machine on this host would give
    /// back the ports the Sandbox denies.
    pub fn refuse_peer(
        &self,
        target: &Target,
        addresses: &[IpAddr],
        port: u16,
        call: Call,
    ) -> Option<Reason> {
        (self.hosted.iter())
            .filter(|own| own.may_be(&target.label, addresses))
            .find_map(|own| match port == WORKER_PORT && own.app {
                // Serve answers there, whatever listens on the host's own port.
                true => (call == Call::Connect).then_some(Reason::WorkerConnect),
                false => self.refuse_port(port),
            })
    }

    /// The App's machine organismd runs under `label`.
    pub fn app_machine(&self, label: &str) -> Option<&HostedMachine> {
        (self.hosted.iter()).find(|machine| machine.app && machine.name == label)
    }

    /// Why `host` must not even be looked up by the host, if so: it names a
    /// machine or Service of the tailnet. Before the tailnet's own suffix is known, every
    /// name under `ts.net` might be one.
    pub fn refuse_name(&self, host: &str) -> Option<Reason> {
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        let suffix = (self.magic_dns_suffix.as_deref())
            .map(|suffix| suffix.trim_matches('.').to_ascii_lowercase())
            .filter(|suffix| !suffix.is_empty())
            .unwrap_or_else(|| TAILSCALE_SUFFIX.to_string());
        let under = host
            .strip_suffix(&suffix)
            .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'));
        under.then_some(Reason::Tailnet)
    }

    /// Why `address` must not be dialed, if so.
    pub fn refuse(&self, address: SocketAddr) -> Option<Reason> {
        refuse_ip(address.ip()).or_else(|| self.refuse_port(address.port()))
    }

    /// Why `port` must not be dialed on this host, if so.
    pub fn refuse_port(&self, port: u16) -> Option<Reason> {
        if self.store_port == Some(port) {
            return None;
        }
        if self.api_port == Some(port) {
            return Some(Reason::Api);
        }
        if self.pingap_port == Some(port) {
            return Some(Reason::Pingap);
        }
        (self.port_range.contains(port)).then_some(Reason::InstancePorts)
    }
}

/// Alibaba Cloud's metadata server, and Azure's platform endpoint, a public
/// address. The others are link-local.
const METADATA_V4: [Ipv4Addr; 2] = [
    Ipv4Addr::new(100, 100, 100, 200),
    Ipv4Addr::new(168, 63, 129, 16),
];

/// The IPv6 metadata servers of AWS, Google Cloud, Oracle Cloud and Scaleway.
const METADATA_V6: [Ipv6Addr; 4] = [
    Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254),
    Ipv6Addr::new(0xfd20, 0xce, 0, 0, 0, 0, 0, 0x254),
    Ipv6Addr::new(0xfd00, 0xc1, 0, 0, 0, 0, 0xa9fe, 0xa9fe),
    Ipv6Addr::new(0xfd00, 0x42, 0, 0, 0, 0, 0, 0x42),
];

/// Tailscale's own resolver, which is no peer: on a host that runs Tailscale
/// the host's answers.
const RESOLVERS: [IpAddr; 2] = [
    IpAddr::V4(Ipv4Addr::new(100, 100, 100, 100)),
    IpAddr::V6(Ipv6Addr::new(0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, 0x53)),
];

/// Whether `ip` can be a machine's or a Service's address on the tailnet.
pub(super) fn tailnet_host(ip: IpAddr) -> bool {
    refuse_ip(ip) == Some(Reason::Tailnet)
        && match ip {
            IpAddr::V4(_) => true,
            // Not an IPv4 address in another form.
            IpAddr::V6(ip) => ip.segments()[0] == 0xfd7a,
        }
        && !RESOLVERS.contains(&ip)
}

fn refuse_ip(ip: IpAddr) -> Option<Reason> {
    match ip {
        IpAddr::V4(ip) => refuse_v4(ip),
        IpAddr::V6(ip) => refuse_v6(ip),
    }
}

fn refuse_v4(ip: Ipv4Addr) -> Option<Reason> {
    let [first, second, ..] = ip.octets();
    if METADATA_V4.contains(&ip) || ip == Ipv4Addr::new(169, 254, 169, 254) {
        return Some(Reason::Metadata);
    }
    if ip.is_link_local() {
        return Some(Reason::LinkLocal);
    }
    // 100.64.0.0/10, 100.100.100.100 among them.
    (first == 100 && second & 0xc0 == 64).then_some(Reason::Tailnet)
}

fn refuse_v6(ip: Ipv6Addr) -> Option<Reason> {
    if METADATA_V6.contains(&ip) {
        return Some(Reason::Metadata);
    }
    if ip.segments()[0] & 0xffc0 == 0xfe80 {
        return Some(Reason::LinkLocal);
    }
    if ip.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0] {
        return Some(Reason::Tailnet);
    }
    embedded_v4(ip).into_iter().flatten().find_map(refuse_v4)
}

/// The IPv4 addresses `ip` may lead to by mapping, translation or a tunnel.
fn embedded_v4(ip: Ipv6Addr) -> [Option<Ipv4Addr>; 4] {
    let s = ip.segments();
    let v4 = |high: u16, low: u16| {
        let ([a, b], [c, d]) = (high.to_be_bytes(), low.to_be_bytes());
        Some(Ipv4Addr::new(a, b, c, d))
    };
    let last = v4(s[6], s[7]);
    match s {
        // IPv4-compatible, IPv4-mapped and IPv4-translated (SIIT).
        [0, 0, 0, 0, 0, 0 | 0xffff, ..] | [0, 0, 0, 0, 0xffff, 0, ..] => [last, None, None, None],
        // NAT64's well-known prefix, and its prefix for local use, which may
        // also be cut at 48, 56 or 64 bits (RFC 6052).
        [0x64, 0xff9b, 0, 0, 0, 0, ..] => [last, None, None, None],
        [0x64, 0xff9b, 1, ..] => [
            last,
            v4(s[3], (s[4] & 0xff) << 8 | s[5] >> 8),
            v4((s[3] & 0xff) << 8 | s[4] & 0xff, s[5]),
            v4(
                (s[4] & 0xff) << 8 | s[5] >> 8,
                (s[5] & 0xff) << 8 | s[6] >> 8,
            ),
        ],
        // 6to4.
        [0x2002, ..] => [v4(s[1], s[2]), None, None, None],
        // Teredo: the server, and the client with its bits flipped.
        [0x2001, 0, ..] => [v4(s[2], s[3]), v4(!s[6], !s[7]), None, None],
        // ISATAP, under any prefix.
        [_, _, _, _, 0 | 0x200, 0x5efe, ..] => [last, None, None, None],
        _ => [None; 4],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> Policy {
        Policy {
            port_range: PortRange {
                first: 20000,
                last: 20999,
            },
            api_port: Some(7000),
            pingap_port: Some(7001),
            store_port: Some(20500),
            magic_dns_suffix: Some("tailnet-1234.ts.net".into()),
            destinations: vec![
                worker("reports"),
                machine("db", &[5432, 6379]),
                machine("reports", &[22]),
            ],
            machine_socket: None,
            hosted: Vec::new(),
            api_service: None,
        }
    }

    fn worker(name: &str) -> Destination {
        Destination {
            worker: Some(name.into()),
            machine: None,
            ports: None,
        }
    }

    fn machine(name: &str, ports: &[u16]) -> Destination {
        Destination {
            worker: None,
            machine: Some(name.into()),
            ports: Some(ports.to_vec()),
        }
    }

    #[test]
    fn a_declaration_names_a_worker_or_a_machine_with_ports() {
        let parse = |value: serde_json::Value| -> Result<Vec<Destination>, String> {
            declared(serde_json::from_value(value).map_err(|error| error.to_string())?)
        };
        assert_eq!(
            parse(serde_json::json!([
                { "worker": "reports" },
                { "machine": "db", "ports": [6379, 5432, 6379] },
            ])),
            Ok(vec![worker("reports"), machine("db", &[5432, 6379])])
        );
        for refused in [
            serde_json::json!([{}]),
            serde_json::json!([{ "worker": "a", "machine": "b", "ports": [1] }]),
            serde_json::json!([{ "worker": "a", "ports": [443] }]),
            serde_json::json!([{ "worker": "svc:a" }]),
            serde_json::json!([{ "worker": "a.tailnet-1234.ts.net" }]),
            serde_json::json!([{ "worker": "" }]),
            serde_json::json!([{ "machine": "db" }]),
            serde_json::json!([{ "machine": "db", "ports": [] }]),
            serde_json::json!([{ "machine": "db", "ports": [0] }]),
            serde_json::json!([{ "machine": "db", "ports": [65536] }]),
            serde_json::json!([{ "machine": "db", "ports": (1..=129).collect::<Vec<_>>() }]),
            serde_json::json!([{ "machine": "100.64.0.1", "ports": [80] }]),
            serde_json::json!([{ "tag": "tag:db", "ports": [80] }]),
            serde_json::json!(vec![serde_json::json!({ "worker": "a" }); 129]),
        ] {
            assert!(parse(refused.clone()).is_err(), "{refused}");
        }
    }

    #[test]
    fn only_a_declared_name_and_port_leads_to_the_tailnet() {
        let target = |label: &str, suffix: Option<&str>, worker| {
            Ok(Some(Target {
                label: label.into(),
                suffix: suffix.map(str::to_string),
                worker,
            }))
        };
        let suffix = Some("tailnet-1234.ts.net");
        for (host, port, route) in [
            (
                "reports.tailnet-1234.ts.net",
                443,
                target("reports", suffix, true),
            ),
            (
                "Reports.Tailnet-1234.TS.net.",
                443,
                target("reports", suffix, true),
            ),
            (
                "reports.tailnet-1234.ts.net",
                22,
                target("reports", suffix, false),
            ),
            ("db.tailnet-1234.ts.net", 5432, target("db", suffix, false)),
            ("db", 6379, target("db", None, false)),
            // Undeclared ports and names.
            ("db", 80, Err(Reason::Tailnet)),
            ("db.tailnet-1234.ts.net", 443, Err(Reason::Tailnet)),
            ("reports.tailnet-1234.ts.net", 80, Err(Reason::Tailnet)),
            ("other.tailnet-1234.ts.net", 443, Err(Reason::Tailnet)),
            ("a.db.tailnet-1234.ts.net", 5432, Err(Reason::Tailnet)),
            ("tailnet-1234.ts.net", 443, Err(Reason::Tailnet)),
            // Not of the tailnet.
            ("other", 443, Ok(None)),
            ("db.example.com", 5432, Ok(None)),
            ("100.64.0.1", 5432, Ok(None)),
            ("fd7a:115c:a1e0::1", 5432, Ok(None)),
        ] {
            assert_eq!(
                policy().route(host, port, Call::Fetch),
                route,
                "{host}:{port}"
            );
        }
        // The TCP API, by the Service that leads to it.
        let mut guarded = policy();
        guarded.api_service = Some("reports".into());
        assert_eq!(guarded.route("reports", 443, Call::Fetch), Err(Reason::Api));
    }

    #[test]
    fn a_worker_is_never_reached_by_connect() {
        let mut policy = policy();
        let route = |policy: &Policy, host: &str, port| {
            (policy.route(host, port, Call::Connect))
                .map(|target| target.map(|target| target.worker))
        };
        assert_eq!(route(&policy, "reports", 443), Err(Reason::WorkerConnect));
        assert_eq!(route(&policy, "reports", 22), Ok(Some(false)));
        assert_eq!(route(&policy, "db", 5432), Ok(Some(false)));
        // Nor by declaring it as a machine as well.
        policy.destinations.push(machine("reports", &[443]));
        assert_eq!(route(&policy, "reports", 443), Err(Reason::WorkerConnect));
    }

    #[test]
    fn organisms_own_ports_are_refused_on_the_machines_of_this_host() {
        let hosted = |name: &str, app, addresses: &[&str]| HostedMachine {
            name: name.into(),
            app,
            addresses: addresses.iter().map(|ip| ip.parse().unwrap()).collect(),
        };
        let policy = Policy {
            hosted: vec![
                hosted("organism", false, &["100.64.0.5"]),
                hosted("shop", true, &["100.64.0.6", "fd7a:115c:a1e0::6"]),
                hosted("late", true, &[]),
            ],
            ..policy()
        };
        let refused = |label: &str, address: &str, port, call| {
            let target = Target {
                label: label.into(),
                suffix: None,
                worker: false,
            };
            policy.refuse_peer(&target, &[address.parse().unwrap()], port, call)
        };
        let (fetch, connect) = (Call::Fetch, Call::Connect);
        for (label, address) in [
            ("organism", "100.64.0.5"),
            // Under another name, by either address.
            ("organism-1", "100.64.0.5"),
            ("renamed", "fd7a:115c:a1e0::6"),
            // Before its addresses are known, by any name it may have got.
            ("late", "100.64.0.7"),
            ("late-1", "100.64.0.7"),
        ] {
            for (port, reason) in [
                (20000, Some(Reason::InstancePorts)),
                (7000, Some(Reason::Api)),
                (7001, Some(Reason::Pingap)),
                (8080, None),
            ] {
                assert_eq!(
                    refused(label, address, port, connect),
                    reason,
                    "{label}:{port}"
                );
                assert_eq!(
                    refused(label, address, port, fetch),
                    reason,
                    "{label}:{port}"
                );
            }
        }
        // Another host's machines, some named alike.
        for label in ["db", "shop-1", "late-night", "latest-1", "organisms"] {
            for port in [20000, 7000, 7001] {
                assert_eq!(refused(label, "100.64.0.9", port, connect), None, "{label}");
            }
        }
        // An App's machine is a Worker on 443, however it is declared.
        assert_eq!(refused("shop", "100.64.0.6", 443, fetch), None);
        assert_eq!(
            refused("shop", "100.64.0.6", 443, connect),
            Some(Reason::WorkerConnect)
        );
        assert_eq!(refused("organism", "100.64.0.5", 443, connect), None);
    }

    #[test]
    fn a_tailnet_host_is_no_resolver_or_disguised_address() {
        for (ip, host) in [
            ("100.64.0.1", true),
            ("fd7a:115c:a1e0::1", true),
            ("100.100.100.100", false),
            ("100.100.100.200", false),
            ("fd7a:115c:a1e0::53", false),
            ("::ffff:100.64.0.1", false),
            ("127.0.0.1", false),
            ("192.168.1.1", false),
        ] {
            assert_eq!(tailnet_host(ip.parse().unwrap()), host, "{ip}");
        }
    }

    fn refused(address: &str) -> Option<&'static str> {
        let address = address.parse().unwrap_or_else(|_| panic!("{address}"));
        policy().refuse(address).map(Reason::name)
    }

    #[test]
    fn the_internet_the_lan_and_loopback_are_permitted() {
        for address in [
            "1.1.1.1:443",
            "[2606:4700:4700::1111]:443",
            "10.0.0.1:80",
            "172.16.0.1:80",
            "192.168.1.1:80",
            "127.0.0.1:8080",
            "[::1]:8080",
            "[fd12:3456::1]:80",
            "[::ffff:192.168.1.1]:80",
            "[64:ff9b::101:101]:443",
            // Either side of 100.64.0.0/10 and of Tailscale's IPv6 prefix.
            "100.63.255.255:80",
            "100.128.0.0:80",
            "[fd7a:115c:a1df:ffff::1]:80",
            "[fd7a:115c:a1e1::1]:80",
            "169.253.255.255:80",
        ] {
            assert_eq!(refused(address), None, "{address}");
        }
    }

    #[test]
    fn tailnet_addresses_are_refused() {
        for address in [
            "100.64.0.0:80",
            "100.100.100.100:53",
            "100.127.255.255:443",
            "[fd7a:115c:a1e0::1]:443",
            "[fd7a:115c:a1e0:b1a:0:1:a00:1]:80",
        ] {
            assert_eq!(refused(address), Some("tailnet"), "{address}");
        }
    }

    #[test]
    fn link_local_and_metadata_addresses_are_refused() {
        for address in ["169.254.0.1:80", "[fe80::1]:80", "[febf::1]:80"] {
            assert_eq!(refused(address), Some("linkLocal"), "{address}");
        }
        for address in [
            "169.254.169.254:80",
            "100.100.100.200:80",
            "168.63.129.16:80",
            "[fd00:ec2::254]:80",
            "[fd20:ce::254]:80",
            "[fd00:c1::a9fe:a9fe]:80",
            "[fd00:42::42]:80",
        ] {
            assert_eq!(refused(address), Some("metadata"), "{address}");
        }
    }

    /// Each embeds 169.254.169.254, or 100.64.0.1.
    #[test]
    fn a_refused_ipv4_address_is_refused_in_every_ipv6_form() {
        for address in [
            "::ffff:169.254.169.254",
            "::169.254.169.254",
            "::ffff:0:169.254.169.254",
            "64:ff9b::169.254.169.254",
            "64:ff9b:1::169.254.169.254",
            "64:ff9b:1:a9fe:a9:fe00::",
            "64:ff9b:1:12a9:fe:a9fe::",
            "64:ff9b:1:1234:a9:fea9:fe00:0",
            "2002:a9fe:a9fe::1",
            "2001:0:a9fe:a9fe::1",
            "2001:0:101:101:0:0:5601:5601",
            "2001:db8::5efe:169.254.169.254",
            "2001:db8::200:5efe:169.254.169.254",
        ] {
            assert_eq!(
                refused(&format!("[{address}]:80")),
                Some("metadata"),
                "{address}"
            );
        }
        for address in ["::ffff:100.64.0.1", "64:ff9b::6440:1", "2002:6440:1::"] {
            assert_eq!(
                refused(&format!("[{address}]:80")),
                Some("tailnet"),
                "{address}"
            );
        }
    }

    #[test]
    fn organisms_own_ports_are_refused_on_every_address() {
        for ip in [
            "127.0.0.1",
            "[::1]",
            "0.0.0.0",
            "192.168.1.5",
            "[::ffff:127.0.0.1]",
        ] {
            for (port, reason) in [
                (19999, None),
                (20000, Some("instancePorts")),
                (20999, Some("instancePorts")),
                (21000, None),
                (7000, Some("api")),
                (7001, Some("pingap")),
                // The bucket endpoint.
                (20500, None),
            ] {
                assert_eq!(refused(&format!("{ip}:{port}")), reason, "{ip}:{port}");
            }
        }
        // As for an App `sandbox.apiApps` names.
        let granted = Policy {
            api_port: None,
            ..policy()
        };
        assert_eq!(granted.refuse("127.0.0.1:7000".parse().unwrap()), None);
    }

    #[test]
    fn names_under_the_magic_dns_suffix_are_refused() {
        let named = |policy: &Policy, host: &str| policy.refuse_name(host).map(Reason::name);
        for host in [
            "peer.tailnet-1234.ts.net",
            "PEER.Tailnet-1234.TS.net.",
            "tailnet-1234.ts.net",
            "a.b.tailnet-1234.ts.net",
        ] {
            assert_eq!(named(&policy(), host), Some("tailnet"), "{host}");
        }
        // Another tailnet's Funnel is a public address.
        for host in ["example.com", "site.example.ts.net"] {
            assert_eq!(named(&policy(), host), None, "{host}");
        }
        // A name that only ends like one under the suffix.
        let other = Policy {
            magic_dns_suffix: Some("tailnet.test".into()),
            ..policy()
        };
        assert_eq!(named(&other, "peer.tailnet.test"), Some("tailnet"));
        assert_eq!(named(&other, "nottailnet.test"), None);
        let unknown = Policy {
            magic_dns_suffix: None,
            ..policy()
        };
        assert_eq!(named(&unknown, "peer.tailnet-1234.ts.net"), Some("tailnet"));
        assert_eq!(named(&unknown, "example.com"), None);
        assert_eq!(named(&unknown, "notts.net"), None);
    }

    #[test]
    fn a_reason_survives_its_report() {
        for reason in Reason::ALL {
            assert_eq!(Reason::ALL[reason as usize], reason);
            assert_eq!(Reason::from_byte(reason.byte()), Some(reason));
        }
        assert_eq!(Reason::from_byte(super::super::READY), None);
    }
}
