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
