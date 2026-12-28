# Zee development

Zee is a Zed fork. See Zed's [macOS build guide](../../docs/src/development/macos.md) for the general prerequisites. These notes cover what differs for Zee and were carried over from the earlier iee project.

## Build and run on macOS

With rustup, CMake, and the Xcode Command Line Tools installed, run from the repository root:

```sh
script/zee run spec/examples/programming-project
```

This builds Zee, builds the pinned Kelvin and downloads the pinned SolidCraft if they are missing, and starts Zee with its own profile in `target/zee-profile`, so an installed Zed keeps its settings. `script/zee build` only builds.

Always build through this script. Cargo rebuilds the dependencies whenever build settings change, and the script keeps them fixed:

- `runtime_shaders` avoids the Metal compiler, which only full Xcode provides.
- `DOCS_RS` stays unset. A docs build embeds placeholder shaders and cannot open a window.
- Incremental compilation stays on, and debug information stays off.

Measured on an M1 with 16 GB of memory:

| Build | Time |
|---|---|
| Full build of Zee | about 8 minutes |
| Zee after an edit to `workspace`, plus two new crates | 107 to 185 seconds |

`target` grows past 50 GB with tests included.

## Test the workbench code

```sh
script/zee test -p engineering_engine -p engineering_workbench -p electrical_workbench -p mechanical_workbench
script/zee test -p workspace -p project -p project_panel -p file_finder --lib --test integration
```

The first command includes tests that run the real Kelvin and the real SolidCraft. Without `ZEE_KELVIN` and `ZEE_SOLIDCRAFT`, which the script sets, those tests are skipped.

## Add a workbench

`engineering_workbench` has everything around a canvas and names no engine. A new tool needs an `EngineAdapter` in `engineering_engine`, a crate with a `WorkbenchCanvas`, and a `WorkbenchKind` in `workspace`. `mechanical_workbench` is the smallest example.

## Kelvin

Electrical CAD runs [Kelvin](https://github.com/hridaya423/kelvin) as a separate process. `tooling/kelvin/build` checks out a pinned release in `~/Library/Caches/zee-tooling`, applies the patches in `tooling/kelvin/patches`, and builds it there. It does nothing when the result is current. To use another build, set `ZEE_KELVIN` to its path.

The patch adds `kelvin mcp --full-tools --host`, which gives Zee what a person needs and an agent must not have: saving unfinished work, recovery copies, the shapes to draw, and the shapes of an item before it is placed. To change it, edit the checkout, then write the patch again from there:

```sh
git add --all && git diff --cached --binary > /path/to/zee/tooling/kelvin/patches/0001-host-mode.patch
```

Kelvin rewrites the KiCad library tables that it reads. Zee therefore copies the tables of KiCad 10 to `engines/kelvin-settings` in its data folder whenever Kelvin starts, and points Kelvin there with `KICAD_CONFIG_HOME`. KiCad's own settings are never changed.

Some of Kelvin's own `replay`, `mcp`, and `sim_worker` tests fail in this checkout with and without the patch.

## SolidCraft

Mechanical CAD runs the official release of [SolidCraft](https://github.com/tangency-labs/solidcraft) without a patch. `tooling/solidcraft/fetch` downloads the pinned version and checks its hash. To use another one, set `ZEE_SOLIDCRAFT` to its path. Without its own window SolidCraft keeps no recovery copies, so unsaved work is lost when its process ends unexpectedly.

## Drive the interface from a script

[`drive-macos-ui.swift`](../../script/drive-macos-ui.swift) lists Zed windows and sends clicks, keys, and text to one of them. Your terminal needs Accessibility permission.

```sh
swift script/drive-macos-ui.swift windows
swift script/drive-macos-ui.swift raise PID click X Y text "hello"
```
