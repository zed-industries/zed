#!/usr/bin/env bash
# Sync the local i18n branch with upstream Zed and resolve Cargo.lock conflicts.
# Usage: ./i18n-sync.sh [upstream-ref]
set -euo pipefail

UPSTREAM_REMOTE="${UPSTREAM_REMOTE:-upstream}"
UPSTREAM_REF="${1:-main}"
I18N_BRANCH="${I18N_BRANCH:-i18n}"

echo "==> Fetching upstream ${UPSTREAM_REMOTE}/${UPSTREAM_REF}"
git fetch "${UPSTREAM_REMOTE}" "${UPSTREAM_REF}"

echo "==> Merging into ${I18N_BRANCH}"
if ! git merge --no-edit "${UPSTREAM_REMOTE}/${UPSTREAM_REF}"; then
    # Cargo.lock conflicts are expected: upstream changes dependencies on every
    # release. Keep our entry for zed_i18n while accepting upstream's versions.
    if git diff --name-only --diff-filter=U | grep -qx 'Cargo.lock'; then
        echo "==> Resolving Cargo.lock conflict"
        git checkout --theirs Cargo.lock
        # Regenerate the lock so zed_i18n is registered against upstream's deps.
        cargo update -p zed_i18n --offline 2>/dev/null || cargo generate-lockfile
        git add Cargo.lock
        git -c core.editor=true commit --no-edit || true
    else
        echo "ERROR: merge conflict outside Cargo.lock. Resolve manually." >&2
        git diff --name-only --diff-filter=U >&2
        exit 1
    fi
fi

echo "==> Sync complete.HEAD=$(git rev-parse --short HEAD)"
