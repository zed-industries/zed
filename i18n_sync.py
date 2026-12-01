#!/usr/bin/env python3
"""Merge upstream Zed into the i18n branch, then deterministically re-apply
the i18n patches. Every injection is idempotent, so the script can be run
repeatedly and after any upstream state.

Strategy: accept upstream on conflicts (`git merge -X theirs`), then restore
the known i18n changes by anchoring on stable source text. This avoids manual
conflict resolution for high-churn files such as Cargo.toml and main.rs.
"""

from __future__ import annotations

import argparse
import subprocess
import sys
from dataclasses import dataclass, field
from pathlib import Path

ROOT = Path(__file__).resolve().parent


@dataclass
class Report:
    entries: list[tuple[str, str, str]] = field(default_factory=list)

    def add(self, target: str, state: str, detail: str = "") -> None:
        self.entries.append((target, state, detail))
        print(f"[{state:<8}] {target}" + (f" - {detail}" if detail else ""))

    def ok(self, target: str, detail: str = "") -> None:
        self.add(target, "OK", detail)

    def injected(self, target: str, detail: str = "") -> None:
        self.add(target, "INJECTED", detail)

    def error(self, target: str, detail: str = "") -> None:
        self.add(target, "ERROR", detail)

    def has_errors(self) -> bool:
        return any(state == "ERROR" for _, state, _ in self.entries)

    def markdown(self) -> str:
        lines = ["| 目标 | 状态 | 说明 |", "|---|---|---|"]
        for target, state, detail in self.entries:
            lines.append(f"| {target} | {state} | {detail} |")
        return "\n".join(lines)


def run(cmd: list[str], check: bool = True, capture: bool = False) -> subprocess.CompletedProcess:
    return subprocess.run(
        cmd,
        cwd=ROOT,
        check=check,
        text=True,
        capture_output=capture,
    )


def read(rel: str) -> str:
    return (ROOT / rel).read_text(encoding="utf-8")


def write(rel: str, content: str) -> None:
    (ROOT / rel).write_text(content, encoding="utf-8")


def ensure_contains(rel: str, needle: str, report: Report, label: str | None = None) -> bool:
    """Ensure `needle` exists in file. Used for verification of external files."""
    target = label or rel
    if needle in read(rel):
        report.ok(target, "already present")
        return True
    report.error(target, "missing after merge")
    return False


def insert_after(rel: str, anchor: str, addition: str, report: Report, label: str) -> bool:
    """Insert `addition` right after the first line containing `anchor`, once."""
    content = read(rel)
    if addition.strip() in content:
        report.ok(label, "already present")
        return True
    if anchor not in content:
        report.error(label, f"anchor not found: {anchor!r}")
        return False
    idx = content.index(anchor) + len(anchor)
    write(rel, content[:idx] + addition + content[idx:])
    report.injected(label)
    return True


def sync_upstream(report: Report, remote: str, ref: str) -> bool:
    run(["git", "fetch", remote, ref])
    result = run(["git", "merge", "-X", "theirs", "--no-edit", f"{remote}/{ref}"], check=False)
    if result.returncode != 0:
        report.error("git merge", "unexpected failure; resolve manually")
        return False
    report.ok("git merge", f"accepted upstream {ref}")
    return True


