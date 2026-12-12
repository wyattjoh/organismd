# Standalone NixOS import; no overlay or flake-specific module arguments.
{
  config,
  lib,
  pkgs,
  ...
}:
let
  inherit (lib)
    mkEnableOption
    mkIf
    mkOption
    types
    ;
  cfg = config.services.organism;
  json = pkgs.formats.json { };
  runtimePath = types.strMatching "/[^\n:]+";
  directoryName = types.strMatching "[a-zA-Z0-9_-]+";
  settingsType = types.submodule {
    freeformType = json.type;
    options = {
      bucket = mkOption {
        type = types.str;
        description = "Existing bucket owned by this Organism; never provisioned by the module.";
      };
      dataDir = mkOption {
        type = types.str;
        default = "/var/lib/${cfg.stateDirectory}";
        description = "Must agree with the managed state directory.";
      };
      api = {
        socket = mkOption {
          type = types.str;
          default = cfg.socketPath;
          description = "Must agree with socketPath.";
        };
        listen = mkOption {
          type = types.nullOr types.str;
          default = null;
          description = "Optional TCP API listener; no firewall port is opened.";
        };
      };
      celld.version = mkOption {
        type = types.str;
        default = cfg.celldPackage.version;
        description = "Must match the selected celld dependency.";
      };
      lease.ttlSeconds = mkOption {
        type = types.ints.positive;
        default = 30;
        description = "Bucket lease lifetime; also determines restart delay.";
      };
      limits.mode = mkOption {
        type = types.enum [
          "cgroup"
          "none"
        ];
        default = "cgroup";
        description = "Whether workerd Instances receive a delegated cgroup v2 memory Ceiling.";
      };
      budget.memoryMb = mkOption {
        type = types.ints.positive;
        default = 8192;
        description = "Instance allocation budget, not a service memory cap.";
      };
    };
  };
  rendered = json.generate "organism.json" cfg.settings;
  identityName = "organism-secrets-identity";
  # Sequential API + concurrent Nodes (operator request + grace) + managed
  # Tailscale + public children, then 15s for scheduling/lease/I/O cleanup.
  minimumStopSeconds = 60 + builtins.div (cfg.nodeDrainTimeoutMs + 999) 1000 + 7 + 20 + 20 + 15;
