# Sprint 1: Safe Checkpoints, Memory Wiring, and MultiBuffer Badges

**Status:** Implemented (Core Crates Verified)  
**Crates:** `crates/barq_worktree` (checkpoint module), `crates/barq_memory`, minimal hooks in `crates/agent` and `crates/multi_buffer`  
**Prerequisites:** Sprint 0 (`barq_memory` + `barq_bridge`)

---

## 1. Objective

Deliver a daily-driver single-agent workflow that eliminates irreversible file loss, cross-session amnesia, and unverified diff fatigue.

---

## 2. Technical Requirements

### 2.1 Branching SHA-256 Checkpoints (`crates/barq_worktree`)
- At the start of every agent turn, snapshot the working tree via `git write-tree` (content-addressed SHA-256/SHA-1 Git tree object, never touching the user's staged index by using a temporary `GIT_INDEX_FILE`).
- Maintain a branching conversation tree (modelled after Pi coding agent) keyed by `(thread_id, turn_id, parent_turn_id, tree_oid)`.
- Editing or rewinding an earlier prompt creates a new conversation branch instead of destroying prior turns/edits (fixing Zed `#28676`, `#39997`, `#59529`).
- Rewind prompt explicitly offers two undoable actions with a file-diff preview:
  1. **Restore Thread + Files** (restores tree snapshot + branches conversation).
  2. **Restore Thread Only** (branches conversation, leaves current files intact).

### 2.2 Session Memory & User Controls (`crates/barq_memory` + `crates/agent`)
- `SessionStart` hook auto-injects bounded `.forge/state.md` (`forge handoff`) and bounded `hikmah-stack` recall results (excluding `Prediction` traces and `Sensitive` traces by default).
- Expose inspect / correct / forget ("off meaning off") controls via CLI/ACP commands and agent panel hooks (`MemoryStore::purge`, `Trace` supersession, global `BARQ_MEMORY=off` switch).
- Hard-refuse any write matching credential patterns (`hikmah_kernel::secrets::contains_secret`) in both `.hikmah/memory.jsonl` and `.forge/state.md`.

### 2.3 MultiBuffer Governance Badges (`crates/multi_buffer`)
- Keep core diff changes minimal via a trait/data hook populated by `barq_bridge`.
- Render per-hunk / per-file governance badges in the diff review pane:
  - `forge verify` 4-state verdict badge: `PASS` | `FAIL` | `INCOMPLETE` | `NOT_CONFIGURED`.
  - `forge lean` scope-creep warning badge when modified files/hunks exceed the active task or spec footprint.

---

## 3. Automated Exit Gates

1. Integration test in `barq_worktree`: Agent modifies 3 files across 2 turns -> user rewinds to Turn 1 -> files restore to exact Turn 1 tree hash -> original branch and Turn 2 snapshot remain intact and recoverable.
2. `barq_memory` test confirms `SessionStart` injection respects byte limits, `"off meaning off"` suppresses recall/writes, and secret writes fail closed.
3. `cargo test -p barq_worktree -p barq_memory -p multi_buffer` passes cleanly.

