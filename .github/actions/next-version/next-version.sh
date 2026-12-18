#!/bin/bash
set -euo pipefail

# Computes the next vX.Y.Z tag from Conventional Commits since the last
# release: any "!:" or "BREAKING CHANGE:"/"BREAKING-CHANGE:" footer bumps
# major (or minor while pre-1.0, i.e. major == 0, matching CHANGELOG.md),
# any "feat:" bumps minor, any "fix:", "perf:", "refactor:" or "chore:"
# bumps patch. No matching commits means no release.
#
# When no vX.Y.Z tag exists yet and --manifest points to a Cargo.toml with a
# [workspace.package] (or [package]) version, emits v<version> with bump=initial.

last_release=""
manifest=""

while [ "$#" -gt 0 ]; do
    case "$1" in
    --last-release)
        if [ "$#" -lt 2 ]; then
            echo "Missing value for --last-release" >&2
            exit 1
        fi
        last_release="$2"
        shift 2
        ;;
    --manifest)
        if [ "$#" -lt 2 ]; then
            echo "Missing value for --manifest" >&2
            exit 1
        fi
        manifest="$2"
        shift 2
        ;;
    *)
        echo "Unknown option: $1" >&2
        exit 1
        ;;
    esac
done

emit() {
    if [ -n "${GITHUB_OUTPUT:-}" ]; then
        echo "version=$1" >>"$GITHUB_OUTPUT"
        echo "bump=$2" >>"$GITHUB_OUTPUT"
    fi
}

workspace_version() {
    local file="$1"
    local ver
    ver="$(sed -n '/^\[workspace\.package\]/,/^\[/ s/^version *= *"\([^"]*\)".*/\1/p' "$file" | awk 'NR==1 { print }')"
    if [ -z "$ver" ]; then
        ver="$(sed -n '/^\[package\]/,/^\[/ s/^version *= *"\([^"]*\)".*/\1/p' "$file" | awk 'NR==1 { print }')"
    fi
    printf '%s' "$ver"
}

if [[ -z "$last_release" ]] || [[ ! "$last_release" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    if [ -n "$manifest" ] && [ -f "$manifest" ]; then
        cargo_version="$(workspace_version "$manifest")"
        if [[ "$cargo_version" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]]; then
            echo "No previous vX.Y.Z tag found; using initial version v${cargo_version} from ${manifest}" >&2
            emit "v${cargo_version}" "initial"
            exit 0
        fi
    fi

    echo "No previous vX.Y.Z tag found (last_release='$last_release'); skipping version bump" >&2
    emit "" "none"
    exit 0
fi

version="${last_release#v}"
IFS='.' read -r major minor patch <<<"$version"

commit_range="${last_release}..HEAD"

# Collect every commit subject since last_release, plus the PR title (first
# non-empty body line) from GitHub "Merge pull request #..." commits so PRs
# merged with a merge commit still count when the PR title is conventional.
raw_subjects="$(git log --pretty=format:'%s' "$commit_range")"
subjects=()
if [ -n "$raw_subjects" ]; then
    while IFS= read -r subject; do
        subjects+=("$subject")
    done <<<"$raw_subjects"
fi

merge_shas="$(git rev-list --merges --grep='^Merge pull request #' "$commit_range")"
if [ -n "$merge_shas" ]; then
    while IFS= read -r sha; do
        [ -z "$sha" ] && continue
        pr_title="$(git show -s --format='%b' "$sha" | awk '/[^[:space:]]/ && !found { print; found=1 }')"
        if [ -n "$pr_title" ]; then
            subjects+=("$pr_title")
        fi
    done <<<"$merge_shas"
fi

full_log="$(git log --pretty=format:'%B' "$commit_range")"

bump="none"

breaking_re='^[a-zA-Z]+(\([^)]*\))?!:'
feat_re='^feat(\([^)]*\))?:'
fix_re='^(fix|perf|refactor|chore)(\([^)]*\))?:'

for subject in "${subjects[@]+"${subjects[@]}"}"; do
    if [[ "$subject" =~ $breaking_re ]]; then
        bump="major"
        break
    fi
done

if [[ "$bump" != "major" ]] && grep -qE '^BREAKING[ -]CHANGE:' <<<"$full_log"; then
    bump="major"
fi

if [[ "$bump" == "none" ]]; then
    for subject in "${subjects[@]+"${subjects[@]}"}"; do
        if [[ "$subject" =~ $feat_re ]]; then
            bump="minor"
            break
        fi
    done
fi

if [[ "$bump" == "none" ]]; then
    for subject in "${subjects[@]+"${subjects[@]}"}"; do
        if [[ "$subject" =~ $fix_re ]]; then
            bump="patch"
            break
        fi
    done
fi

if [[ "$bump" == "major" && $((10#$major)) -eq 0 ]]; then
    bump="minor"
fi

next_version=""
case "$bump" in
major)
    next_version="v$((10#$major + 1)).0.0"
    ;;
minor)
    next_version="v$((10#$major)).$((10#$minor + 1)).0"
    ;;
patch)
    next_version="v$((10#$major)).$((10#$minor)).$((10#$patch + 1))"
    ;;
esac

echo "Determined bump: $bump -> ${next_version:-<none>}" >&2
emit "$next_version" "$bump"
