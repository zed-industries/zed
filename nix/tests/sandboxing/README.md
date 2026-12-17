# Linux sandbox VM tests

These are `pkgs.testers.nixosTest` checks exported by the root flake on Linux.
They require Nix with flakes and a Linux builder with usable `/dev/kvm`
(including access for the Nix build user). No Zed UI is involved.

The existing entrypoint discovers all `sandbox-*` checks:

```sh
cargo xtask sandbox-tests --list
cargo xtask sandbox-tests
cargo xtask sandbox-tests sandbox-linux-behaviour
```

Run individual checks or debug interactively with the NixOS test driver:

```sh
nix build .#checks.x86_64-linux.sandbox-linux-behaviour -L --accept-flake-config
nix build .#checks.x86_64-linux.sandbox-linux-userns-disabled -L --accept-flake-config
nix run .#checks.x86_64-linux.sandbox-linux-behaviour.driverInteractive
```

Replace `x86_64-linux` with `aarch64-linux` on an appropriate builder.
`cargo xtask sandbox-tests --rebuild ...` passes `--rebuild` to Nix to rerun a
previously built check rather than reuse its successful cached result.

For an untracked working tree (Nix's Git flake source omits new files), or a
shallow checkout whose Nix version cannot determine `revCount`, use `path:.`
instead of `.` in the direct Nix commands. Do not commit just to run a check.

## Behaviour tests

`sandbox-linux-behaviour` boots one VM for the entire suite. Nix precompiles
the tests outside QEMU, then `alice` runs `cargo test -p sandbox_linux_test
--features vm-tests --frozen --test behaviour` inside the VM. The feature keeps these tests
out of normal workspace test runs. To run the suite:

```sh
cargo xtask sandbox-tests sandbox-linux-behaviour
```

The modules under `crates/sandbox_linux_test/src/behaviour.rs` follow the
headings in [`REFERENCE.md`](../../../crates/sandbox_linux/REFERENCE.md).
Add a `#[test]` under the relevant heading and put its body inside
`in_sandbox`. There is no list of test names to update. Libtest
runs each test on the host side of a fresh sandbox in the VM. `in_sandbox`
re-executes just that test with `--exact` inside the sandbox. The separate
`sandbox_linux_test` binary handles the supervisor and helper entry points.
The test controls its own policy over an inherited socket on stdin, identified
by `ZED_LINUX_SANDBOX_TEST_CONTROL`. Only use this harness with trusted test
code in the disposable VM.

Tests can run concurrently. Use `ctx.dir_in_home()` and `ctx.dir_in_tmp()`
for fresh directories under `/home/alice` and `/tmp`, respectively. Neither
comes with a grant. In particular, the latter is *not* the sandbox's
always-writable `TMPDIR`. The host removes both after the test exits.

`SandboxTestContext::new` replaces the loader's temporary `/nix/store` read
grant with exactly the listed rules plus the sandbox's built-ins. `baseline()`
is `new([])`. Create fixtures with ordinary Rust operations under explicit
rules. Use `set_rules` to replace the policy or `add_rule` to append a rule.
`update_policy` also returns the supervisor's open-file report.
All `Ask` rules share one handler. Run the operation on a separate thread,
then `wait_for_ask` on the exact permission and path and answer it explicitly.
The test must finish with a live supervisor, no unanswered prompts and a
successful guest exit. Timeouts fail the test.

Tests that need to control a terminal, coordinate several executions, or
observe peers outside the sandbox use `host.rs` in the same Cargo target.
`Session` runs a command with stdout/stdin checkpoints for synchronising
with the host. The socket probes in `client.py` contact peers inside the
VM. `default.nix` maps the example names to local addresses in the
documentation and private ranges and lets `alice` bind ports 53 and 443.
No Internet service is needed. Sandbox setup failures fail the suite.

## Disabled user namespaces

`sandbox-linux-userns-disabled` runs the same Cargo command with `--test
userns_disabled` instead of `--test behaviour` in a second VM with
`user.max_user_namespaces=0`. It requires namespace setup to fail and
verifies that the untrusted command's canary was never written.

## CI

These VM checks exercise `sandbox_linux`, not the existing Bubblewrap backend.
The Bubblewrap backend and its WSL tests remain in place.

The generated `nix_build` GitHub workflow (`run-nix` / `run-bundling` labels)
currently builds only `.#default`; it does **not** execute these VM checks.
Run the commands above explicitly on a KVM-capable builder. The new checks are
also included in `nix flake check` on Linux and in the existing xtask's default
selection; no separate CI/test framework is introduced.