in
{
  options.services.organism = {
    enable = mkEnableOption "organismd and its confined celld Nodes";
    package = mkOption {
      type = types.package;
      default = pkgs.callPackage ./package.nix { };
      description = "organismctl with matching celld and workerd passthru dependencies.";
    };
    celldPackage = mkOption {
      type = types.package;
      default = cfg.package.celld;
      description = "Explicit compatible runtime override; version must match package.celld.";
    };
    user = mkOption {
      type = types.str;
      default = "organism";
      description = "Dedicated system account.";
    };
    group = mkOption {
      type = types.str;
      default = "organism";
      description = "Dedicated system group.";
    };
    uid = mkOption {
      type = types.nullOr types.int;
      default = null;
      description = "Optional fixed UID for host policy.";
    };
    gid = mkOption {
      type = types.nullOr types.int;
      default = null;
      description = "Optional fixed GID for host policy.";
    };
    stateDirectory = mkOption {
      type = directoryName;
      default = "organism";
      description = "Persistent directory name under /var/lib; retained when disabled.";
    };
    runtimeDirectory = mkOption {
      type = directoryName;
      default = "organism";
      description = "Private directory name under /run.";
    };
    socketPath = mkOption {
      type = runtimePath;
      default = "/run/${cfg.runtimeDirectory}/organismd.sock";
      description = "API socket directly inside the private runtime directory.";
    };
    settings = mkOption {
      type = settingsType;
      default = { };
      description = "Non-secret daemon JSON settings. Rust validates semantics; paths and runtime version must agree with the unit.";
    };
    environmentFiles = mkOption {
      type = types.listOf runtimePath;
      default = [ ];
      description = "Runtime string paths to S3/OAuth environment files, never Nix path literals or secret values.";
    };
    secretsIdentityFile = mkOption {
      type = types.nullOr runtimePath;
      default = null;
      description = "Runtime source file loaded as organism-secrets-identity via LoadCredential.";
    };
    secretsIdentityEncryptedFile = mkOption {
      type = types.nullOr runtimePath;
      default = null;
      description = "Encrypted runtime source loaded via LoadCredentialEncrypted; mutually exclusive with secretsIdentityFile.";
    };
    extraPackages = mkOption {
      type = types.listOf types.package;
      default = [ ];
      description = "Optional child tools (tailscale, pingap, cloudflared, engine CLI). Managed tailscaled remains owned by organismd.";
    };
    nodeDrainTimeoutMs = mkOption {
      type = types.ints.positive;
      default = 40000;
      description = "celld shutdown bound in milliseconds; owns CELLD_SHUTDOWN_TOTAL_MS even over environment files.";
    };
    shutdownTimeoutSeconds = mkOption {
      type = types.ints.positive;
      default = lib.max 180 minimumStopSeconds;
      description = "systemd stop deadline; must accommodate API, parallel Nodes and managed-network drains plus cleanup.";
    };
    openTailscaleFirewall = mkEnableOption "the explicitly configured managed Tailscale UDP port only";
  };
  config = mkIf cfg.enable {
    assertions = [
      {
        assertion = cfg.shutdownTimeoutSeconds >= minimumStopSeconds;
        message = "services.organism.shutdownTimeoutSeconds must be at least ${toString minimumStopSeconds}s for the configured Node and managed-network drains.";
      }
      {
        assertion = cfg.user != "root" && cfg.group != "root" && cfg.uid != 0 && cfg.gid != 0;
        message = "services.organism requires a dedicated unprivileged account.";
      }
      {
        assertion = cfg.settings.dataDir == "/var/lib/${cfg.stateDirectory}";
        message = "services.organism.settings.dataDir must agree with stateDirectory.";
      }
      {
        assertion = cfg.settings.api.socket == cfg.socketPath;
        message = "services.organism.settings.api.socket must agree with socketPath.";
      }
      {
        assertion = builtins.dirOf cfg.socketPath == "/run/${cfg.runtimeDirectory}";
        message = "services.organism.socketPath must be directly inside its private runtime directory.";
      }
      {
        assertion = cfg.settings.celld.version == cfg.celldPackage.version;
        message = "services.organism.settings.celld.version must match celldPackage.version.";
      }
      {
        assertion = cfg.celldPackage.version == (cfg.package.celld.version or null);
        message = "services.organism runtime dependency must match package.celld.version.";
      }
      {
        assertion = cfg.secretsIdentityFile == null || cfg.secretsIdentityEncryptedFile == null;
        message = "services.organism age identity accepts only one credential source.";
      }
      {
        assertion = !(cfg.settings.budget ? placementWeight);
        message = "services.organism.settings.budget.placementWeight is retired.";
      }
      {
        assertion = lib.all (key: !(builtins.hasAttr key cfg.settings.celld)) [
          "idleEvictSeconds"
          "maxResidentCells"
          "ltxRetentionSeconds"
        ];
        message = "services.organism.settings.celld idleEvictSeconds, maxResidentCells and ltxRetentionSeconds are retired.";
      }
      {
        assertion = !(cfg.settings.secrets or { }) ? identityFile;
        message = "services.organism age identity must use a systemd credential, not settings.secrets.identityFile.";
      }
      {
        assertion = !cfg.openTailscaleFirewall || (cfg.settings.tailscale.port or 0) > 0;
        message = "services.organism needs an explicit Tailscale UDP port to open its firewall.";
      }
    ];
    users.groups.${cfg.group} = lib.optionalAttrs (cfg.gid != null) { inherit (cfg) gid; };
    users.users.${cfg.user} = {
      isSystemUser = true;
      inherit (cfg) group;
    }
    // lib.optionalAttrs (cfg.uid != null) { inherit (cfg) uid; };
    networking.firewall.allowedUDPPorts = lib.optional cfg.openTailscaleFirewall (
      cfg.settings.tailscale.port or 0
    );
    environment.systemPackages = [ cfg.package ];
    systemd.services.organism = {
      description = "Organism daemon and confined celld Nodes";
      wantedBy = [ "multi-user.target" ];
      after = [ "network-online.target" ];
      wants = [ "network-online.target" ];
      path = [
        cfg.celldPackage
        cfg.package.workerd
      ]
      ++ cfg.extraPackages;
      environment = {
        ORGANISM_CONFIG = toString rendered;
        SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
        HOME = cfg.settings.dataDir;
        XDG_RUNTIME_DIR = "/run/${cfg.runtimeDirectory}";
      };
      serviceConfig = {
        Type = "simple";
        User = cfg.user;
        Group = cfg.group;
        StateDirectory = cfg.stateDirectory;
        StateDirectoryMode = "0700";
        RuntimeDirectory = cfg.runtimeDirectory;
        RuntimeDirectoryMode = "0700";
        WorkingDirectory = cfg.settings.dataDir;
        EnvironmentFile = cfg.environmentFiles;
        LoadCredential = lib.optional (
          cfg.secretsIdentityFile != null
        ) "${identityName}:${cfg.secretsIdentityFile}";
        LoadCredentialEncrypted = lib.optional (
          cfg.secretsIdentityEncryptedFile != null
        ) "${identityName}:${cfg.secretsIdentityEncryptedFile}";
        # Do not let a legacy environment file restore the obsolete transport.
        UnsetEnvironment = [ "ORGANISM_SECRETS_IDENTITY" ];
        # env execs the daemon in place: foreground PID and signal semantics
        # are unchanged, but EnvironmentFile cannot extend its drain silently.
        ExecStart = "${pkgs.coreutils}/bin/env CELLD_SHUTDOWN_TOTAL_MS=${toString cfg.nodeDrainTimeoutMs} ${cfg.package}/bin/organismctl daemon --config ${rendered}";
        KillMode = "mixed";
        # Includes managed-network drains even when they are enabled later.
        TimeoutStopSec = "${toString cfg.shutdownTimeoutSeconds}s";
        Restart = "on-failure";
        RestartSec = "${
          toString (cfg.settings.lease.ttlSeconds + builtins.div (cfg.settings.lease.ttlSeconds + 5) 6 + 5)
        }s";
        UMask = "0077";
        NoNewPrivileges = true;
        ProtectSystem = "strict";
        ProtectHome = true;
        PrivateTmp = true;
        PrivateDevices = true;
        ProtectKernelTunables = true;
        ProtectKernelModules = true;
        ProtectKernelLogs = true;
        Delegate = cfg.settings.limits.mode == "cgroup";
        DelegateSubgroup = lib.mkIf (cfg.settings.limits.mode == "cgroup") "organismd";
        OOMPolicy = lib.mkIf (cfg.settings.limits.mode == "cgroup") "continue";
        ProtectControlGroups = cfg.settings.limits.mode == "none";
        # ProtectKernelTunables keeps /sys read-only. Reopen only the
        # cgroup mount; the service UID can write only its delegated subtree.
        ReadWritePaths = lib.optional (cfg.settings.limits.mode == "cgroup") "/sys/fs/cgroup";
        ProtectClock = true;
        ProtectHostname = true;
        ProtectProc = "invisible";
        ProcSubset = "pid";
        RestrictAddressFamilies = [
          "AF_UNIX"
          "AF_INET"
          "AF_INET6"
          "AF_NETLINK"
        ];
        RestrictNamespaces = true;
        RestrictRealtime = true;
        RestrictSUIDSGID = true;
        RemoveIPC = true;
        LockPersonality = true;
        # V8 JIT needs executable mappings and pkey_alloc. Never inherit MDWE.
        MemoryDenyWriteExecute = false;
        CapabilityBoundingSet = [ ];
        AmbientCapabilities = [ ];
        SystemCallArchitectures = "native";
        SystemCallFilter = [
          "@system-service"
          "@pkey"
          "~@resources"
          "~@privileged"
        ];
      };
    };
  };
}
