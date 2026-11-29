#!/bin/bash
set -euo pipefail

# Formats the non-merge commits since the last vX.Y.Z release tag into Markdown
# bullet lines, annotating each with the GitHub login of its author when
# GITHUB_REPOSITORY is set.
#
# Usage:
#   gitlog.sh --output-file <path|-> [--range <git-range>] [--token <gh-token>]
#
# Reads GITHUB_TOKEN from the environment when --token is not passed.
# Writes `last_release=<tag-or-initial-sha>` to $GITHUB_OUTPUT when set.

output_file=""
range=""
token="${GITHUB_TOKEN:-}"

while [ "$#" -gt 0 ]; do
    case "$1" in
    --output-file)
        if [ "$#" -lt 2 ]; then
            echo "Missing value for --output-file" >&2
            exit 1
        fi
        output_file="$2"
        shift 2
        ;;
    --range)
        if [ "$#" -lt 2 ]; then
            echo "Missing value for --range" >&2
            exit 1
        fi
        range="$2"
        shift 2
        ;;
    --token)
        if [ "$#" -lt 2 ]; then
            echo "Missing value for --token" >&2
            exit 1
        fi
        token="$2"
        shift 2
        ;;
    *)
        echo "Unknown option: $1" >&2
        exit 1
        ;;
    esac
done

if [ -z "$output_file" ]; then
    echo "Missing --output-file <file> option argument, define path to file or - for stdout" >&2
    exit 1
fi

commit_range=""
last_release=""
if [ -z "$range" ]; then
    # Pick the highest semantic vX.Y.Z tag; awk drains stdin so grep never hits SIGPIPE.
    last_release="$(git tag --sort=-v:refname | grep -E '^v[0-9]+\.[0-9]+\.[0-9]+$' | awk 'NR==1 { print }' || true)"
    echo "Found last release tag: ${last_release:-<none>}" >&2

    if [ -n "$last_release" ]; then
        commit_range="${last_release}..HEAD"
    else
        commit_range="HEAD"
    fi
else
    commit_range="$range"
fi

# Capture full SHA, short SHA and subject for each non-merge commit. A here-string
# avoids `< <(git log ...)` process substitution races, and `--no-merges` drops
# merge commits whose underlying commits are already listed individually.
raw_log_lines="$(git log --no-merges --pretty=format:'%H%x09%h%x09%s' "$commit_range")"

get_username() {
    local sha="$1"
    if [ -z "${GITHUB_REPOSITORY:-}" ]; then
        return 0
    fi

    local args=()
    if [ -n "$token" ]; then
        args=(-H "Authorization: Bearer $token")
    fi

    curl -fsSL \
        -H "Accept: application/vnd.github+json" \
        -H "X-GitHub-Api-Version: 2022-11-28" \
        "${args[@]+"${args[@]}"}" \
        "https://api.github.com/repos/${GITHUB_REPOSITORY}/commits/${sha}" 2>/dev/null \
        | jq -r '.author.login // empty' 2>/dev/null || true
}

lines=()
if [ -n "$raw_log_lines" ]; then
    while IFS=$'\t' read -r full_sha short_sha subject; do
        [ -z "$full_sha" ] && continue
        user="$(get_username "$full_sha")"
        if [ -n "$user" ]; then
            lines+=("* ($short_sha) $subject @$user")
        else
            lines+=("* ($short_sha) $subject")
        fi
    done <<<"$raw_log_lines"
fi

if [ "$output_file" = "-" ]; then
    for entry in "${lines[@]+"${lines[@]}"}"; do
        printf '%s\n' "$entry"
    done
else
    : >"$output_file"
    for entry in "${lines[@]+"${lines[@]}"}"; do
        printf '%s\n' "$entry" >>"$output_file"
    done
fi

if [ -z "$last_release" ]; then
    last_release="$(git rev-list --reverse HEAD | awk 'NR==1 { print }')"
fi

if [ -n "${GITHUB_OUTPUT:-}" ]; then
    echo "last_release=$last_release" >>"$GITHUB_OUTPUT"
fi
