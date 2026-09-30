//! An App as the API receives it, and the rules its fields must follow.

use serde::{Deserialize, Serialize};

/// celld's script-name limit; the App name doubles as its Prefix and its
/// Primary Worker's script name.
const MAX_NAME_BYTES: usize = 63;
const MAX_HOST_BYTES: usize = 253;
/// The most Nodes one App may run on this host.
const MAX_NODES: usize = 16;
const MAX_OWNER_BYTES: usize = 512;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct App {
    pub name: String,
    pub hosts: Vec<String>,
    /// How many Nodes the App's Fleet runs.
    #[serde(default = "default_nodes")]
    pub nodes: usize,
    /// An opaque tag naming whoever created the App, such as an Alchemy
    /// resource, so a creator whose create response was lost can recognize
    /// the App as its own. Set on create only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
}

fn default_nodes() -> usize {
    1
}

impl App {
    /// Validates the App and normalizes its Hosts to lowercase, deduplicated.
    pub fn validated(mut self) -> Result<Self, String> {
        validate_name(&self.name)?;
        if !(1..=MAX_NODES).contains(&self.nodes) {
            return Err(format!("nodes: must be between 1 and {MAX_NODES}"));
        }
        if self
            .owner
            .as_ref()
            .is_some_and(|owner| owner.is_empty() || owner.len() > MAX_OWNER_BYTES)
        {
            return Err(format!("owner: must be 1 to {MAX_OWNER_BYTES} bytes"));
        }
        if self.hosts.is_empty() {
            return Err("hosts: an App must declare at least one Host".to_string());
        }
        let mut hosts = Vec::with_capacity(self.hosts.len());
        for host in self.hosts {
            let host = host.to_ascii_lowercase();
            validate_host(&host)?;
            if !hosts.contains(&host) {
                hosts.push(host);
            }
        }
        self.hosts = hosts;
        Ok(self)
    }
}

/// celld's script-name rules (`deploy.rs` `valid_script_name`): 1 to 63
/// bytes of `[a-z0-9-]`, starting and ending with a letter or digit. `_`
/// is never valid, which keeps `_organism/` free of App Prefixes.
pub fn validate_name(name: &str) -> Result<(), String> {
    let alphanumeric = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    let bytes = name.as_bytes();
    let valid = !bytes.is_empty()
        && bytes.len() <= MAX_NAME_BYTES
        && bytes.first().copied().is_some_and(alphanumeric)
        && bytes.last().copied().is_some_and(alphanumeric)
        && bytes.iter().all(|&byte| alphanumeric(byte) || byte == b'-');
    if valid {
        Ok(())
    } else {
        Err(format!(
            "name: {name:?} is not a valid App name; use 1 to {MAX_NAME_BYTES} lowercase letters, digits, or dashes, starting and ending with a letter or digit"
        ))
    }
}

/// A hostname, optionally with a port, as it appears in a Host header.
fn validate_host(host: &str) -> Result<(), String> {
    let invalid = || format!("hosts: {host:?} is not a valid Host");
    let (name, port) = match host.rsplit_once(':') {
        Some((name, port)) => (name, Some(port)),
        None => (host, None),
    };
    if port.is_some_and(|port| !matches!(port.parse::<u16>(), Ok(port) if port != 0)) {
        return Err(invalid());
    }
    let label_ok = |label: &str| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    };
    if name.is_empty() || name.len() > MAX_HOST_BYTES || !name.split('.').all(label_ok) {
        return Err(invalid());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follows_celld_script_name_rules() {
        for name in ["a", "shop", "shop-2", "0x", &"a".repeat(63)] {
            assert!(validate_name(name).is_ok(), "{name}");
        }
        for name in [
            "",
            "-a",
            "a-",
            "Shop",
            "a_b",
            "_organism",
            "a.b",
            &"a".repeat(64),
        ] {
            assert!(validate_name(name).is_err(), "{name}");
        }
    }

    #[test]
    fn normalizes_hosts() {
        let app = App {
            name: "shop".to_string(),
            nodes: 1,
            owner: None,
            hosts: vec![
                "Shop.Example".into(),
                "shop.example".into(),
                "localhost:8080".into(),
            ],
        }
        .validated()
        .unwrap();
        assert_eq!(app.hosts, ["shop.example", "localhost:8080"]);
    }

    #[test]
    fn rejects_bad_hosts() {
        for host in ["", "a..b", "-a.b", "a b", "a/b", "a:0", "a:x", "http://a"] {
            let app = App {
                name: "shop".to_string(),
                hosts: vec![host.to_string()],
                nodes: 1,
                owner: None,
            };
            assert!(app.validated().is_err(), "{host}");
        }
    }

    #[test]
    fn bounds_the_node_count() {
        let app = |nodes| App {
            name: "shop".to_string(),
            hosts: vec!["shop.test".to_string()],
            nodes,
            owner: None,
        };
        assert!(app(1).validated().is_ok());
        assert!(app(MAX_NODES).validated().is_ok());
        assert!(app(0).validated().is_err());
        assert!(app(MAX_NODES + 1).validated().is_err());
    }
}
