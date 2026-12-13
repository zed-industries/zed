# Sprint 2: Adaptive Edit Router and Cache-First Cost Engine (Parallel Track A)

**Status:** Implemented (Core Crates Verified)  
**Crates:** `crates/barq_harness`, `crates/barq_router`  
**Prerequisites:** Sprint 1 (can run in parallel with Sprints 3 and 4)

---

## 1. Objective

Eliminate brittle search/replace edit doom loops and runaway API token burn through adaptive edit routing, immediate LSP error feedback, 4-zone prompt caching, and per-turn deterministic budget enforcement.

---

## 2. Technical Requirements

### 2.1 Adaptive Edit Router & 6-Phase Harness (`crates/barq_harness`)
- **Adaptive Edit Routing:**
  - Symbol renames / cross-file structural refactors -> deterministic LSP `rename_symbol` / `workspace/applyEdit`.
  - Localized edits (`<300` tokens) -> **Hashline format** (`<line>:<short_hash>|<content>`) anchored to line content hashes.
  - Large refactors (`300+` tokens or `500+` lines) -> Structure-Aware Diff (`BlockDiff`/`FuncDiff`) or Fast Apply specialized model endpoint.
- **LSP Auto-Diagnostics & 3-Strike Circuit Breaker:**
  - Immediately after every file mutation, collect diagnostics for the modified file only, cap to 10 lines, and append to the edit tool output so the model self-heals in 1 turn.
  - Track `(file_path, normalized_diagnostic_code/message)` per turn loop; on the **3rd consecutive identical error**, trip the doom-loop breaker, halt retries, and escalate to human review or `wisdomlens` v1.2.1 *New Lens* failure diagnosis.
- **6-Phase Deterministic State Machine:**
  1. `Observe` (`forge evidence` + `forge atlas` + `reuse-first`)
  2. `Constrain` (`forge substrate` + `forge imagine` + `wisdomlens` Builder Protocol)
  3. `Plan` (`forge sprint` planner/generator/evaluator contract)
  4. `Mutate` (Adaptive Edit Router)
  5. `Verify` (`forge verify` / `forge vet` / `forge precommit` / `forge uicheck v2` + `hikmah` Truth Gate)
  6. `Ship` (`forge lean` / `forge handoff` / `forge ship`)

### 2.2 4-Zone Cache-First Prompt Engine & Cost Governance (`crates/barq_router`)
- **4-Zone Prompt Layout:**
  - Zone 1 (Immutable Static Prefix): System rules + deterministically sorted compact tool index + repo map (explicit cache breakpoints).
  - Zone 2 (Anchored Constraints): Hikmah constraints + `.forge/state.md` + active spec (`never` evicted during compaction).
  - Zone 3 (Pruned Working History): Compacted via `forge squeeze` + verbose verified tool stdout stripped.
  - Zone 4 (Dynamic Tail): Current user turn + live timestamps strictly at the end.
- **Telemetry & Hard Breakers:**
  - `forge cache`: hit ratio, uncached vs cached cost, cache-busting turn detection.
  - `forge cost` (`ccusage` integration) and `forge skill-audit` (per-turn token carry cost).
  - Visible `thinking_tokens` metering.
  - Deterministic per-turn `forge budget --hard` check executed **before** every LLM dispatch (upgrading sampling to 100% per-turn enforcement).
  - Role-based routing only (no naive weak-model retries on hard refactors).

---

## 3. Automated Exit Gates

1. Mock 30-turn agent session in `barq_router` achieves `>= 80%` Zone 1+2 prompt cache hit rate with zero accidental prefix mutations.
2. Exceeding `forge budget --hard` aborts before issuing the next LLM request.
3. Deliberate broken edit test appends capped LSP diagnostics (`<= 10` lines) and trips the 3-strike breaker on the 3rd identical failure.
4. `cargo test -p barq_harness -p barq_router` passes cleanly.

