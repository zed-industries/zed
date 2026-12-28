# Version 1 plan: view and edit electronics through Kelvin

## Context
Zee is a Zed fork that puts engineering tools in one native interface. The electrical workbench currently uses KiCad's command line tools and a Python bridge (carried over from iee): previews, checks and limited editing. Version 1 replaces that with **Kelvin**, a Rust engine with an MCP interface, running as a separate process while zee draws the whole interface.

Decisions:
- Zee never shows Kelvin's own interface. Its functions map 1:1 to controls in zee's style, with zee's own icons.
- v1 is view and edit. **No interactive routing.**
- Patch Kelvin so a person can save unfinished work.
- Push to the remote only once a small working version exists (end of milestone 3).

Tests on Kelvin 0.2.7 (small demo board, headless): open 30–50 ms, list 464 items 3 ms, click-select about 3 ms, move/undo/redo under 5 ms. Saves are minimal diffs that KiCad 10 opens. Large boards are untested.

## Design
- **One Kelvin process per open project**, shared by board view, schematic view and agents. Kelvin locks a project to one process, so agents must go through zee.
- **Controls come from Kelvin's 722 typed commands**, arranged by a hand-written layout file. Commands not yet in the layout are reported as coverage gaps.
- **Zee draws from Kelvin's item data**, not from its PNG renderer. PNGs are used only as references in tests.
- **The canvas is a Metal view, on macOS only.** GPUI's own drawing calls rebuild every shape on every frame, which took 228 ms for a common board (KiCad's `video` demo) at 3440×1440. With the shapes kept on the graphics card, the same frame took 8 ms. Other platforms need their own renderer, after v1.
- **The canvas uses KiCad's layer colours.** Controls and panels use the zee theme.
- **Generic parts stay separate from Kelvin-specific parts**, so that SolidCraft uses the same frame (requirements ENG-01 to ENG-09).

### New crates
| Crate | Contents |
|---|---|
| `crates/engineering_engine` | Process lifecycle, command catalogue, session state (revision, history, unsaved), engine adapter trait, Kelvin adapter, fake engine for tests |
| `crates/electrical_workbench` | Board and schematic items, canvas, toolbar, layers, inspector, problems list, `init(cx)` |

### Changes to existing code
- `crates/workspace/src/workspace.rs` (`load_workbench_path`, close handling, item registration) and `pane.rs` (existing-item match, dirty names, save/close, open menu): replace direct `KiCadDocument` references with a registration hook, modelled on `register_project_item` / `ProjectItemRegistry`.
- `crates/zed/src/main.rs`, `zed.rs`, root `Cargo.toml`: register the crates, following `crates/image_viewer`.
- Delete `crates/workspace/src/kicad_document.rs` and `kicad_document/` once milestone 3 covers their use.

### Reuse
- `context_server::client::Client::stdio` to start and talk to Kelvin
- `context_server::listener::McpServer` to expose the live session to agents
- `ContextServerDescriptorRegistry` (`crates/project/src/context_server_store/registry.rs`) so zee's agents find that session; external agents already receive configured servers via `agent_servers/src/acp.rs`
- `Project::reserve_local_edit` to stop a text buffer and a canvas editing one file
- `NativeView` in GPUI to host the canvas in a window
- `WorkbenchKind`, workbench tabs and split behaviour already on the branch

## Kelvin patch
Kept as patch files in `tooling/kelvin/`, applied to a pinned v0.2.7 checkout. A script builds it in its own folder outside zee's `target`, once per Kelvin version, so normal zee builds never compile it.

1. **Save for a person.** `full_save` in `crates/cli/src/surface.rs` refuses to save when there are new rule errors. Add a separate `save_unfinished` command, available only when Kelvin starts with a flag that zee passes. It keeps `session.admit`, then calls `engine.save()`. That function already refuses to write if files changed on disk, the engine is damaged, or a draft is in progress. It returns the skipped problems so zee can show them.
2. **Recovery copies.** Kelvin's autosave (`Session::keep_copy`) is called only from its default tool set, not the full one zee uses. Call it after full-set edits too, and expose recovery on open.
3. **Agents stay strict.** Zee never lists or forwards `save_unfinished` to agents.
4. Tests beside the existing save tests: unfinished save works, external change still refused, command absent without the flag, recovery after a kill.

