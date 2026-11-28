#!/bin/bash
set -euo pipefail

# Validates that a PR which changes what valerie ships also releases it in CHANGELOG.md. valerie
# has one version for every crate, `version` under [workspace.package] in Cargo.toml, and one
# CHANGELOG.md at the repo root. When anything under crates/ (other than *.md files), Cargo.toml,
# Cargo.lock or rust-toolchain.toml changed:
#   1. CHANGELOG.md must be changed too,
#   2. the workspace version must differ from the base branch's,
#   3. CHANGELOG.md must have a `## [<version>]` heading for that version.
# When the base branch has no Cargo.toml yet (the first PR), only 1 and 3 apply.
#
# Usage: check-changelog.sh <base-ref>   (e.g. origin/main; needs the full history)

base="${1:?usage: check-changelog.sh <base-ref>}"

changed="$(git diff --name-only "$base"...HEAD)"
failed=0

fail() {
    echo "::error file=$1::$2"
    failed=1
}

# The `version` line inside [workspace.package] of the Cargo.toml on stdin.
workspace_version() {
    sed -n '/^\[workspace\.package\]/,/^\[/ s/^version *= *"\([^"]*\)".*/\1/p' | head -1
}

# Anything shipped counts; Markdown (README, CHANGELOG, docs) doesn't.
if ! grep -E '^(crates/|Cargo\.toml$|Cargo\.lock$|rust-toolchain\.toml$)' <<<"$changed" | grep -qvE '\.md$'; then
    echo "Nothing shipped changed; no changelog entry needed."
    exit 0
fi

version="$(workspace_version <Cargo.toml)"
if [ -z "$version" ]; then
    fail Cargo.toml "no version under [workspace.package]."
    exit 1
fi

if ! grep -qx CHANGELOG.md <<<"$changed"; then
    fail CHANGELOG.md "valerie changed but CHANGELOG.md did not; add an entry for version $version (or label the PR skip-changelog)."
elif ! grep -qE "^## \[$version\]" CHANGELOG.md; then
    fail CHANGELOG.md "CHANGELOG.md has no '## [$version]' heading matching the workspace version in Cargo.toml."
fi

if base_manifest="$(git show "$base:Cargo.toml" 2>/dev/null)"; then
    base_version="$(workspace_version <<<"$base_manifest")"
    if [ "$version" = "$base_version" ]; then
        fail Cargo.toml "valerie changed but the workspace version is still $base_version; bump it under [workspace.package] (or label the PR skip-changelog)."
    fi
fi

if [ "$failed" -eq 0 ]; then
    echo "Changelog check passed."
fi
exit "$failed"
