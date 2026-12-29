{ pkgs, inputs }:
let
  rustBin = inputs.rust-overlay.lib.mkRustBin { } pkgs;
  rustVersion =
    (builtins.fromTOML (builtins.readFile ../../../rust-toolchain.toml)).toolchain.channel;
  toolchain = rustBin.stable.${rustVersion}.minimal;
  craneLib = (inputs.crane.mkLib pkgs).overrideToolchain toolchain;
  vendor = craneLib.vendorCargoDeps { cargoLock = ../../../Cargo.lock; };

  # Keep Cargo's workspace discovery in the VM independent of the editor's
  # other crates. Inherit the project's dependency declarations and versions.
  root = (builtins.fromTOML (builtins.readFile ../../../Cargo.toml)).workspace;
  linuxDeps =
    path:
    let
      linux = (builtins.fromTOML (builtins.readFile path)).target."cfg(target_os = \"linux\")";
    in
    linux.dependencies // linux.dev-dependencies;
  manifest = (pkgs.formats.toml { }).generate "Cargo.toml" {
    profile.test = {
      debug = 0;
      incremental = false;
    };
    workspace = {
      inherit (root) resolver package lints;
      dependencies = builtins.intersectAttrs (
        linuxDeps ../../../crates/sandbox_linux/Cargo.toml
        // linuxDeps ../../../crates/sandbox_linux_test/Cargo.toml
      ) root.dependencies;
      members = [
        "crates/sandbox_linux"
        "crates/sandbox_linux_test"
      ];
    };
  };
  tools = [
    toolchain
    pkgs.stdenv.cc
  ];
  test = "cargo test -p sandbox_linux_test --features vm-tests";
  # Precompile outside QEMU. Cargo prunes the workspace lockfile to the two
  # members offline; the VM can then run the ordinary test command frozen.
  workspace = pkgs.runCommand "sandbox-linux-test-workspace" { nativeBuildInputs = tools; } ''
    mkdir -p "$out/crates" "$out/.cargo"
    cd "$out"
    cp ${manifest} Cargo.toml
    cp ${../../../Cargo.lock} Cargo.lock
    cp -r ${../../../crates/sandbox_linux} crates/sandbox_linux
    cp -r ${../../../crates/sandbox_linux_test} crates/sandbox_linux_test
    chmod u+w Cargo.lock
    export CARGO_HOME="$TMPDIR/cargo"
    # Retain only the registry sources Cargo resolves for this workspace,
    # not the editor's entire vendored dependency closure.
    mkdir vendor
    cargo --config ${vendor}/config.toml metadata --offline --format-version 1 \
      | ${pkgs.jq}/bin/jq -r '.packages[] | select(.source) | .manifest_path' \
      | while read -r manifest; do
        dir=$(dirname "$manifest")
        ln -s "$(realpath "$dir")" "vendor/$(basename "$dir")"
      done
    cat > .cargo/config.toml <<EOF
    [source.crates-io]
    replace-with = "vendored"
    [source.vendored]
    directory = "$out/vendor"
    EOF
    ${test} --no-run --offline
  '';
in
pkgs.writeShellApplication {
  name = "sandbox-linux-behaviour";
  runtimeInputs = tools;
  text = ''
    work=$(mktemp -d)
    trap 'rm -rf "$work"' EXIT
    cp -r --preserve=timestamps ${workspace}/. "$work"
    chmod -R u+w "$work"
    cd "$work"
    ${test} --frozen "$@"
  '';
}
