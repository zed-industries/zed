# Zee development

Zee is a Zed fork. See Zed's [macOS build guide](../../docs/src/development/macos.md) for the general prerequisites. These notes cover what differs for Zee and were carried over from the earlier iee project.

## Build and run on macOS

With rustup, CMake, and the Xcode Command Line Tools installed, run from the repository root:

```sh
env -u DOCS_RS CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_DEV_BUILD_OVERRIDE_DEBUG=0 \
cargo build --locked -p zed --bin zed --features gpui_platform/runtime_shaders
./target/debug/zed --user-data-dir target/zee-profile spec/examples/programming-project
```

- `runtime_shaders` avoids the Metal compiler, which only full Xcode provides.
- Leave `DOCS_RS` unset. A docs build embeds placeholder shaders and cannot open a window.
- Leave incremental compilation on, and use the same flags every time. Changing them rebuilds dependencies.
- The separate profile leaves an installed Zed's settings alone.

## Test the workbench code

`file_finder` reaches the Metal renderer through its test dependency on `remote_server`. Include that crate so that the shader feature applies:

```sh
CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_DEV_BUILD_OVERRIDE_DEBUG=0 \
cargo test --locked -p workspace -p project -p project_panel -p file_finder -p remote_server \
  --features gpui_platform/runtime_shaders --lib --test integration
```

## KiCad

Previews and ERC/DRC use the standard KiCad install, or `kicad-cli` on `PATH`. The component editing trial needs [KiCad 11 RC1](https://www.kicad.org/blog/2026/12/KiCad-Version-11.0.0-Release-Candidate-1-Available/) and a pinned Python client. With [uv](https://docs.astral.sh/uv/) installed, run from the repository root:

```sh
sdk=9d7f3c080fea7ad1b7318e1e60bc48eb556b2289
proto=ab1bf916920fa34978be43b5ad74491b162e3d9e
tools="$PWD/target/kicad11"
mkdir -p "$tools/sdk/kicad/cmake"
curl -fsSL "https://gitlab.com/kicad/code/kicad-python/-/archive/$sdk/kicad-python-$sdk.tar.gz" -o "$tools/sdk.tar.gz"
tar -xzf "$tools/sdk.tar.gz" -C "$tools/sdk" --strip-components=1
curl -fsSL "https://gitlab.com/api/v4/projects/kicad%2Fcode%2Fkicad/repository/archive.tar.gz?sha=$proto&path=api%2Fproto" -o "$tools/proto.tar.gz"
tar -xzf "$tools/proto.tar.gz" -C "$tools/sdk/kicad" --strip-components=1
curl -fsSL "https://gitlab.com/kicad/code/kicad/-/raw/$proto/cmake/KiCadVersion.cmake" -o "$tools/sdk/kicad/cmake/KiCadVersion.cmake"
uv venv "$tools/venv"
uv pip install --python "$tools/venv/bin/python" "$tools/sdk"
```

Start Zee with both paths set. They must be absolute:

```sh
export IEE_KICAD_CLI="/absolute/path/to/KiCad 11/KiCad.app/Contents/MacOS/kicad-cli"
export IEE_KICAD_PYTHON="$PWD/target/kicad11/venv/bin/python"
./target/debug/zed --user-data-dir target/zee-profile /absolute/path/to/project-copy
```

KiCad 11 can upgrade the file format when it saves. Edit a copy of the project, and close it in KiCad first. Moving a footprint does not reroute its traces. Hierarchical schematics can be previewed and checked but not edited.

To test the editing client, set `STICKHUB` to the `demos/stickhub` folder from the KiCad 11 disk image:

```sh
cd crates/workspace/src/kicad_document
STICKHUB="/absolute/path/to/demos/stickhub" "$IEE_KICAD_PYTHON" -m unittest test_ipc
```

## Drive the interface from a script

[`drive-macos-ui.swift`](../../script/drive-macos-ui.swift) lists Zed windows and sends clicks, keys, and text to one of them. Your terminal needs Accessibility permission.

```sh
swift script/drive-macos-ui.swift windows
swift script/drive-macos-ui.swift raise PID click X Y text "hello"
```
