# Zee development

Zee is a Zed fork. See Zed's [macOS build guide](../../docs/src/development/macos.md) for the general prerequisites. These notes cover what differs for Zee and were carried over from the earlier iee project.

## Build and run on macOS

With rustup, CMake, and the Xcode Command Line Tools installed, run from the repository root:

```sh
script/zee run spec/examples/programming-project
```

This builds Zee, builds the pinned Kelvin and the circuit simulator and downloads the pinned SolidCraft if they are missing, and starts Zee with its own profile in `target/zee-profile`, so an installed Zed keeps its settings. `script/zee build` only builds.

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
script/zee test -p engineering_engine -p engineering_workbench -p electrical_workbench -p mechanical_workbench -p circuit_workbench -p mechanism_workbench
script/zee test -p workspace -p project -p project_panel -p file_finder --lib --test integration
```

The first command includes tests that run the real engines. Without `ZEE_KELVIN`, `ZEE_SOLIDCRAFT`, `ZEE_CIRCUITJS`, and `ZEE_MECHANISM`, which the script sets, those tests are skipped.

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

## Circuit simulator

Electronics Simulation runs `zee-circuit`, a small program in `tooling/circuitjs` around a pinned revision of [circuitjs-rs](https://github.com/xVanTuring/circuitjs-rs), the Rust port of Falstad's simulator. `tooling/circuitjs/build` tests it and builds it in `~/Library/Caches/zee-tooling`, and does nothing when the result is current. To use another build, set `ZEE_CIRCUITJS` to its path.

The program reads one JSON-RPC request per line. Unlike the other engines it has no scene to load: the canvas asks for a `frame`, which sends the mouse input since the last one, lets the circuit run for the time that passed, and returns what to draw. A hidden tab asks for no frames, so its circuit waits. Circuits are saved as `.circuit` files in the text format of CircuitJS1.

Unsaved work is copied to `circuit_recovery` in Zee's data folder while it changes, and offered again after a crash.

A rectifier with a 1 kHz source, 1 kΩ, and 1 µF gave the same highest, lowest, and average voltage as ngspice within 0.04% at a time step of 1 µs, and within 0.3% at 5 µs.

**Apply to Schematic** never changes the circuit or an existing KiCad file. `schematic.rs` plans the symbols, wires, and names from the simulator's `netlist` reply, and `apply.rs` lets Kelvin draw that plan in a temporary folder. It compares the netlist that Kelvin exports with the plan, and copies the project to its place only when the same pins are connected. The pin positions of the KiCad symbols are written down in `schematic.rs`, so a new symbol needs its pins there, including supply pins that the simulated part does not have.

On 2026-12-28, 296 of Falstad's 330 example circuits became a schematic that way and opened in KiCad 10. The other 34 have no part with a matching symbol.

## Mechanism simulator

Mechanism Simulation runs `zee-mechanism`, a program in `tooling/mechanism` around [Rapier](https://rapier.rs/). `tooling/mechanism/build` tests it and builds it like the circuit simulator, and `ZEE_MECHANISM` names another build. It answers the same kind of requests, but the canvas keeps the view itself and sends positions in millimetres with y up. Mechanisms are saved as `.mechanism` files, which are JSON. Unsaved work is copied to `mechanism_recovery` in Zee's data folder.

`solver.rs` places the links exactly for the paths, the limits of the motor, and moves by hand. Rapier does the motion with forces, in 16,000 steps per second with one solver round each. More rounds with fewer steps were less accurate, and springs gained energy.

What the two simulators share on the side of Zee is in `engineering_workbench`: `live.rs` asks for frames and shows values and sliders, `scope.rs` draws the plots, and `apply.rs` is the card that turns a design into one for another workbench.

`hinge.rs` measures the angle of a joint and its limits: from a level line on the ground, and otherwise from the first link to the second. The solver, the simulation, and the drawing all use that angle.

**Apply to 3D** never changes the mechanism. `solid.rs` plans a plate for each link, as thick as the link says, and puts the links in layers, so that no link hits another link or pin in any position of the turn. `apply.rs` lets SolidCraft build that plan in a temporary folder and copies the file to its place when the joints fit together. A test turns the motor joint of such a file and compares every joint with the 2D positions.

## Drive the interface from a script

[`drive-macos-ui.swift`](../../script/drive-macos-ui.swift) lists Zed windows and sends clicks, keys, and text to one of them. Your terminal needs Accessibility permission.

```sh
swift script/drive-macos-ui.swift windows
swift script/drive-macos-ui.swift raise PID click X Y text "hello"
```