Offering the patch upstream is public, so it waits for the project owner's go-ahead.

## Milestones
**0. Record the plan.** Save this as `spec/docs/v1-plan.md`; update `requirements.xml`: Kelvin is the electrical engine, KiCad is a test reference only, v1 scope.

**1. Foundation.** One build script with fixed flags (incremental on, `gpui_platform/runtime_shaders`, one target folder). Measure the full build and a one-line edit. Build the patched Kelvin. Add both crates and the workspace hook.
*Done when:* zee launches, opens the demo project through Kelvin, and killing Kelvin shows an error with a working restart rather than crashing zee.

**2. View.** Board and schematic canvases: pan, zoom, layers, selection, inspector. Cache geometry by revision and draw only what is visible. Test a large board early in this milestone, before finishing details.
*Done when:* the demo matches Kelvin's reference images on review, and panning a large board feels smooth. *Reviewed by the user on the 6 MB `video` board: opening is fast and needs no more work beyond a loading screen.*

**3. Edit.** Create a new design, and open it ready to edit. Move, rotate, delete, change values, undo, redo, save, save unfinished, recovery, external-change warning. Remove the old KiCad/Python code.
*Done when:* a new design can be created, edited and saved, saved files open in KiCad with only the intended changes, and edits survive a killed engine up to the last recovery copy. **Small working version: ask, then push.**

**3b. Second engine.** Move the parts that every engine shares into `engineering_workbench`, and add a small Mechanical CAD workbench on SolidCraft: sketch a rectangle, extrude it, change it from the history, and play the history (the first part of FLOW-06). It comes before milestone 4 to prove the shared frame with a second tool.
*Done when:* that part can be built, changed, played and saved in zee, and Electrical CAD still works as before.

**4. Author.** Place symbols and footprints from the libraries that the project already uses, draw wires, labels, command search, ERC and DRC with click-to-find.
*Done when:* a small schematic can be drawn from scratch, passes ERC, and its parts reach the board.

Built so far: placing symbols, power symbols and footprints from a searchable list, wires, net labels, no-connection marks, choosing a footprint, a rectangular board outline, updating the board from the schematic, and a list of ERC or DRC problems that shows where each one is. Zee's command palette searches the commands that have a control. Still missing: a search over all of Kelvin's other commands, with a form for their arguments, and the further units of a symbol that has several.

**5. Agent (parked).** *Parked by the user: it is not the current priority. The text below stands for when it resumes.* Agents use the same live session through zee; their edits appear immediately, are marked as theirs in history, and can be undone.
*Done when:* an agent changes an open design while the user watches, and one undo reverses it. **v1 complete.**

After v1: adding KiCad libraries and importing parts from catalogues (Kelvin has commands for both), routing, 3D, library editors, Gerbers, simulation, and the rest of SolidCraft. v1 is macOS only.

## Risks
- **Drawing accuracy and speed** (text, pad shapes, filled copper) is the largest piece of work. If the large-board test fails, stop and revisit the canvas approach before continuing milestone 2.
- **Kelvin changes quickly.** Stay on 0.2.7; rerun the probe tests before any upgrade.
- **Building Kelvin on this Mac** is untested. Milestones 1 and 2 can use the official release if the patched build is delayed.
- **Distribution:** Kelvin is GPL-3.0-or-later, so publishing a patched binary means publishing its source and patch too.

## Verification
- **Each milestone:** Rust tests for changed crates, `./script/clippy -p <crate>`, `cargo fmt --check`, and the existing 1,157 workspace/project/panel/finder tests.
- **Engine:** port the Python probe checks to Rust integration tests against the pinned Kelvin, on temporary copies of demo projects. Fake-engine tests run without Kelvin.
- **Files:** after each save test, run `kicad-cli` ERC/DRC and compare the file diff with the intended edit.
- **Interface:** launch the real app and drive it with `script/drive-macos-ui.swift`, checking screenshots against Kelvin's images.
- **Build:** record full and incremental times in `spec/docs/development.md`.
