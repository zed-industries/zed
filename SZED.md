<p align="center">
  <img src="./assets/images/szed_logo.svg" alt="szed (Scientific Zed) logo" width="96" height="96" />
</p>

# szed (Scientific Zed)

**`szed`** is a community-maintained experimental fork of [Zed](https://zed.dev) focused on **scientific computing and academic writing workflows** — built on top of a **generic, upstream-oriented custom-view extension system**.

## Intent & Upstream Goal

> **This fork is not meant to compete with or diverge from Zed.**
>
> `szed` exists for two purposes:
> 1. **Early testing for users**: Give researchers, scientists, and writers a way to try native PDF viewing, LaTeX SyncTeX, Typst live preview, and notebook workflows inside Zed today.
> 2. **Reference implementation for upstream Zed**: Provide a clean, modular, high-quality blueprint for how Zed's extension system can support GPUI-native custom views, declarative chrome, sidecar workers, and inter-extension messaging — with the explicit goal that **Zed's core team can adopt, refine, or take over these ideas upstream**.

To make upstreaming and tracking `zed/main` as painless as possible, the core changes are intentionally isolated into new workspace crates with minimal hooks into core Zed (zero edits to `crates/workspace` or `crates/editor`, and 2 lines in `crates/zed/src/main.rs`).

## Architecture Overview

### Generic Extension System
- **`crates/extension_sidecar`** — Reusable JSON-RPC 2.0 sidecar process host, declarative GPUI chrome protocol (`UiNode`), tiled viewport canvas + interactive overlay protocol (`HighlightRect`, `TextBox`, `LinkTarget`), and shared-memory tile buffer transport (`ShmTileWriter`).
- **`crates/extension` & `crates/extension_host` & `crates/extension_api`** — Adds `[custom_views.*]`, `[commands.*]`, and `[sidecars.*]` to `extension.toml`, `ExtensionCustomViewProxy`, `ManifestOnlyExtension`, and backwards-compatible WIT `since_v0.8.0` guest/host bindings.
- **`crates/extension_views`** — GPUI-native `ExtensionViewItem` (`workspace::Item` + `ProjectItem`), `ExtensionViewRegistry`, `ExtensionMessageBus`, declarative chrome renderer, tiled `RenderImage` canvas + hit-tested overlays, file-watch reload, and editor/LSP bridge.

### Reference Science Extensions (Built on the Generic API)
- **`extensions/pdf-viewer` + `crates/zed_pdf_sidecar`** — Native GPUI PDF viewer (`*.pdf`) with swappable `PdfBackend` trait (Poppler backend included), zoom/fit-width, live reload preserving scroll, text search, and `pdf.scroll_to` / `pdf.highlight` / `pdf.clicked` messaging.
- **`extensions/latex-sync` + `crates/zed_latex_sync_sidecar`** — Bidirectional LaTeX SyncTeX forward & inverse search (`synctex` CLI + `texlab` LSP fallback) wired to `pdf-viewer` via the extension message bus.
- **`extensions/typst-sync` + `crates/zed_typst_sync_sidecar`** — Live `typst-preview://` custom view (`typst compile` + `tinymist` LSP bidirectional cursor/click sync) with error-preserving recompilation on save.

## Quick Start

```bash
# Build szed and the three reference science sidecars
cargo build --locked \
  -p zed -p zed_pdf_sidecar -p zed_latex_sync_sidecar -p zed_typst_sync_sidecar \
  --bin zed --bin zed-pdf-sidecar --bin zed-latex-sync-sidecar --bin zed-typst-sync-sidecar

# Link the reference extensions into Zed's local extensions directory (Linux)
EXT_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/zed/extensions/installed"
mkdir -p "$EXT_DIR"
ln -sfn "$PWD/extensions/pdf-viewer" "$EXT_DIR/pdf-viewer"
ln -sfn "$PWD/extensions/latex-sync" "$EXT_DIR/latex-sync"
ln -sfn "$PWD/extensions/typst-sync" "$EXT_DIR/typst-sync"

# Run unit tests for the extension system, science sidecars, and REPL/notebooks
cargo test -p extension_sidecar -p zed_pdf_sidecar -p zed_latex_sync_sidecar -p zed_typst_sync_sidecar -p extension -p extension_host -p extension_views -p repl --lib
```

## Runtime Dependencies

Install the external tools required by the science extensions you plan to use:
- **PDF viewer**: `poppler-utils` (`pdftoppm`, `pdfinfo`, `pdftotext`)
- **LaTeX SyncTeX**: `synctex` (from TeX Live) and optionally `texlab`
- **Typst live preview**: `typst` and optionally `tinymist`

## Experimental Jupyter Notebook Editor

In release builds, set `LOCAL_NOTEBOOK_DEV=1` to enable the experimental Jupyter notebook editor:

```bash
LOCAL_NOTEBOOK_DEV=1 ./bin/szed
```
