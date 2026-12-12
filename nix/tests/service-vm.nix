# Strict installed-service acceptance. No harness daemon or fake celld.
{
  pkgs,
  oomOnly ? false,
}:
pkgs.testers.runNixOSTest {
  name = if oomOnly then "organism-instance-oom" else "organism-confined-node";
  nodes.machine = { lib, config, ... }: {
    imports = [ ../module.nix ];
    # Test infrastructure only: the module must never replace the host kernel.
    boot.kernelPackages = pkgs.linuxPackages_latest;
    boot.kernelParams = [ "lsm=landlock,lockdown,yama,integrity,apparmor,bpf" ];
    # Override the NixOS test default (2): allow leaf OOM kills but panic on global OOM.
    boot.kernel.sysctl."vm.panic_on_oom" = 1;
    virtualisation.memorySize = 6144;
    virtualisation.cores = 4;
    virtualisation.diskSize = 8192;
    environment.systemPackages = [
      pkgs.curl
      (pkgs.callPackage ../celld.nix { })
      (pkgs.python3.withPackages (p: [ p.boto3 ]))
      pkgs.jq
      pkgs.age
    ];
    users.users.outsider.isNormalUser = true;
    services.organism = {
      enable = true;
      environmentFiles = [ "/run/fixtures/organism.env" ];
      secretsIdentityFile = "/run/fixtures/identity";
      extraPackages = lib.optional (!oomOnly) pkgs.tailscale;
      settings = {
        # Keep crash-recovery acceptance bounded while exercising a nondefault TTL.
        lease.ttlSeconds = 12;
        bucket = "organism-test";
        endpoint = "http://127.0.0.1:8333";
        region = "us-east-1";
        api.listen = "127.0.0.1:3004";
        secrets = { };
        sandbox.mode = "landlock";
        storageCredentials = {
          mode = "prefix";
          backend = "seaweedfs";
        };
        budget.memoryMb = 2048;
      } // lib.optionalAttrs (!oomOnly) {
        # Only the full lifecycle tests manage network services. An OOM probe
        # must be able to delete its Apps without contacting the refusing API.
        tailscale = {
          tags = [ "tag:organism" ];
          port = 41642;
          # Never reach an external OAuth API or join a real tailnet.
          apiUrl = "http://127.0.0.1:9";
        };
      };
    };
    specialisation.disabled.configuration.services.organism.enable = lib.mkForce false;
    systemd.services.organism = lib.mkIf config.services.organism.enable {
      # Run a real AF_NETLINK operation under exactly the installed restrictions.
      serviceConfig.ExecStartPre = [
        "${pkgs.python3}/bin/python3 -c 'import socket; s=socket.socket(socket.AF_NETLINK, socket.SOCK_RAW, socket.NETLINK_ROUTE); s.bind((0,0)); s.close()'"
      ];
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
        printf 'ORGANISM_SECRETS_IDENTITY=obsolete-transport\nCELLD_SHUTDOWN_TOTAL_MS=999999\n' >>/run/fixtures/organism.env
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
    import time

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
        machine.wait_until_succeeds("systemctl show -p ExecStartPre --value organism.service | grep -q 'status=243'", timeout=15)
        machine.succeed("test ! -S /run/organism/organismd.sock")
        machine.succeed("systemctl stop organism.service")
        machine.succeed("mv /run/fixtures/identity.saved /run/fixtures/identity")

    machine.succeed("systemctl start organism.service")
    socket = "/run/organism/organismd.sock"
    def api(method, path, body=None, expected=200, headers=None, timeout=120):
        args = ["curl", "--silent", "--show-error", "--max-time", str(timeout), "--unix-socket", socket,
                "-X", method, "-H", "Content-Type: application/json", "-w", "\\n%{http_code}"]
        for key, value in (headers or {}).items():
            args += ["-H", key + ": " + value]
        if body is not None:
            args += ["--data-binary", json.dumps(body)]
        args += ["http://localhost" + path]
        output = machine.succeed(shlex.join(args), timeout=timeout + 10)
        payload, code = output.rsplit("\n", 1)
        assert int(code) == expected, (code, payload)
        return json.loads(payload) if payload else None

    machine.wait_until_succeeds("curl --fail --silent --max-time 3 --unix-socket " + socket + " http://localhost/status >/dev/null", timeout=120)
    with subtest("strict Landlock prerequisites and private admin socket"):
        status = api("GET", "/status")
        assert status["sandbox"]["mode"] == "landlock", status
        assert status["sandbox"]["abi"] >= 9, status
        machine.succeed("test $(stat -c %a /run/organism) = 700 && test $(stat -c %a /var/lib/organism) = 700 && test $(stat -c %a " + socket + ") = 600")
        machine.fail("su -s /bin/sh outsider -c 'curl --fail --max-time 3 --unix-socket " + socket + " http://localhost/status'")
        assert machine.succeed("curl --silent --max-time 3 -o /dev/null -w '%{http_code}' http://127.0.0.1:3004/status") == "401"
        assert machine.succeed("curl --silent --max-time 3 -H 'Authorization: Bearer invalid-test-token' -o /dev/null -w '%{http_code}' http://127.0.0.1:3004/status") == "401"

    unit = machine.succeed("systemctl show -p ControlGroup --value organism.service").strip()
    service_cgroup = "/sys/fs/cgroup" + unit
  ''
  + pkgs.lib.optionalString oomOnly ''
    with subtest("workerd Instance hits its delegated memory Ceiling and restarts after OOM"):
        assert api("GET", "/status")["limits"]["mode"] == "cgroup"
        assert machine.succeed("cat /proc/sys/vm/panic_on_oom").strip() == "1"
        ceiling = 256
        app_path = "/apps/oom-probe"
        # One explicit reservation leaves a 256 MiB automatic share for the probe.
        api("POST", "/apps", {"name": "reserved", "memoryMb": 1792}, expected=201)
        api("POST", "/apps", {"name": "oom-probe"}, expected=201)
        oom_worker = {"module": {"name": "worker.js", "content": """
    export default { fetch(request) {
      if (new URL(request.url).pathname !== "/exhaust") return new Response("oom probe ready");
      const allocations = [];
      const encoder = new TextEncoder();
      return new Response(new ReadableStream({
        async pull(controller) {
          // Retain and dirty external buffers to charge real pages, not V8 heap reservations.
          allocations.push(new Uint8Array(8 * 1024 * 1024).fill(0xab));
          controller.enqueue(encoder.encode(allocations.length === 1 ? "oom allocator touched pages\\n" : "."));
          // Bound the workload even if the kernel fails to enforce the Ceiling.
          if (allocations.length === 64) controller.close();
          else await new Promise(resolve => setTimeout(resolve, 50));
        }
      }));
    }};
    """}, "config": {"compatibility_date": "2026-09-01"}}
        artifact = api("POST", "/artifacts", oom_worker, expected=201)["id"]
        def commit_body(artifact):
            return {"workers": [{"script": "oom-probe", "artifact": artifact, "service": None, "public": None}],
                    "defaultScript": "oom-probe"}
        api("POST", app_path + "/commit", commit_body(artifact))
        before = api("GET", app_path)
        node = before["nodes"][0]
        assert node["running"] and node["sandboxed"] and node["pid"] > 0, node
        assert node["memoryMb"] == ceiling and node["cgroup"]["oomKills"] == 0, node
        parent_pid = machine.succeed("systemctl show -p MainPID --value organism.service").strip()

        def memory_leaf(pid, limit=ceiling):
            membership = machine.succeed("grep '^0::' /proc/" + str(pid) + "/cgroup").strip()[3:]
            assert membership.rsplit("/", 1)[0] == unit, membership
            assert membership != unit + "/organismd", membership
            leaf = "/sys/fs/cgroup" + membership
            actual = int(machine.succeed("cat " + shlex.quote(leaf + "/memory.max")))
            assert actual == limit * 1024 * 1024, (pid, leaf, actual, limit)
            print(f"Ceiling: pid={pid} leaf={leaf} memory.max={actual}")
            return leaf

        def oom_kills():
            # The old leaf can be removed on exit; ancestor memory.events is hierarchical.
            return int(machine.succeed("awk '$1 == \"oom_kill\" {print $2}' " + shlex.quote(service_cgroup + "/memory.events")))

        def wait_for_probe(predicate, description, timeout):
            deadline = time.monotonic() + timeout
            while True:
                app = api("GET", app_path, timeout=3)
                if predicate(app["nodes"][0]):
                    return app
                assert time.monotonic() < deadline, (description, app)
                time.sleep(0.05)

        memory_leaf(node["pid"])
        pinned = 192
        manual = api("PATCH", app_path, {"memoryMb": pinned})
        old_pid = manual["nodes"][0]["pid"]
        assert old_pid != node["pid"] and manual["version"] == before["version"], manual
        old_leaf = memory_leaf(old_pid, pinned)

        # Hold the predecessor in the isolated guest so both leaves remain
        # observable after the candidate is published and before drain ends.
        roll = ["curl", "--fail", "--silent", "--show-error", "--max-time", "25",
                "--unix-socket", socket, "-X", "PATCH", "-H", "Content-Type: application/json",
                "--data-binary", json.dumps({"memoryMb": None}), "http://localhost" + app_path]
        machine.succeed("kill -STOP " + str(old_pid))
        try:
            machine.succeed(shlex.join(roll) + " >/run/oom-probe-roll &")
            before = wait_for_probe(lambda n: n["running"] and n["pid"] != old_pid, "Roll candidate", 15)
            node = before["nodes"][0]
            assert node["generation"] == 2 and node["memoryMb"] == ceiling, node
            assert before["roll"]["overcommitMb"] == pinned, before
            assert memory_leaf(node["pid"]) != memory_leaf(old_pid, pinned) == old_leaf
            print(f"Roll: predecessor={old_pid} candidate={node['pid']} overcommitMb={before['roll']['overcommitMb']}")
        finally:
            machine.execute("kill -CONT " + str(old_pid))
        machine.wait_until_succeeds("test ! -e /proc/" + str(old_pid) + " && jq -e '.version' /run/oom-probe-roll", timeout=20)

        kills_before = oom_kills()
        url = "http://127.0.0.1:" + str(before["port"])
        assert machine.succeed("curl --fail --silent --max-time 5 " + url) == "oom probe ready"
        machine.succeed("curl --fail --silent --no-buffer --max-time 15 " + url + "/exhaust >/run/oom-probe-response &")
        # Poll promptly: the first backoff lasts one second.
        down = wait_for_probe(lambda n: not n["running"] and n.get("backoff") is not None, "OOM and backoff", 15)["nodes"][0]
        assert down["pid"] == node["pid"] and down["exitReason"] == "oom", down
        assert down["backoff"]["delayMs"] == 1000, down
        machine.succeed("grep -qx 'oom allocator touched pages' /run/oom-probe-response")
        # A group OOM need not increment oom_kill exactly once. The fresh
        # leaf's positive count must account for the whole service delta.
        leaf_kills = down["cgroup"]["oomKills"]
        kills_after = oom_kills()
        assert leaf_kills > 0 and kills_after - kills_before == leaf_kills, (leaf_kills, kills_before, kills_after)
        print(f"OOM: pid={down['pid']} exitReason={down['exitReason']} delayMs={down['backoff']['delayMs']} "
              f"leaf oom_kill={leaf_kills} service oom_kill={kills_before}->{kills_after}")
        machine.succeed("journalctl -u organism.service --no-pager | grep -F " +
                        shlex.quote("workerd Instance " + str(node["pid"]) + " exited (reason: oom)"))
        machine.succeed("test ! -e /proc/" + str(node["pid"]))

        after = wait_for_probe(lambda n: n["running"] and n["pid"] != node["pid"], "restarted Instance", 90)
        replacement = after["nodes"][0]
        assert after["version"] == before["version"] and replacement["generation"] == node["generation"], after
        assert replacement["restarts"] == node["restarts"] + 1, replacement
        memory_leaf(replacement["pid"])
        assert machine.succeed("systemctl show -p MainPID --value organism.service").strip() == parent_pid
        response = machine.succeed("curl --fail --silent --max-time 5 http://127.0.0.1:" + str(after["port"]))
        assert response == "oom probe ready", response
        print(f"Recovered: pid={replacement['pid']} daemon={parent_pid} version={after['version']} "
              f"generation={replacement['generation']} restarts={replacement['restarts']} response={response}")
        api("DELETE", app_path, expected=204)
        api("DELETE", "/apps/reserved", expected=204)
  ''
  + pkgs.lib.optionalString (!oomOnly) ''
    # Same probe Worker as tests/sandbox.rs, deployed through the public API.
    worker = {"module": {"name": "worker.js", "content": """
    export default { async fetch(request, env) {
      if (new URL(request.url).pathname === "/secret") {
        return new Response(env.LIFECYCLE === "fixture-native-retained" ? "present" : "missing");
      }
      if (new URL(request.url).pathname === "/slow") {
        console.log("installed slow request accepted");
        await new Promise(resolve => setTimeout(resolve, 1000));
        return new Response("finished in flight");
      }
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
                "defaultScript": name,
                "secrets": {name: {"LIFECYCLE": {"type": "secret_text", "text": "fixture-native-retained"}}}})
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
            credential_check = "from pathlib import Path; import json; node = dict(x.split(b'=', 1) for x in Path('/proc/" + pid + "/environ').read_bytes().split(b'\\0') if x); admin = json.loads(Path('/run/fixtures/s3.json').read_text())['identities'][0]['credentials'][0]; assert node[b'CELLD_SHUTDOWN_TOTAL_MS'] == b'40000'; assert node.get(b'AWS_ACCESS_KEY_ID') and node[b'AWS_ACCESS_KEY_ID'] != admin['accessKey'].encode(); assert node.get(b'AWS_SECRET_ACCESS_KEY') and node[b'AWS_SECRET_ACCESS_KEY'] != admin['secretKey'].encode()"
            machine.succeed("python3 -c " + shlex.quote(credential_check))
            machine.wait_until_succeeds("curl --fail --silent --max-time 10 http://127.0.0.1:" + str(app["port"]) + "/ | grep -qx 'confined Worker'", timeout=60)
            apps[name] = app

    def probe(target):
        import urllib.parse

        url = "http://127.0.0.1:" + str(apps["alpha"]["port"]) + "/?url=" + urllib.parse.quote(target, safe="")
        return machine.succeed("curl --fail --silent --max-time 15 " + shlex.quote(url), timeout=20)

    with subtest("confinement denies other Apps and TCP API"):
        for port in [apps["beta"]["port"], apps["beta"]["port"] + 1, 3004]:
            assert probe("http://127.0.0.1:" + str(port) + "/status").startswith("failed")

    with subtest("fixture credential bytes never enter generated store artifacts"):
        machine.succeed("python3 - <<'PY'\nfrom pathlib import Path\nimport json, subprocess\nsecret = json.loads(Path('/run/fixtures/s3.json').read_text())['identities'][0]['credentials'][0]['secretKey'].encode()\nidentity = next(x for x in Path('/run/fixtures/identity').read_bytes().splitlines() if x.startswith(b'AGE-SECRET-KEY-'))\nunit = subprocess.check_output(['systemctl', 'cat', 'organism.service'])\nenv = subprocess.check_output(['systemctl', 'show', '-p', 'Environment', '--value', 'organism.service']).decode()\nconfig = next(x.split('=', 1)[1] for x in env.split() if x.startswith('ORGANISM_CONFIG='))\nfor content in [unit, Path(config).read_bytes()]:\n    assert secret not in content and identity not in content\nPY")

    def ready():
        machine.wait_until_succeeds("curl --fail --silent --max-time 3 --unix-socket " + socket + " http://localhost/status >/dev/null", timeout=120)

    def managed_network():
        machine.wait_until_succeeds("curl --fail --silent --max-time 3 --unix-socket " + socket + " http://localhost/status | jq -e '.tailscale.pid > 0 and .tailscale.state == \"NeedsLogin\"'", timeout=60)
        network = api("GET", "/status")["tailscale"]
        pid = str(network["pid"])
        # Actual packaged daemon, not a protocol fake or host tailscale unit.
        command = machine.succeed("tr '\\0' '\\n' </proc/" + pid + "/cmdline")
        assert "--tun=userspace-networking" in command, command
        assert "--statedir=/var/lib/organism/tailscale" in command, command
        assert "--socket=/run/organism/organism-" in command, command
        machine.succeed("test $(stat -c %U /var/lib/organism/tailscale) = organism")
        return int(pid)

    with subtest("packaged managed tailscaled and AF_NETLINK work without capabilities"):
        network_pid = managed_network()
        machine.succeed("grep -q '^CapEff:[[:space:]]*0000000000000000' /proc/" + str(network_pid) + "/status")
        machine.fail("systemctl is-active tailscaled.service")
        machine.succeed("test $(systemctl show -p RestartUSec --value organism.service) = 19s")

    with subtest("write sealed Alchemy State through its API"):
        stage = "/state/stacks/lifecycle/stages/test"
        lease = api("POST", stage + "/lease", {"holder": "installed-test"}, expected=201)["token"]
        resource = {"status": "created", "logicalId": "Api", "props": {"key": {"__redacted__": "fixture-state-retained"}}}
        api("PUT", stage + "/resources/Api", resource, headers={"Organism-Stack-Lease": lease})
        api("DELETE", stage + "/lease", expected=204, headers={"Organism-Stack-Lease": lease})
        original = {name: api("GET", "/apps/" + name) for name in apps}

    def retained():
        for name in apps:
            app = api("GET", "/apps/" + name)
            assert app["nodes"][0]["sandboxed"], app
            assert app["artifact"] == original[name]["artifact"], app
            assert app["workers"] == original[name]["workers"], app
            assert app["version"] == original[name]["version"], app
            assert app["storageCredentials"]["state"] == "issued", app
            machine.wait_until_succeeds("curl --fail --silent --max-time 10 http://127.0.0.1:" + str(app["port"]) + "/ | grep -qx 'confined Worker'", timeout=90)
            assert machine.succeed("curl --fail --silent --max-time 10 http://127.0.0.1:" + str(app["port"]) + "/secret") == "present"
        assert api("GET", stage + "/resources/Api") == resource

    with subtest("clean stop finishes real in-flight Node traffic before cgroup cleanup"):
        pids = [original[name]["nodes"][0]["pid"] for name in apps] + [network_pid]
        # The request is accepted before the stop, not merely launched nearby.
        machine.succeed("curl --fail --silent --max-time 15 http://127.0.0.1:" + str(apps["alpha"]["port"]) + "/slow >/run/slow-response &")
        machine.wait_until_succeeds("journalctl -u organism.service --no-pager | grep -q 'installed slow request accepted'", timeout=10)
        started = time.monotonic()
        machine.succeed("systemctl stop organism.service", timeout=195)
        assert time.monotonic() - started < 180
        machine.succeed("grep -qx 'finished in flight' /run/slow-response")
        for pid in pids:
            machine.succeed("test ! -e /proc/" + str(pid))
        machine.succeed("test ! -d " + service_cgroup + " || grep -qx 'populated 0' " + service_cgroup + "/cgroup.events")
        machine.succeed("systemctl start organism.service")
        ready()
        retained()

    with subtest("API drain is bounded even when a client never finishes its body"):
        # A partial Artifact request stays in its body extractor until the 60s
        # API deadline; Node drains begin only after that deadline.
        machine.succeed("python3 - <<'PY' >/run/held-api.log 2>&1 &\nimport socket, time\ns=socket.socket(socket.AF_UNIX); s.connect('/run/organism/organismd.sock'); s.sendall(b'POST /artifacts HTTP/1.1\\r\\nHost: localhost\\r\\nContent-Type: application/json\\r\\nContent-Length: 1000000\\r\\n\\r\\n{'); open('/run/api-held','w').close(); time.sleep(90)\nPY")
        machine.wait_until_succeeds("test -e /run/api-held", timeout=5)
        started = time.monotonic()
        machine.succeed("systemctl stop organism.service", timeout=195)
        elapsed = time.monotonic() - started
        assert 55 <= elapsed < 180, elapsed
        machine.succeed("systemctl start organism.service")
        ready()
        retained()

    with subtest("abrupt parent failure cleans every Node and managed network child then waits for lease"):
        network_pid = managed_network()
        pids = [api("GET", "/apps/" + name)["nodes"][0]["pid"] for name in apps] + [network_pid]
        parent = int(machine.succeed("systemctl show -p MainPID --value organism.service"))
        # Capture the current cgroup before killing only its parent.
        for pid in [parent] + pids:
            membership = machine.succeed("grep '^0::' /proc/" + str(pid) + "/cgroup").strip()[3:]
            assert membership == unit or membership.startswith(unit + "/"), (pid, membership)
        # The public installed command refuses an early duplicate owner. Use
        # separate local paths so it cannot disturb the service's API socket.
        machine.succeed("python3 - <<'PY'\nimport json, subprocess\nenv=subprocess.check_output(['systemctl','show','-p','Environment','--value','organism.service']).decode(); path=next(v.split('=',1)[1] for v in env.split() if v.startswith('ORGANISM_CONFIG=')); c=json.load(open(path)); c['dataDir']='/var/lib/duplicate-organism'; c['api']={'socket':'/run/duplicate-organism.sock'}; c.pop('tailscale'); c.pop('secrets'); c['storageCredentials']={'mode':'shared'}; c['limits']={'mode':'none'}; json.dump(c,open('/run/fixtures/duplicate.json','w'))\nPY")
        duplicate = "set -a; . /run/fixtures/organism.env; unset ORGANISM_SECRETS_IDENTITY; timeout 8 organismctl daemon --config /run/fixtures/duplicate.json >/run/duplicate.log 2>&1"
        machine.fail(duplicate)
        machine.succeed("grep -q 'leased by another organismd' /run/duplicate.log")
        started = time.monotonic()
        machine.succeed("kill -KILL " + str(parent))
        machine.fail(duplicate)
        machine.succeed("grep -q 'leased by another organismd' /run/duplicate.log")
        # tailscaled has no parent-death signal: parent exit alone is not
        # cleanup evidence. systemd must reap the remaining cgroup before
        # scheduling the restart; it need not wait for TimeoutStopSec.
        for pid in [parent] + pids:
            machine.wait_until_succeeds("test ! -e /proc/" + str(pid), timeout=195)
        ready()
        assert time.monotonic() - started >= 19
        machine.succeed("test $(systemctl show -p MainPID --value organism.service) != " + str(parent))
        retained()
        managed_network()

    with subtest("disable preserves the entire Bucket and local state without recreating Apps"):
        enabled_system = machine.succeed("readlink -f /run/current-system").strip()
        machine.succeed("systemctl stop organism.service", timeout=195)
        snapshot = "\n".join([
            "import boto3, hashlib, json",
            "from pathlib import Path",
            "env=dict(line.split('=',1) for line in Path('/run/fixtures/organism.env').read_text().splitlines())",
            "s=boto3.client('s3',endpoint_url='http://127.0.0.1:8333',region_name='us-east-1',aws_access_key_id=env['AWS_ACCESS_KEY_ID'],aws_secret_access_key=env['AWS_SECRET_ACCESS_KEY'])",
            "objects={}",
            "for page in s.get_paginator('list_objects_v2').paginate(Bucket='organism-test'):",
            "    for obj in page.get('Contents',[]):",
            "        k=obj['Key']; objects[k]=hashlib.sha256(s.get_object(Bucket='organism-test',Key=k)['Body'].read()).hexdigest()",
            "assert any(k.startswith('alpha/') for k in objects), objects.keys()",
            "assert any(k.startswith('_organism/') for k in objects), objects.keys()",
            "print(json.dumps(objects,sort_keys=True))",
        ])
        before = machine.succeed("python3 -c " + shlex.quote(snapshot), timeout=60)
        # Numeric owners keep the comparison independent of whether the
        # disabled specialisation still has the account in /etc/passwd.
        local_before = machine.succeed("cd /var/lib/organism && tar --sort=name --numeric-owner -cf - . | sha256sum", timeout=30)
        machine.succeed(enabled_system + "/specialisation/disabled/bin/switch-to-configuration test", timeout=120)
        machine.fail("systemctl is-active organism.service")
        machine.succeed("test -d /var/lib/organism/tailscale && test -f /run/fixtures/identity")
        assert machine.succeed("python3 -c " + shlex.quote(snapshot), timeout=60) == before
        assert machine.succeed("cd /var/lib/organism && tar --sort=name --numeric-owner -cf - . | sha256sum", timeout=30) == local_before
        machine.succeed(enabled_system + "/bin/switch-to-configuration test", timeout=120)
        machine.succeed("systemctl start organism.service")
        ready()
        retained()
        managed_network()
  '';
}
