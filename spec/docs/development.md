# Zee development

Zee is a Zed fork. See Zed's [macOS build guide](../../docs/src/development/macos.md) for the general prerequisites. These notes cover what differs for Zee and were carried over from the earlier iee project.

## Build and run on macOS

With rustup, CMake, and the Xcode Command Line Tools installed, run from the repository root:

```sh
script/zee run spec/examples/programming-project
```

This builds Zee, builds the pinned Kelvin engine if it is missing, and starts Zee with its own profile in `target/zee-profile`, so an installed Zed keeps its settings. `script/zee build` only builds.

Always build through this script. Cargo rebuilds the dependencies whenever build settings change, and the script keeps them fixed:

- `runtime_shaders` avoids the Metal compiler, which only full Xcode provides.
- `DOCS_RS` stays unset. A docs build embeds placeholder shaders and cannot open a window.
- Incremental compilation stays on, and debug information stays off.

Measured on an M1 with 16 GB of memory:

| Build | Time |
|---|---|
| Full build of Zee | about 8 minutes |
| Zee after an edit to `workspace`, plus two new crates | 107 seconds |

`target` grows past 50 GB with tests included.

## Test the workbench code

```sh
script/zee test -p engineering_engine -p electrical_workbench
script/zee test -p workspace -p project -p project_panel -p file_finder --lib --test integration
```

The first command includes tests that run the real Kelvin. Without `ZEE_KELVIN`, which the script sets, those tests are skipped.

## Kelvin

Electrical CAD runs [Kelvin](https://github.com/hridaya423/kelvin) as a separate process. `tooling/kelvin/build` checks out a pinned release in `~/Library/Caches/zee-tooling`, applies the patches in `tooling/kelvin/patches`, and builds it there. It does nothing when the result is current. To use another build, set `ZEE_KELVIN` to its path.

The patch adds `kelvin mcp --full-tools --host`, which gives Zee what a person needs and an agent must not have: saving unfinished work, recovery copies, and the shapes to draw. To change it, edit the checkout, then write the patch again from there:

```sh
git add --all && git diff --cached --binary > /path/to/zee/tooling/kelvin/patches/0001-host-mode.patch
```

Some of Kelvin's own `replay`, `mcp`, and `sim_worker` tests fail in this checkout with and without the patch.

The earlier KiCad code in `crates/workspace/src/kicad_document` is no longer used by the app. It is removed once Kelvin covers editing.

## Drive the interface from a script

[`drive-macos-ui.swift`](../../script/drive-macos-ui.swift) lists Zed windows and sends clicks, keys, and text to one of them. Your terminal needs Accessibility permission.

```sh
swift script/drive-macos-ui.swift windows
swift script/drive-macos-ui.swift raise PID click X Y text "hello"
```
