# Public NixOS module evaluation: no daemon, storage or host state required.
{ pkgs }:
let
  lib = pkgs.lib;
  evaluate =
    extra:
    (import "${pkgs.path}/nixos/lib/eval-config.nix" {
      system = pkgs.stdenv.hostPlatform.system;
      modules = [
        ../module.nix
        {
          system.stateVersion = "26.05";
          boot.loader.grub.enable = false;
          fileSystems."/".fsType = "tmpfs";
        }
        extra
      ];
    }).config;
  enabled =
    extra:
    evaluate {
      services.organism = {
        enable = true;
        settings.bucket = "fixture";
      }
      // extra;
    };
  failures = c: map (a: a.message) (lib.filter (a: !a.assertion) c.assertions);
  rejects = fragment: c: lib.any (lib.hasInfix fragment) (failures c);
  base = enabled { };
  retention = enabled {
    settings = {
      bucket = "fixture";
      celld.ltxRetentionSeconds = 86400;
    };
  };
  unenforced = enabled {
    settings = {
      bucket = "fixture";
      limits.mode = "none";
    };
  };
  custom = enabled {
    user = "worker-host";
    group = "worker-host";
    uid = 1234;
    gid = 1234;
    stateDirectory = "custom-organism";
    runtimeDirectory = "custom-organism";
    socketPath = "/run/custom-organism/api.sock";
    package = base.services.organism.package.overrideAttrs (_: {
      pname = "custom-organismctl";
    });
  };
in
assert !(evaluate { }).systemd.services ? organism;
assert failures base == [ ];
assert rejects "ltxRetentionSeconds" retention;
assert !(base.services.organism.settings.budget ? placementWeight);
assert failures unenforced == [ ];
assert !unenforced.systemd.services.organism.serviceConfig.Delegate;
assert unenforced.systemd.services.organism.serviceConfig.ProtectControlGroups;
assert
  base.services.organism.settings.celld.version == base.services.organism.package.celld.version;
assert base.services.organism.settings.limits.mode == "cgroup";
assert base.systemd.services.organism.serviceConfig.User == "organism";
assert lib.elem base.services.organism.package.workerd base.systemd.services.organism.path;
assert base.systemd.services.organism.serviceConfig.RuntimeDirectoryMode == "0700";
assert base.systemd.services.organism.serviceConfig.Delegate == true;
assert base.systemd.services.organism.serviceConfig.DelegateSubgroup == "organismd";
assert base.systemd.services.organism.serviceConfig.OOMPolicy == "continue";
assert base.systemd.services.organism.serviceConfig.ProtectControlGroups == false;
assert base.systemd.services.organism.serviceConfig.MemoryDenyWriteExecute == false;
assert lib.elem "AF_NETLINK" base.systemd.services.organism.serviceConfig.RestrictAddressFamilies;
assert base.networking.firewall.allowedTCPPorts == [ ];
assert base.networking.firewall.allowedUDPPorts == [ ];
assert !base.services.tailscale.enable;
assert
  (enabled {
    settings = {
      bucket = "fixture";
      tailscale.port = 41642;
    };
  }).networking.firewall.allowedUDPPorts == [ ];
assert rejects "Tailscale" (enabled {
  openTailscaleFirewall = true;
  settings = {
    bucket = "fixture";
    tailscale.port = 0;
  };
});
assert base.systemd.services.organism.serviceConfig.KillMode == "mixed";
assert base.systemd.services.organism.serviceConfig.TimeoutStopSec == "180s";
assert base.systemd.services.organism.serviceConfig.RestartSec == "40s";
assert !(base.systemd.services.organism.serviceConfig ? MemoryMax);
assert
  (enabled {
    settings = {
      bucket = "fixture";
      lease.ttlSeconds = 7;
    };
  }).systemd.services.organism.serviceConfig.RestartSec == "14s";
assert rejects "shutdownTimeoutSeconds" (enabled {
  shutdownTimeoutSeconds = 100;
});
assert rejects "shutdownTimeoutSeconds" (enabled {
  nodeDrainTimeoutMs = 120000;
  shutdownTimeoutSeconds = 180;
});
assert
  (enabled { nodeDrainTimeoutMs = 120000; }).systemd.services.organism.serviceConfig.TimeoutStopSec
  == "242s";
assert failures custom == [ ];
assert custom.services.organism.settings.dataDir == "/var/lib/custom-organism";
assert custom.services.organism.settings.api.socket == "/run/custom-organism/api.sock";
assert custom.users.users.worker-host.uid == 1234;
assert
  !(builtins.tryEval (
    builtins.deepSeq
      (enabled {
        environmentFiles = [ ../module.nix ];
      }).services.organism.environmentFiles
      true
  )).success;
assert rejects "one credential source" (enabled {
  secretsIdentityFile = "/run/identity";
  secretsIdentityEncryptedFile = "/run/identity.enc";
});
assert rejects "celld.version" (enabled {
  settings = {
    bucket = "fixture";
    celld.version = "wrong";
  };
});
assert rejects "dataDir" (enabled {
  settings = {
    bucket = "fixture";
    dataDir = "/tmp/wrong";
  };
});
assert rejects "api.socket" (enabled {
  settings = {
    bucket = "fixture";
    api.socket = "/tmp/wrong.sock";
  };
});
assert rejects "runtime directory" (enabled {
  socketPath = "/tmp/wrong.sock";
});
assert rejects "runtime dependency" (enabled {
  celldPackage = base.services.organism.celldPackage.overrideAttrs (_: {
    version = "wrong";
    __intentionallyOverridingVersion = true;
  });
});
assert rejects "age identity" (enabled {
  settings = {
    bucket = "fixture";
    secrets = {
      listen = "127.0.0.1:3005";
      identityFile = "/tmp/key";
    };
  };
});
assert rejects "Tailscale" (enabled {
  openTailscaleFirewall = true;
});
assert
  (enabled {
    openTailscaleFirewall = true;
    settings = {
      bucket = "fixture";
      tailscale.port = 41642;
    };
  }).networking.firewall.allowedUDPPorts == [ 41642 ];
assert
  (enabled {
    openTailscaleFirewall = true;
    settings = {
      bucket = "fixture";
      tailscale.port = 41642;
      api.listen = "0.0.0.0:3004";
    };
  }).networking.firewall.allowedTCPPorts == [ ];
true
