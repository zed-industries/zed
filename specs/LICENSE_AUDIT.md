# Barq License Audit & Distribution Boundary

**Date:** 2026-12-13  
**Branch:** `barq-main`  
**Selected Distribution Path:** **Path A — Open-Source GPL-3.0-or-later Native IDE (Zed Fork)**

---

## 1. Component License Verification

| Component | Version / Ref | Verified License | Evidence Source | Integration Boundary in Barq |
| --- | --- | --- | --- | --- |
| `zed-industries/zed` (fork base) | `1.34.0` (`barq-main`) | `GPL-3.0-or-later` core; `Apache-2.0` UI/GPUI crates | `Cargo.toml`, `crates/zed/Cargo.toml`, `script/licenses/zed-licenses.toml` | Core IDE shell, minimal touchpoints only (`README.md`, `Cargo.toml`, `crates/cli/Cargo.toml`, `crates/zed/Cargo.toml`, later `crates/agent`, `crates/multi_buffer`). |
| `crates/barq_*` (new Barq crates) | `0.1.0` | `MIT` | `crates/barq_*/Cargo.toml` | One-way compatible with `GPL-3.0-or-later`; listed in `script/licenses/zed-licenses.toml` allowlist. |
| `CodeWithJuber/hikmah-stack` (`hikmah-kernel`) | Tag `v3.2.0` (`318a4a145152c75630572fae4ab3cd1d02748cc5`) | `MIT` | `runtime/hikmah-kernel/Cargo.toml` | Direct Rust crate dependency in `crates/barq_memory` (`default-features = false`). |
| `CodeWithJuber/forgekit` (`forge`) | `v2.7.0` (CLI + MCP) | `MIT` | `package.json`, GitHub repo | Out-of-process CLI (`forge verify`, `forge handoff`) and MCP stdio server (`forge cortex-mcp`). |
| `CodeWithJuber/wisdomlens` | `v1.2.1` | `MIT` | GitHub repo / skill pack | Loaded as portable instruction/skill assets and Builder Protocol prompts. |
| `CodeWithJuber/mizan` (`pymizan`) | `main` (`v3.3.0`, commit `8f29611`) | `Apache-2.0` | `mizan/LICENSE`, `mizan/pyproject.toml`, `mizan/README.md` | **Verified Apache-2.0** (earlier `AGPL-3.0` discrepancy in older notes is absent in current `main`). Still isolated strictly **out-of-process** behind `crates/barq_bridge` stdio subprocess boundary to avoid Python/FastAPI coupling in Rust builds and preserve clean licensing isolation. |
| `CodeWithJuber/connector-hub` | `main` (`connector-hub`) | Rust workspace | `connector-hub mcp` binary | Out-of-process MCP stdio subprocess (`connector-hub mcp`) supervised by `crates/barq_bridge`. |

---

## 2. Hard Compliance Rules

1. **Zero AGPL Dependencies in Rust Workspace:** `script/licenses/zed-licenses.toml` explicitly prohibits AGPL crates. Do not add any AGPL-licensed Rust dependency to `Cargo.toml`.
2. **Process Isolation for External Services:** `mizan` (Python FastAPI/Uvicorn), `forgekit` (Node.js 22+ CLI/MCP), and `connector-hub` remain subprocesses communicating over JSON-RPC 2.0 (ACP/MCP stdio).
3. **CI Gate:** Every PR must pass `script/check-licenses` (and `cargo test` on modified `barq_*` crates).

