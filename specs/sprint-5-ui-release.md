# Sprint 5: Barq Cockpit UI, SDD Pane, Local-First AI, and Release Packaging

**Status:** Implemented (Core Crates Verified)  
**Crates:** `crates/barq_ui`, `crates/barq_router`, `.github/workflows/`, minimal hooks in `crates/agent` and `crates/zed`  
**Prerequisites:** Sprints 2, 3, and 4

---

## 1. Objective

Unify all headless Barq subsystems into native GPUI panels, complete local-first air-gapped inference and evaluation gates, and ship signed cross-platform open-source release artifacts.

---

## 2. Technical Requirements

### 2.1 Barq Cockpit (`forge dash` in `crates/barq_ui`)
- Native GPUI panel surfacing live substrate telemetry:
  - Per-agent spend/cache meters (`forge cost`, `forge cache`, `forge budget` progress bar, `thinking_tokens`).
  - Parallel worktree manager: status, MultiBuffer diff preview, one-click merge/discard controls.
  - `hikmah conflicts` side-by-side resolution queue (approve/supersede/purge).
  - `forge steer` mid-turn steering input box.
  - First-class **Stop** and **Pause** controls with hard limits enforced outside the model.

### 2.2 Spec-Driven Development (SDD) Pane (`crates/barq_ui`)
- Native GPUI pane implementing `wisdomlens` v1.2.1 Builder Protocol + `forge sprint` (Planner / Generator / Evaluator) over versioned `requirements.md` (EARS syntax + Non-Goals), `design.md`, and `tasks.md` (parallel DAG waves).
- **Anti-Ceremony Auto-Bypass Rule:** `< 3` files and zero schema/public API changes route automatically to Quick-Edit mode; `>= 3` files or API/DB/auth changes activate full SDD mode + end-of-session `forge docs sync` & `forge handoff`.

### 2.3 Local-First Inference & Fail-Loud Keychain (`crates/barq_router`)
- Scheduler supporting `llama.cpp` (continuous batching enabled), Apple MLX, and team `vLLM` / `SGLang` backends.
- Local **Zeta 2.1** (`Apache-2.0`) inline tab edit predictions integrated with LSP cursor context.
- Mandatory read-back verification on Keychain / Secret Service writes (preventing silent API key drops like Zed `#64756`) with explicit diagnostic errors and opt-in encrypted local vault fallback.

### 2.4 Eval Harness & Release Pipeline (`.github/workflows/`)
- Integrated `forge eval` (`pass@k` & `pass^k` on SHA-256-pinned suites), Hikmah Brier/ECE calibration scorecard (`>= 50` outcomes, Spiegelhalter's Z at `alpha = 0.05`), and GitClear-style per-directory churn/duplication telemetry.
- GitHub Actions release workflow building macOS signed DMG, Linux AppImage/deb, Windows installer, and Homebrew cask (`brew install --cask barq`), gated by `cargo test`, `script/check-licenses`, `forge verify`, and the Sprint 4 sandbox red-team suite.

---

## 3. Automated Exit Gates

1. Air-gapped local mode test (network disabled) completes an end-to-end edit, inline prediction, and verification cycle using local inference.
2. `cargo test -p barq_ui -p barq_router` and `forge eval` smoke suite pass.
3. Release CI workflow builds and launches artifacts cleanly on macOS/Linux/Windows.

