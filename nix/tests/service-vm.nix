# Strict installed-service acceptance. No harness daemon or fake celld.
{ pkgs }:
pkgs.testers.runNixOSTest {
  name = "organism-confined-node";
  nodes.machine = { lib, ... }: {
    imports = [ ../module.nix ];
    # Test infrastructure only: the module must never replace the host kernel.
    boot.kernelPackages = pkgs.linuxPackages_latest;
    boot.kernelParams = [ "lsm=landlock,lockdown,yama,integrity,apparmor,bpf" ];
    virtualisation.memorySize = 6144;
    virtualisation.cores = 4;
    virtualisation.diskSize = 8192;
    environment.systemPackages = [
      pkgs.curl
      pkgs.python3
      pkgs.jq
      pkgs.age
    ];
    users.users.outsider.isNormalUser = true;
    services.organism = {
      enable = true;
      environmentFiles = [ "/run/fixtures/organism.env" ];
      secretsIdentityFile = "/run/fixtures/identity";
      settings = {
        bucket = "organism-test";
        endpoint = "http://127.0.0.1:8333";
        region = "us-east-1";
        api.listen = "127.0.0.1:3004";
        secrets.listen = "127.0.0.1:3005";
        sandbox.mode = "landlock";
        storageCredentials = {
          mode = "prefix";
          backend = "seaweedfs";
        };
        budget = {
          memoryMb = 2048;
          placementWeight = 8;
        };
      };
    };
    systemd.services.organism = {
      # Explicit start lets acceptance exercise missing credentials first.
      wantedBy = lib.mkForce [ ];
      after = [ "fixture-store.service" ];
      requires = [ "fixture-store.service" ];
    };
    systemd.services.fixture-credentials = {
      serviceConfig.Type = "oneshot";
      serviceConfig.RemainAfterExit = true;
      path = [
        pkgs.coreutils
        pkgs.openssl
        pkgs.jq
        pkgs.age
      ];
      script = ''
        set -euo pipefail
        umask 0077
        mkdir -p /run/fixtures
        chmod 0700 /run/fixtures
        secret=$(openssl rand -hex 32)
        printf 'AWS_ACCESS_KEY_ID=organism-test\nAWS_SECRET_ACCESS_KEY=%s\n' "$secret" >/run/fixtures/organism.env
        # Legacy transport must be removed by the unit, not reach the daemon.
        printf 'ORGANISM_SECRETS_IDENTITY=obsolete-transport\n' >>/run/fixtures/organism.env
        printf 'ORGANISM_VM_PRIVATE_SENTINEL=%s\nORGANISM_TAILSCALE_CLIENT_SECRET=%s\n' "$secret" "$secret" >>/run/fixtures/organism.env
        jq -n --arg secret "$secret" '{identities:[{name:"organism-test",credentials:[{accessKey:"organism-test",secretKey:$secret}],actions:["Read","Write","List","Admin"]}]}' >/run/fixtures/s3.json
        age-keygen -o /run/fixtures/identity 2>/dev/null
      '';
    };
    # Disposable store is TEST infrastructure, never installed by the module.
    systemd.services.fixture-store = {
      requires = [ "fixture-credentials.service" ];
      after = [ "fixture-credentials.service" ];
      serviceConfig = {
        StateDirectory = "organism-test-store";
        RuntimeDirectory = "organism-test-store";
        ExecStart = "${pkgs.seaweedfs}/bin/weed server -dir=/var/lib/organism-test-store -ip=127.0.0.1 -ip.bind=127.0.0.1 -master.telemetry=false -master.volumeSizeLimitMB=128 -volume.max=32 -filer -filer.localSocket=/run/organism-test-store/filer.sock -s3 -s3.port=8333 -s3.config=/run/fixtures/s3.json -s3.iam=true -s3.iam.readOnly=false";
        TimeoutStartSec = "150s";
      };
      path = [
        pkgs.coreutils
        pkgs.curl
      ];
      postStart = ''
        set -euo pipefail
        ready=
        for _ in $(seq 60); do
          if echo 's3.bucket.create -name organism-test' | ${pkgs.seaweedfs}/bin/weed shell -master=127.0.0.1:9333; then
            ready=1
            break
          fi
          sleep 1
        done
        test "$ready" = 1
        for _ in $(seq 60); do
          code=$(curl --silent --max-time 2 --output /dev/null --write-out '%{http_code}' http://127.0.0.1:8333/organism-test || true)
          if [[ "$code" =~ ^[1-4][0-9][0-9]$ ]]; then exit 0; fi
          sleep 1
        done
        exit 1
      '';
    };
  };
  testScript = ''
    import json
    import shlex
    import urllib.parse

    start_all()
    machine.wait_for_unit("multi-user.target")
    machine.succeed("systemctl start fixture-store.service", timeout=160)

    with subtest("missing runtime environment file fails closed"):
        machine.succeed("mv /run/fixtures/organism.env /run/fixtures/organism.env.saved")
        machine.fail("systemctl start organism.service")
        # Stopping cancels auto-restart and may unload the failed unit;
        # no reset-failed is needed (or valid after it has been unloaded).
        machine.succeed("systemctl stop organism.service")
        machine.succeed("mv /run/fixtures/organism.env.saved /run/fixtures/organism.env")

    with subtest("missing age credential fails closed"):
        machine.succeed("mv /run/fixtures/identity /run/fixtures/identity.saved")
        # Type=simple may report success before child credential setup fails.
        # Assert the eventual specific systemd credential failure, not that race.
        code, _ = machine.execute("systemctl start organism.service")
        assert code in [0, 1], code
        machine.wait_until_succeeds("test $(systemctl show -p ExecMainStatus --value organism.service) = 243", timeout=15)
        machine.succeed("test ! -S /run/organism/organismd.sock")
        machine.succeed("systemctl stop organism.service")
        machine.succeed("mv /run/fixtures/identity.saved /run/fixtures/identity")

    machine.succeed("systemctl start organism.service")
    socket = "/run/organism/organismd.sock"
    def api(method, path, body=None, expected=200):
        args = ["curl", "--silent", "--show-error", "--max-time", "120", "--unix-socket", socket,
                "-X", method, "-H", "Content-Type: application/json", "-w", "\\n%{http_code}"]
        if body is not None:
            args += ["--data-binary", json.dumps(body)]
        args += ["http://localhost" + path]
        output = machine.succeed(shlex.join(args), timeout=130)
        payload, code = output.rsplit("\n", 1)
        assert int(code) == expected, (code, payload)
        return json.loads(payload)

    machine.wait_until_succeeds("curl --fail --silent --max-time 3 --unix-socket " + socket + " http://localhost/status >/dev/null", timeout=120)
    with subtest("strict Landlock prerequisites and private admin socket"):
        status = api("GET", "/status")
        assert status["sandbox"]["mode"] == "landlock", status
        assert status["sandbox"]["abi"] >= 9, status
        machine.succeed("test $(stat -c %a /run/organism) = 700 && test $(stat -c %a /var/lib/organism) = 700 && test $(stat -c %a " + socket + ") = 600")
        machine.fail("su -s /bin/sh outsider -c 'curl --fail --max-time 3 --unix-socket " + socket + " http://localhost/status'")
        assert machine.succeed("curl --silent --max-time 3 -o /dev/null -w '%{http_code}' http://127.0.0.1:3004/status") == "401"
        assert machine.succeed("curl --silent --max-time 3 -H 'Authorization: Bearer invalid-test-token' -o /dev/null -w '%{http_code}' http://127.0.0.1:3004/status") == "401"

    # Same probe Worker as tests/sandbox.rs, deployed through the public API.
    worker = {"module": {"name": "worker.js", "content": """
    export default { async fetch(request) {
      const url = new URL(request.url).searchParams.get("url");
      if (!url) return new Response("confined Worker");
      try {
        const response = await fetch(url, {signal: AbortSignal.timeout(5000)});
        return new Response("reached " + response.status);
      } catch (error) { return new Response("failed " + error); }
    }};
    """}, "config": {"compatibility_date": "2026-09-01"}}

    apps = {}
    with subtest("real celld Nodes deploy and serve under the installed hardening"):
        for name in ["alpha", "beta"]:
            api("POST", "/apps", {"name": name}, expected=201)
            artifact = api("POST", "/artifacts", worker, expected=201)["id"]
            api("POST", "/apps/" + name + "/commit", {
                "workers": [{"script": name, "artifact": artifact, "service": None, "public": None}],
                "defaultScript": name})
            app = api("GET", "/apps/" + name)
            assert app["storageCredentials"]["state"] == "issued", app
            assert len(app["nodes"]) == 1, app
            node = app["nodes"][0]
            assert node["sandboxed"] and node["running"], app
            pid = str(node["pid"])
            machine.succeed("grep -q '^NoNewPrivs:[[:space:]]*1' /proc/" + pid + "/status")
            # Check names only; never expose child environment values.
            env_names = machine.succeed("python3 -c " + shlex.quote("from pathlib import Path; print('\\n'.join(x.split(b'=')[0].decode() for x in Path('/proc/" + pid + "/environ').read_bytes().split(b'\\0') if x))"))
            assert "ORGANISM_SECRETS_IDENTITY" not in env_names
            assert "ORGANISM_TAILSCALE_CLIENT_SECRET" not in env_names
            assert "ORGANISM_API_TOKEN" not in env_names
            assert "ORGANISM_VM_PRIVATE_SENTINEL" not in env_names
            assert "CREDENTIALS_DIRECTORY" not in env_names
            assert "AWS_SESSION_TOKEN" not in env_names
            # Compare in the guest without returning any credential values.
            credential_check = "from pathlib import Path; import json; node = dict(x.split(b'=', 1) for x in Path('/proc/" + pid + "/environ').read_bytes().split(b'\\0') if x); admin = json.loads(Path('/run/fixtures/s3.json').read_text())['identities'][0]['credentials'][0]; assert node.get(b'AWS_ACCESS_KEY_ID') and node[b'AWS_ACCESS_KEY_ID'] != admin['accessKey'].encode(); assert node.get(b'AWS_SECRET_ACCESS_KEY') and node[b'AWS_SECRET_ACCESS_KEY'] != admin['secretKey'].encode()"
            machine.succeed("python3 -c " + shlex.quote(credential_check))
            machine.wait_until_succeeds("curl --fail --silent --max-time 10 http://127.0.0.1:" + str(app["port"]) + "/ | grep -qx 'confined Worker'", timeout=60)
            apps[name] = app

    def probe(target):
        url = "http://127.0.0.1:" + str(apps["alpha"]["port"]) + "/?url=" + urllib.parse.quote(target, safe="")
        return machine.succeed("curl --fail --silent --max-time 15 " + shlex.quote(url), timeout=20)

    with subtest("confinement denies other Apps and TCP API but permits broker"):
        assert probe("http://127.0.0.1:3005/apps/alpha/secrets") == "reached 401"
        for port in [apps["beta"]["port"], apps["beta"]["port"] + 1, 3004]:
            assert probe("http://127.0.0.1:" + str(port) + "/status").startswith("failed")

    with subtest("fixture credential bytes never enter generated store artifacts"):
        machine.succeed("python3 - <<'PY'\nfrom pathlib import Path\nimport json, subprocess\nsecret = json.loads(Path('/run/fixtures/s3.json').read_text())['identities'][0]['credentials'][0]['secretKey'].encode()\nidentity = next(x for x in Path('/run/fixtures/identity').read_bytes().splitlines() if x.startswith(b'AGE-SECRET-KEY-'))\nunit = subprocess.check_output(['systemctl', 'cat', 'organism.service'])\nenv = subprocess.check_output(['systemctl', 'show', '-p', 'Environment', '--value', 'organism.service']).decode()\nconfig = next(x.split('=', 1)[1] for x in env.split() if x.startswith('ORGANISM_CONFIG='))\nfor content in [unit, Path(config).read_bytes()]:\n    assert secret not in content and identity not in content\nPY")

    with subtest("clean stop and restart retains Apps and serving Deployment"):
        machine.succeed("systemctl stop organism.service", timeout=210)
        for app in apps.values():
            machine.succeed("test ! -e /proc/" + str(app["nodes"][0]["pid"]))
        machine.succeed("test -d /var/lib/organism && systemctl start organism.service")
        machine.wait_until_succeeds("curl --fail --silent --max-time 3 --unix-socket " + socket + " http://localhost/status >/dev/null", timeout=120)
        for name in apps:
            app = api("GET", "/apps/" + name)
            assert app["nodes"][0]["sandboxed"], app
            machine.wait_until_succeeds("curl --fail --silent --max-time 10 http://127.0.0.1:" + str(app["port"]) + "/ | grep -qx 'confined Worker'", timeout=90)
  '';
}