def reapply(report: Report) -> None:
    # 1. Workspace membership and dependency in root Cargo.toml
    insert_after(
        "Cargo.toml",
        '    "crates/zed",\n',
        '    "crates/zed_i18n",\n',
        report,
        "Cargo.toml:members",
    )
    insert_after(
        "Cargo.toml",
        'gpui_shared_string = { path = "crates/gpui_shared_string" }\n',
        'zed_i18n = { path = "crates/zed_i18n" }\n',
        report,
        "Cargo.toml:workspace-dep",
    )

    # 2. Crate dependencies
    ensure_contains("crates/gpui_shared_string/Cargo.toml", "zed_i18n.workspace = true", report)
    ensure_contains("crates/zed/Cargo.toml", "zed_i18n.workspace = true", report)

    # 3. gpui_shared_string: import + translate calls are inside the preserved
    #    source file; if upstream rewrote it, we restore from the vendored copy.
    vendored = ROOT / "i18n-patches" / "gpui_shared_string.rs"
    if vendored.exists():
        current = read("crates/gpui_shared_string/gpui_shared_string.rs")
        if "translate(" not in current:
            write("crates/gpui_shared_string/gpui_shared_string.rs", vendored.read_text(encoding="utf-8"))
            report.injected("gpui_shared_string.rs", "restored from vendored copy")
        else:
            report.ok("gpui_shared_string.rs", "translations intact")

    # 4. main.rs initialization
    if "zed_i18n::initialize" not in read("crates/zed/src/main.rs"):
        report.error("main.rs", "initialization lost; restore manually")
    else:
        report.ok("main.rs", "initialization intact")

    # 5. Existing new files must survive the merge
    for rel in [
        "crates/zed_i18n/zed_i18n.rs",
        "crates/zed_i18n/Cargo.toml",
        "crates/zed_i18n/locales/zh-CN.json",
        "crates/zed_i18n/locales/zh-TW.json",
        "crates/zed_i18n/locales/ja.json",
        "crates/settings_content/src/ui_language.rs",
    ]:
        ensure_contains(rel, "", report, label=f"file:{rel}")

    # 6. UI language setting wiring
    ensure_contains("crates/settings_content/src/settings_content.rs", "mod ui_language;", report, "settings_content:mod")
    ensure_contains("crates/settings_content/src/settings_content.rs", "pub ui_language: Option<UiLanguage>", report, "settings_content:field")
    ensure_contains("crates/settings_content/src/settings_content.rs", "instrumentation, ui_language", report, "settings_content:deserialize")
    ensure_contains("crates/settings_ui/src/settings_ui.rs", "add_basic_renderer::<settings::UiLanguage>", report, "settings_ui:renderer")
    ensure_contains("crates/settings_ui/src/page_data.rs", "Interface Language", report, "page_data:setting")
    ensure_contains("crates/settings/src/vscode_import.rs", "ui_language: None", report, "vscode_import:literal")

    # 7. Cargo.lock: upstream's version is kept by `-X theirs`. zed_i18n is a
    #    path dependency, so cargo registers it on the next build. Only touching
    #    the single package avoids the huge diff of a full `generate-lockfile`.
    lock = ROOT / "Cargo.lock"
    if "zed_i18n" in lock.read_text(encoding="utf-8"):
        report.ok("Cargo.lock", "zed_i18n already registered")
    else:
        result = run(["cargo", "update", "-p", "zed_i18n", "--offline"], check=False, capture=True)
        if result.returncode == 0 and "zed_i18n" in lock.read_text(encoding="utf-8"):
            report.injected("Cargo.lock", "registered zed_i18n")
        else:
            report.error("Cargo.lock", "could not register zed_i18n; run cargo check to fix")


def commit(report: Report) -> None:
    run(["git", "add", "-A"])
    result = run(
        ["git", "commit", "-m", "chore(i18n): sync upstream and re-apply i18n patches"],
        check=False,
        capture=True,
    )
    if result.returncode == 0:
        report.ok("git commit", "created")
    elif "nothing to commit" in (result.stdout + result.stderr):
        report.ok("git commit", "nothing to commit")
    else:
        report.error("git commit", "failed")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--remote", default="upstream")
    parser.add_argument("--ref", default="main")
    parser.add_argument("--report", type=Path, help="Write markdown report to this path")
    args = parser.parse_args()

    report = Report()
    if not sync_upstream(report, args.remote, args.ref):
        emit(report, args.report)
        return 1

    reapply(report)
    if not report.has_errors():
        commit(report)
    emit(report, args.report)
    return 1 if report.has_errors() else 0


def emit(report: Report, path: Path | None) -> None:
    if path is None:
        return
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(report.markdown(), encoding="utf-8")
    print(f"Report written to {path}")


if __name__ == "__main__":
    sys.exit(main())
