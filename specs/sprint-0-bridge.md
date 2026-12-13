# Sprint 0: Fork, License Lock, and Headless Bridge

**Status:** Implemented (Core Crates Verified)  
**Crates:** `crates/barq_memory`, `crates/barq_bridge`  
**Core Touchpoints (Strict Minimum):** `Cargo.toml`, `crates/cli/Cargo.toml`, `crates/zed/Cargo.toml`  
**Prerequisites:** None (Sequential Foundation)

---

## 1. Objective

Establish the Barq fork baseline, lock licensing boundaries (`specs/LICENSE_AUDIT.md`), expose the `barq` CLI target alongside `cli`, and deliver a working headless Rust daemon (`barq-daemon`) that embeds `hikmah-stack` and connects `mizan`, `forgekit`, and `connector-hub` over JSON-RPC 2.0 ACP v1.0 + MCP stdio.

---

## 2. Architecture & Crate Specifications

### 2.1 `crates/barq_memory` (`MIT`)
- **Library root:** `src/barq_memory.rs` (no `mod.rs` or `lib.rs` per `AGENTS.md`).
- **Direct Dependency:** `hikmah-kernel` from `https://github.com/CodeWithJuber/hikmah-stack.git` pinned to tag `v3.2.0` (`default-features = false`).
- **Capabilities:**
  - `HikmahLedger`: Wraps `hikmah_kernel::MemoryStore` over `.hikmah/memory.jsonl` with hash-chained integrity verification (`verify_ledger(expected_head)`), bounded recall (`recall(query, limit)`), conflict surfacing (`active_conflicts()`), purge/forget (`forget(id, reason)`), and credential-looking write rejection (`hikmah_kernel::secrets::contains_secret`).
  - `StateStore`: Reads/writes bounded `.forge/state.md` (`SessionHandoffState`), rejects credential-looking fields, trims `completed` rows first to fit `max_bytes`, and writes atomically.
  - `ForgeLedgerSnapshot`: Reads `.forge/ledger/` entries read-only for status and telemetry.

### 2.2 `crates/barq_bridge` (`MIT`)
- **Library root:** `src/barq_bridge.rs`; **Binary:** `barq-daemon` (`src/main.rs`).
- **ACP v1.0 Host (`src/acp.rs`):**
  - JSON-RPC 2.0 newline-delimited stdio server compatible with Zed's `agent_client_protocol::v1::schema`.
  - Methods: `initialize`, `session/new`, `session/load`, `session/close`, `session/cancel`, `session/prompt`.
  - Streams `session/update` (`SessionUpdate::AgentMessageChunk`) and supports built-in deterministic commands: `/verify-ledger`, `/forge-verify`, `/probe-mcp`, `/handoff`, `/recall <query>`, `/status`.
- **MCP Stdio Client & Digest Pinning (`src/mcp.rs`, `src/digest.rs`):**
  - Spawns MCP stdio servers via `tokio::process::Command` (`initialize` -> `notifications/initialized` -> `tools/list` -> `tools/call`).
  - `forge sources probe` semantics: canonicalizes JSON schemas (`BTreeMap` key ordering), sorts tools by name, computes SHA-256 hex digest, persists pins to `.barq/mcp-pins.json`, and fails closed (`ToolTamperingDetected`) if a server's tool list mutates silently.
- **Subprocess Supervisor (`src/supervisor.rs`):**
  - Supervises `forgekit` (`forge cortex-mcp`), `connector-hub` (`connector-hub mcp`), and out-of-process `mizan` (`mizan serve` / wrapper) without crashing when optional binaries are absent.

### 2.3 Minimal Zed Touchpoints
- `Cargo.toml`: Register `"crates/barq_bridge"` and `"crates/barq_memory"` in workspace members and dependencies.
- `crates/cli/Cargo.toml`: Add `[[bin]] name = "barq"` alongside `cli`.
- `crates/zed/Cargo.toml`: Update description metadata; keep `zed` bin/package untouched to minimize upstream rebase conflicts.

---

## 3. Automated Exit Gates

1. `cargo test -p barq_memory -p barq_bridge` passes 100%, including:
   - Ledger tampering detection, pinned head check, credential rejection, bounded `.forge/state.md` trimming.
   - Canonical MCP SHA-256 digest pinning and tampering rejection against a live stdio mock MCP server.
   - End-to-end ACP v1.0 JSON-RPC 2.0 handshake (`initialize` -> `session/new` -> `session/prompt` -> `session/close`).
2. `cargo clippy -p barq_memory -p barq_bridge --all-targets -- -D warnings` passes with zero errors/warnings.
3. `cargo check -p cli --bin barq` succeeds cleanly.
4. `barq-daemon verify-ledger` and `barq-daemon serve` execute cleanly over stdio.

