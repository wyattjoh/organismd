//! What an App's Workers may not reach (ADR 0035). Pure: the filter resolves
//! and dials, this only judges.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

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
}

impl Reason {
    /// In declaration order, so `reason as usize` indexes it.
    pub const ALL: [Self; 6] = [
        Self::Tailnet,
        Self::LinkLocal,
        Self::Metadata,
        Self::InstancePorts,
        Self::Api,
        Self::Pingap,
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
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::Tailnet => "the destination is on the tailnet",
            Self::LinkLocal => "the destination is a link-local address",
            Self::Metadata => "the destination is a cloud metadata service",
            Self::InstancePorts => "the port is in organismd's portRange",
            Self::Api => {
                "the port is organismd's API, which sandbox.apiApps does not grant this App"
            }
            Self::Pingap => "the port is the public endpoint's",
        }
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
}

/// The suffix of every tailnet Tailscale itself runs.
const TAILSCALE_SUFFIX: &str = "ts.net";

impl Policy {
    /// Why `host` must not even be looked up, if so: it names a machine or
    /// Service of the tailnet. Before the tailnet's own suffix is known, every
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

    fn refuse_port(&self, port: u16) -> Option<Reason> {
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
            magic_dns_suffix: Some("tail1234.ts.net".into()),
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
            "peer.tail1234.ts.net",
            "PEER.Tail1234.TS.net.",
            "tail1234.ts.net",
            "a.b.tail1234.ts.net",
        ] {
            assert_eq!(named(&policy(), host), Some("tailnet"), "{host}");
        }
        // Another tailnet's Funnel is a public address.
        for host in ["example.com", "nottail1234.ts.net", "site.other.ts.net"] {
            assert_eq!(named(&policy(), host), None, "{host}");
        }
        let unknown = Policy {
            magic_dns_suffix: None,
            ..policy()
        };
        assert_eq!(named(&unknown, "peer.tail1234.ts.net"), Some("tailnet"));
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
