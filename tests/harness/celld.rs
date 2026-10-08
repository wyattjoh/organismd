//! A `celld` on PATH that holds each Node back until the test opens a gate,
//! so a test can take a port the Node was given before celld binds it.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use tempfile::TempDir;

use super::which;

/// A directory holding a gated `celld` wrapper to put first on organismd's
/// PATH. Only Nodes (`--listen`) wait; `celld --version` and `celld deploy`
/// run at once, and nothing waits once the gate is open. The wrapper execs
/// the real celld, so the Node keeps the pid organismd reports.
pub struct GatedCelld {
    dir: TempDir,
}

impl Default for GatedCelld {
    fn default() -> Self {
        let dir = TempDir::new().expect("create the gated celld's dir");
        // A gate never opened lets the Node go after 30 s.
        let script = format!(
            r#"#!/bin/sh
case " $* " in *" --listen "*)
  waited=0
  while [ ! -e '{gate}' ] && [ $waited -lt 300 ]; do sleep 0.1; waited=$((waited + 1)); done ;;
esac
exec '{celld}' "$@"
"#,
            gate = gate(dir.path()).display(),
            celld = which("celld").display(),
        );
        let path = dir.path().join("celld");
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self { dir }
    }
}

impl GatedCelld {
    /// Lets every held Node, and every later one, start celld.
    pub fn open(&self) {
        std::fs::write(gate(self.dir.path()), "").unwrap();
    }

    /// `PATH` with the wrapper first.
    pub fn path(&self) -> String {
        format!(
            "{}:{}",
            self.dir.path().display(),
            std::env::var("PATH").unwrap_or_default()
        )
    }
}

fn gate(dir: &Path) -> PathBuf {
    dir.join("open")
}
