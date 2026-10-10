//! Fake `pingap` and `cloudflared` for the public endpoint: shell scripts
//! that answer `--version`, log every start's arguments, stay up until
//! signalled, and log that too. The fake `cloudflared` refuses to start
//! unless its token file is private (0600), as organismd promises.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use tempfile::TempDir;

use super::free_port;

/// A directory with the fakes, to put first on organismd's PATH, and the
/// tunnel token file a `public` section names.
pub struct FakePublic {
    dir: TempDir,
    /// Where Pingap listens, as the config section says.
    pub listen: String,
}

impl Default for FakePublic {
    fn default() -> Self {
        let dir = TempDir::new().expect("create the fakes' dir");
        let pingap = format!(
            r#"#!/bin/sh
case "$1" in --version) echo "pingap 0.15.0 (fake, tls=rustls)"; exit 0 ;; esac
log='{log}'
echo "start $$ $*" >> "$log"
trap 'echo "stop $$" >> "$log"; exit 0' TERM
while :; do sleep 0.1; done
"#,
            log = dir.path().join("pingap.log").display(),
        );
        let cloudflared = format!(
            r#"#!/bin/sh
case "$1" in --version) echo "cloudflared version 2026.10.0 (built fake)"; exit 0 ;; esac
token=""
previous=""
for arg in "$@"; do
  [ "$previous" = "--token-file" ] && token="$arg"
  previous="$arg"
done
mode=$(stat -c %a "$token" 2>/dev/null || stat -f %Lp "$token")
if [ "$mode" != "600" ]; then
  echo "refused $$ token file mode $mode" >> '{log}'
  exit 1
fi
log='{log}'
echo "start $$ $*" >> "$log"
trap 'echo "stop $$" >> "$log"; exit 0' TERM
while :; do sleep 0.1; done
"#,
            log = dir.path().join("cloudflared.log").display(),
        );
        for (name, script) in [("pingap", pingap), ("cloudflared", cloudflared)] {
            let path = dir.path().join(name);
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let token = dir.path().join("tunnel-token");
        std::fs::write(&token, "token").unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        Self {
            dir,
            listen: format!("127.0.0.1:{}", free_port()),
        }
    }
}

impl FakePublic {
    /// The directory holding the fakes.
    pub fn dir(&self) -> &Path {
        self.dir.path()
    }

    /// organismd's PATH with the fakes first.
    pub fn path(&self) -> String {
        format!(
            "{}:{}",
            self.dir.path().display(),
            std::env::var("PATH").unwrap_or_default()
        )
    }

    /// The config's `public` section for `domains`, naming the fakes' token
    /// file and listener.
    pub fn config(&self, domains: &[&str]) -> Value {
        json!({
            "domains": domains,
            "tunnelTokenFile": self.token(),
            "pingap": { "listen": self.listen },
        })
    }

    pub fn token(&self) -> PathBuf {
        self.dir.path().join("tunnel-token")
    }

    /// Every line the fake `name` (`pingap` or `cloudflared`) logged.
    pub fn log(&self, name: &str) -> Vec<String> {
        std::fs::read_to_string(self.dir.path().join(format!("{name}.log")))
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }

    /// The pid of the fake `name`'s latest start that hasn't logged a stop.
    pub fn running(&self, name: &str) -> Option<u32> {
        let log = self.log(name);
        let started = log.iter().rev().find_map(|line| {
            line.strip_prefix("start ")?
                .split(' ')
                .next()?
                .parse::<u32>()
                .ok()
        })?;
        let stopped = log.iter().any(|line| line == &format!("stop {started}"));
        (!stopped).then_some(started)
    }
}

/// The routes Pingap would serve from organismd's config in `data_dir`:
/// each location's host and its upstream's address, by host.
pub fn pingap_routes(data_dir: &Path) -> std::collections::BTreeMap<String, String> {
    let config = data_dir.join("public/pingap");
    let server = std::fs::read_to_string(config.join("servers/public.toml")).unwrap_or_default();
    let field = |text: &str, key: &str| -> Option<String> {
        let line = text
            .lines()
            .find(|line| line.starts_with(&format!("{key} = ")))?;
        let value = line.split_once(" = ")?.1;
        Some(
            value
                .trim_matches(|c| c == '"' || c == '[' || c == ']')
                .to_string(),
        )
    };
    let Some(listed) = field(&server, "locations") else {
        return Default::default();
    };
    listed
        .split(", ")
        .map(|name| name.trim_matches('"'))
        .filter(|name| !name.is_empty())
        .filter_map(|name| {
            let location =
                std::fs::read_to_string(config.join(format!("locations/{name}.toml"))).ok()?;
            let upstream =
                std::fs::read_to_string(config.join(format!("upstreams/{name}.toml"))).ok()?;
            Some((field(&location, "host")?, field(&upstream, "addrs")?))
        })
        .collect()
}
