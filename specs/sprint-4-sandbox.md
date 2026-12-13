# Sprint 4: Fail-Closed OS Kernel Sandbox and Parallel Worktrees (Parallel Track C)

**Status:** Implemented (Core Crates Verified)  
**Crates:** `crates/barq_sandbox`, `crates/barq_worktree`  
**Prerequisites:** Sprint 1 (can run in parallel with Sprints 2 and 3)

---

## 1. Objective

Enable 4+ parallel coding agents to edit, build, and test concurrently on the same repository with zero `.git/index` corruption, zero port clashes, and zero credential or filesystem escape leaks.

---

## 2. Technical Requirements

### 2.1 Fail-Closed Cross-Platform OS Sandbox (`crates/barq_sandbox`)
- **macOS:** Hardcoded `/usr/bin/sandbox-exec` Seatbelt deny-by-default profile permitting only the active worktree directory, toolchain read paths, and temp dir.
- **Linux / WSL2:** Bubblewrap (`bwrap` with user/mount/PID/IPC/UTS/network namespaces + private `/proc` + `pivot_root`) + Landlock LSM (inode-level filesystem confinement blocking hardlink escapes) + `seccomp-bpf` (`mknod`/dangerous syscall block) + `PR_SET_NO_NEW_PRIVS` + capability drop.
  - **Ubuntu 24.04+ AppArmor Probe:** `forge doctor` / startup probe detects unprivileged user namespace blocks; fail closed or display explicit Landlock+seccomp partial-mode error — **never** silently fall back to unsandboxed execution.
- **Windows:** Native AppContainer / Restricted Tokens.

### 2.2 Mandatory Sandbox Hardening Rules
1. **Canonical Symlink Pinning:** `HostFilesystemLocation::capture()` canonicalizes and re-verifies every file tool (`read_file`, `edit_file`, `list_dir`) and working directory before open/exec, closing TOCTOU and Zed `GHSA-786m-x2vc-5235` symlink escapes (`~/.ssh/id_rsa`).
2. **Immutable Control Planes:** `.git/`, `.git/hooks/`, and `.barq/sandbox*` policy files are mounted/enforced strictly read-only inside agent sandboxes.
3. **Zero-Credential Environment & Egress Proxy:** Spawned processes start with `cmd.env_clear()` and explicit minimal allowlisted env vars (`PATH`, `HOME` pointing to sandbox tmp, `PORT`, `COMPOSE_PROJECT_NAME`). `~/.ssh`, `~/.aws`, `~/.config/gcloud`, and API keys are never mounted or exported; git push/PR and registry access route through a host-side proxy/secret broker.

### 2.3 Parallel Copy-on-Write Worktrees (`crates/barq_worktree`)
- Provision `.barq/worktrees/{task-id}` on branch `agent/{task-slug}` sharing the single `.git` object database (APFS/Btrfs/XFS CoW where supported).
- Copy safe untracked configs listed in `.worktreeinclude` (explicitly rejecting secret/credential files).
- Built-in Port & Compose Allocator assigns unique `PORT` and `COMPOSE_PROJECT_NAME` per active worktree and reclaims them on teardown.

---

## 3. Automated Exit Gates

1. Automated red-team test suite achieves 100% block rate on:
   - Symlink traversal read of a sentinel outside the worktree (e.g., fake `~/.ssh/id_rsa`).
   - Write attempt to `.git/hooks/pre-commit` or sandbox policy file.
   - Unauthorized outbound network request (`curl`/TCP connect) and env secret inspection.
2. Stress test spawns 4 parallel workers making concurrent commits in separate `.barq/worktrees/*` worktrees with zero `.git/index.lock` errors and clean port isolation.
3. `cargo test -p barq_sandbox -p barq_worktree` passes cleanly.

