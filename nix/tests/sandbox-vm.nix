# A machine whose kernel has the Landlock ABI the sandbox needs, for hosts whose
# own kernel is older. sandbox-vm.sh builds the test binaries on the host, boots
# this machine with the host's Nix store and the checkout shared read-only, and
# reads the tests' exit status back from the job directory.
{ pkgs }:
let
  machine =
    { config, lib, ... }:
    {
      imports = [ (pkgs.path + "/nixos/modules/virtualisation/qemu-vm.nix") ];

      networking.hostName = "sandbox-vm";
      system.stateVersion = lib.trivial.release;
      boot.kernelPackages = pkgs.linuxPackages_latest;
      # Leave the console, which is the job's log, to failures and the tests.
      boot.kernelParams = [
        "systemd.show_status=error"
        "TERM=dumb"
        # With -no-reboot below, a panic ends the machine.
        "panic=-1"
      ];
      systemd.services."serial-getty@ttyS0".enable = false;

      virtualisation = {
        cores = 4;
        memorySize = 8192;
        graphics = false;
        # Nothing outlives a run, so the root is a tmpfs.
        diskImage = null;
        writableStore = false;
        # Never fall back to emulation, which is too slow for the tests' deadlines.
        qemu.forceAccel = true;
        sharedDirectories.checkout = {
          source = ''"$ORGANISM_VM_CHECKOUT"'';
          target = "/checkout";
        };
        sharedDirectories.job = {
          source = ''"$ORGANISM_VM_JOB"'';
          target = "/job";
        };
        # An unprivileged virtiofsd cannot write files as the guest's root, so
        # the result leaves through a port of its own.
        qemu.options = [
          "-no-reboot"
          # Expands to nothing, but only once every share's daemon listens: the
          # script starts QEMU without waiting, and QEMU ends if one does not.
          ''$(for tag in ${toString (lib.attrNames config.virtualisation.sharedDirectories)}; do timeout 30 sh -c 'until [ -S "$0" ]; do sleep 0.1; done' "$NIX_VIRTIOFS_DIR/$tag"; done)''
          "-device virtio-serial"
          ''-chardev file,id=result,path="$ORGANISM_VM_JOB"/result''
          "-device virtserialport,chardev=result,name=result"
        ];
      };

      # What the tests run beside the devenv shell's own packages.
      environment.systemPackages = [
        pkgs.perl
        pkgs.procps
      ];
      # Not the uid of a user on the host, so the shared files are someone
      # else's here, wherever this runs.
      users.users.tester = {
        isNormalUser = true;
        uid = 2000;
      };

      systemd.services.organism-tests = {
        wantedBy = [ "multi-user.target" ];
        wants = [ "network-online.target" ];
        after = [ "network-online.target" ];
        serviceConfig = {
          Type = "oneshot";
          User = "tester";
          WorkingDirectory = "~";
          # organismd puts Instances in cgroups beside this leaf, which it knows
          # by its name.
          Delegate = true;
          DelegateSubgroup = "organismd";
          StandardOutput = "tty";
          StandardError = "tty";
          TTYPath = "/dev/ttyS0";
          TimeoutStartSec = "infinity";
          # SeaweedFS is still running at the end, and takes 25 s to stop itself.
          KillSignal = "SIGKILL";
          ExecStartPre = "+${pkgs.writeShellScript "organism-tests-prepare" ''
            set -euo pipefail
            source /job/job.env
            export PATH=/run/current-system/sw/bin
            # Test binaries hold absolute paths into the checkout.
            mkdir -p "$checkout"
            mount --bind /checkout "$checkout"
            # SeaweedFS keeps its data below it.
            mount -t tmpfs -o mode=0755,uid=tester tmpfs "$checkout/.devenv/state"
          ''}";
          ExecStart = pkgs.writeShellScript "organism-tests" ''
            source /job/job.env
            export PATH="$PATH:/run/current-system/sw/bin"
            cd "$checkout"
            source nix/tests/sandbox-vm-guest.sh
          '';
          # Runs however the service ended. Without the file the host fails.
          ExecStopPost = "+${pkgs.writeShellScript "organism-tests-finish" ''
            export PATH=/run/current-system/sw/bin
            echo "$SERVICE_RESULT $EXIT_STATUS" > /dev/virtio-ports/result
            # At once: nothing here needs an orderly shutdown, which has hung.
            systemctl poweroff --force --force
          ''}";
        };
      };
    };
in
(pkgs.nixos machine).config.system.build.vm
