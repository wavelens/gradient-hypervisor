{ pkgs, mkWorkerImage }:
let
  probe = pkgs.writeText "probe.nix" ''
    derivation {
      name = "probe";
      system = builtins.currentSystem;
      builder = "/bin/bash";
      args = [ "-c" "/bin/id -u > $out; for file in /run/secrets/gradient/peers /var/lib/gradient-worker/state; do if [ -r $file ]; then echo $file >> $out; fi; done" ];
    }
  '';

  worker = pkgs.writeShellScriptBin "gradient-worker" ''
    touch /var/lib/gradient-worker/state
    export NIX_REMOTE=daemon
    cat "$(nix-build --no-out-link ${probe})"
  '';

  image = mkWorkerImage {
    inherit pkgs;
    gradient = worker // { version = "test"; };
    gradient-nix = pkgs.nix;
  };
in
pkgs.testers.runNixOSTest {
  name = "gradient-worker-image";
  nodes.machine = {
    virtualisation.podman.enable = true;
    virtualisation.diskSize = 4096;
    virtualisation.memorySize = 2048;
  };

  testScript = ''
    machine.succeed("install -Dm400 /dev/null /srv/token/peers && install -dm777 /srv/state")
    machine.succeed("echo token > /srv/token/peers")
    machine.succeed("podman load -i ${image}")
    run = (
        "timeout 120 podman run --rm --network none -v /srv/token:/run/secrets/gradient:ro"
        " -v /srv/state:/var/lib/gradient-worker {} gradient-worker:test 2>&1"
    )

    with subtest("builds without a sandbox run as a build user that cannot read worker files"):
        output = machine.succeed(run.format("-e 'NIX_CONFIG=sandbox-fallback = true'"))
        lines = output.strip().splitlines()
        assert 30001 <= int(lines[-1]) <= 30128, output

    with subtest("builds fail without a sandbox by default"):
        output = machine.fail(run.format(""))
        assert "sandbox" in output, output

    with subtest("the container ends together with its Nix daemon"):
        machine.succeed(
            "podman run -d --name stuck --network none -v /srv/state:/var/lib/gradient-worker"
            " -v ${pkgs.writeShellScript "sleeping-worker" "exec sleep infinity"}:/bin/gradient-worker:ro gradient-worker:test"
        )
        machine.wait_until_succeeds("podman exec stuck test -S /nix/var/nix/daemon-socket/socket", timeout=60)
        machine.succeed("pkill -KILL -o nix-daemon")
        machine.wait_until_fails("podman inspect stuck --format '{{.State.Status}}' | grep running", timeout=30)
  '';
}
