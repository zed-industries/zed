{ pkgs, inputs }:
let
  behaviourTests = import ./behaviour.nix {
    inherit pkgs inputs;
  };

  mkTest =
    {
      name,
      userNamespaces ? true,
      target,
    }:
    pkgs.testers.nixosTest {
      inherit name;

      nodes.machine = {
        boot.consoleLogLevel = pkgs.lib.mkForce 3;
        services.journald.settings.Journal.MaxLevelConsole = pkgs.lib.mkForce "notice";
        boot.kernel.sysctl."user.max_user_namespaces" = if userNamespaces then 1024 else 0;
        # Local stand-ins for the reference's public and private destinations.
        boot.kernel.sysctl."net.ipv4.ip_unprivileged_port_start" = 0;
        networking.hosts = {
          "192.0.2.1" = [
            "example.com"
            "docs.example.com"
            "admin.example.com"
            "api.example.com"
            "v2.api.example.com"
          ];
          "10.91.0.1" = [ "private.test" ];
        };
        users.users.alice = {
          isNormalUser = true;
          uid = 1000;
        };
        environment.systemPackages = [
          behaviourTests
          pkgs.python3
        ];
        virtualisation = {
          memorySize = 2048;
          cores = 2;
        };
      };

      testScript = ''
        machine.start()
        machine.wait_for_unit("multi-user.target")
        machine.succeed("ip addr add 192.0.2.1/32 dev lo", "ip addr add 10.91.0.1/32 dev lo")
        print(machine.succeed(
            "su -l alice -c 'timeout 180 sandbox-linux-behaviour --test ${target}' 2>&1",
            timeout=200,
        ))
      '';
    };
in
{
  sandbox-linux-behaviour = mkTest {
    name = "sandbox-linux-behaviour";
    target = "behaviour";
  };
  sandbox-linux-userns-disabled = mkTest {
    name = "sandbox-linux-userns-disabled";
    userNamespaces = false;
    target = "userns_disabled";
  };
}
