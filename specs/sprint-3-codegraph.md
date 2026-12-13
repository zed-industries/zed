# Sprint 3: 3-Tier Compiler-Grade Code Graph (Parallel Track B)

**Status:** Implemented (Core Crates Verified)  
**Crates:** `crates/barq_codegraph`  
**Prerequisites:** Sprint 1 (can run in parallel with Sprints 2 and 4)

---

## 1. Objective

Replace regex-derived `.forge/atlas.json` (`~0.12` precision) with a compiler-grade, sub-second, 3-tier hybrid code intelligence engine preserving `forge atlas` and `forge impact` CLI/MCP contracts.

---

## 2. Technical Requirements

### 2.1 Tier 1 — Incremental Tree-sitter CST & Merkle Watcher
- Embed Tree-sitter parsers for core languages (Rust, TypeScript/JavaScript, Python, Go).
- Merkle-tree content-hash watcher re-indexes only modified source files (filtering metadata-only `chmod`/`xattr` noise).
- Whole-unit AST chunking on functions/methods/structs/classes (never split mid-function), plus test-marker extraction (`#[test]`, `describe`/`it`, `pytest`, `Test*`), HTTP route extraction, and instant `has_error` syntax gate.

### 2.2 Tier 2 — Shared LSP Call/Impact Graph (`SQLite`)
- Connect to shared background LSP daemons (`rust-analyzer`, `typescript-language-server`, `pyright`, `gopls`) and persist resolved symbol nodes and call/impl edges into SQLite.
- Expose single-call operations:
  - `find_callers(symbol_id)`
  - `go_to_implementation(symbol_id)`
  - `get_change_impact(symbol_id)` via SQLite recursive CTE with cycle detection.
  - `preview_edit(file, proposed_content)` for pre-write type/diagnostic checks.
- Wire `forge atlas has <symbol>` (anti-hallucination existence gate) and `forge impact --record` (runtime test-coverage trace ingestion, with static call graph fallback for unexecuted paths).

### 2.3 Tier 3 — Hybrid FTS5 + `sqlite-vec` Search & L0–L3 Compression
- Combine SQLite `FTS5` (BM25 lexical search for exact symbols/error strings) and `sqlite-vec` (dense semantic embeddings) using Reciprocal Rank Fusion (`k = 60`).
- Token-budgeted hierarchical output compression:
  - `L0`: Full function/type body.
  - `L1`: Signatures + docstrings/summaries.
  - `L2`: File symbol groups.
  - `L3`: Directory architecture map.

---

## 3. Automated Exit Gates

1. Benchmark on a 1,000+ file repository completes incremental Merkle re-index and symbol/impact lookup in `< 1s` (warm cache).
2. `forge atlas has` returns `false` on 100% of synthetic/non-existent symbols across test fixtures.
3. RRF (`k = 60`) hybrid search unit tests beat single-mode BM25/vector baselines on mixed exact-symbol and conceptual queries, and respect L0–L3 token caps.
4. `cargo test -p barq_codegraph` passes cleanly.

