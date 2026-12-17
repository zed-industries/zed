> [!IMPORTANT]
> Remove this line to confirm you've reviewed this PR before submitting.

# Zed NoAI

Zed NoAI is an independent fork of [Zed](https://github.com/zed-industries/zed) for developers who want a fast code editor without built-in AI. The goal is to keep language-server completion, diagnostics, Git, debugging, extensions and the integrated terminal.

**AI removal is in progress.** The Agent panel, AI settings and Git generation controls have been removed. Some AI dependencies still compile. See the [removal roadmap](REMOVING-AI.md) for what remains and how changes are tested.

Terminal-driven file tree navigation and opening files from the shell in a graphical view are planned.

## Build from source

Follow the platform guide for [Windows](docs/src/development/windows.md), [Linux](docs/src/development/linux.md) or [macOS](docs/src/development/macos.md) to install the prerequisites. Use this checkout when the guide refers to cloning Zed.

From the repository root, build the release binary with Cargo.

```sh
cargo build --locked --release -p zed --bin zed
```

Run `target\release\zed.exe` on Windows or `./target/release/zed` on Linux and macOS. The executable still uses the upstream name.

## Local checks

```sh
cargo check --locked -p zed --bin zed
cargo test --locked -p zed --bin zed
```

## Attribution and licensing

This fork is based on Zed by Zed Industries, Inc. and its contributors. It is independently maintained and is not affiliated with or endorsed by Zed Industries.

Modifications as of December 17, 2026 include removing AI entry points and upstream CI and deployment automation.

The editor is licensed under [GPL-3.0-or-later](LICENSE-GPL), with [Apache-2.0](LICENSE-APACHE) components where marked. Third-party assets and dependencies retain their respective licenses. See the [license reporting configuration](script/licenses/zed-licenses.toml).
