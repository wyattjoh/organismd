//! The container engine settings organismd hands to celld. They belong to
//! the daemon: each comes from its config or, when unset there, from the
//! daemon's own environment, and no App may set one.

use crate::config::ContainersConfig;

/// Container settings organism controls on top of every `DOCKER_` key.
pub const CONTROLLED: &[&str] = &[
    "CELLD_CONTAINER_DNS",
    "CELLD_CONTAINER_PLATFORM",
    "CELLD_CONTAINER_RUNTIME",
    "CELLD_DOCKER",
];

/// Whether `key` is a container engine setting organism controls.
pub fn controlled(key: &str) -> bool {
    key.starts_with("DOCKER_") || CONTROLLED.contains(&key)
}

/// The container settings for each kind of celld process.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContainerEnv {
    /// What every Node gets: the engine's socket and how containers run.
    pub node: Vec<(&'static str, String)>,
    /// What `celld deploy` gets to pull, save and upload images.
    pub deploy: Vec<(&'static str, String)>,
}

impl ContainerEnv {
    /// Resolves `config`, falling back to `env` (the daemon's environment)
    /// for each setting it leaves out.
    pub fn resolve(config: &ContainersConfig, env: impl Fn(&str) -> Option<String>) -> Self {
        let env = |key: &str| env(key).filter(|value| !value.is_empty());
        let setting = |key: &'static str, configured: Option<String>| {
            configured.or_else(|| env(key)).map(|value| (key, value))
        };
        let docker_host = setting("DOCKER_HOST", config.docker_host.clone());
        let runtime = setting("CELLD_CONTAINER_RUNTIME", config.runtime.clone());
        let dns = setting(
            "CELLD_CONTAINER_DNS",
            config.dns.as_ref().map(|dns| dns.join(",")),
        );
        let docker_config = setting(
            "DOCKER_CONFIG",
            config
                .docker_config
                .as_ref()
                .map(|dir| dir.display().to_string()),
        );
        let cli = setting("CELLD_DOCKER", config.cli.clone());
        let platform = setting("CELLD_CONTAINER_PLATFORM", config.platform.clone());
        Self {
            node: [docker_host.clone(), runtime, dns]
                .into_iter()
                .flatten()
                .collect(),
            deploy: [docker_host, docker_config, cli, platform]
                .into_iter()
                .flatten()
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_config_wins_over_the_daemons_environment() {
        let config = ContainersConfig {
            docker_host: Some("unix:///run/podman/podman.sock".to_string()),
            dns: Some(vec!["1.1.1.1".to_string(), "9.9.9.9".to_string()]),
            ..Default::default()
        };
        let env = |key: &str| match key {
            "DOCKER_HOST" => Some("unix:///var/run/docker.sock".to_string()),
            "CELLD_CONTAINER_RUNTIME" => Some("runsc".to_string()),
            "CELLD_DOCKER" => Some(String::new()),
            "DOCKER_CONFIG" => Some("/etc/organism/docker".to_string()),
            _ => None,
        };
        let resolved = ContainerEnv::resolve(&config, env);
        assert_eq!(
            resolved.node,
            [
                ("DOCKER_HOST", "unix:///run/podman/podman.sock".to_string()),
                ("CELLD_CONTAINER_RUNTIME", "runsc".to_string()),
                ("CELLD_CONTAINER_DNS", "1.1.1.1,9.9.9.9".to_string()),
            ]
        );
        assert_eq!(
            resolved.deploy,
            [
                ("DOCKER_HOST", "unix:///run/podman/podman.sock".to_string()),
                ("DOCKER_CONFIG", "/etc/organism/docker".to_string()),
            ]
        );
    }

    #[test]
    fn controls_every_docker_setting() {
        for key in [
            "DOCKER_HOST",
            "DOCKER_CONFIG",
            "DOCKER_CONTEXT",
            "CELLD_DOCKER",
            "CELLD_CONTAINER_RUNTIME",
            "CELLD_CONTAINER_DNS",
            "CELLD_CONTAINER_PLATFORM",
        ] {
            assert!(controlled(key), "{key}");
        }
        assert!(!controlled("CELLD_IDLE_EVICT_S"));
    }
}
