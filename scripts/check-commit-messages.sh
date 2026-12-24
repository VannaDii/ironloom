#!/usr/bin/env bash
# Checks that the messages that land follow Conventional Commits.
#   scripts/check-commit-messages.sh title              judges PR_TITLE
#   scripts/check-commit-messages.sh range <old> <new>  judges every commit after <old> up to <new>
set -euo pipefail

TYPES="feat|fix|docs|test|refactor|chore|ci|build|perf|style|revert"
PATTERN="^(${TYPES})(\([a-z0-9._/-]+\))?!?: [^[:space:]]"
NO_COMMIT="^0+$"
judged=0
failed=0

judge() {
  judged=$((judged + 1))
  if [[ ! "$1" =~ ${PATTERN} ]]; then
    failed=$((failed + 1))
    printf 'Not a Conventional Commit: %s\n' "$1" >&2
  fi
}

case "${1:-}" in
  title)
    judge "${PR_TITLE:?PR_TITLE is required}"
    ;;
  range)
    old="${2:?the previous commit is required}"
    new="${3:?the new commit is required}"
    if [[ "${old}" =~ ${NO_COMMIT} ]]; then
      subjects="$(git log -1 --format=%s "${new}")"
    else
      subjects="$(git log --format=%s "${old}..${new}")"
    fi
    while IFS= read -r subject; do
      judge "${subject}"
    done < <(if [[ -n "${subjects}" ]]; then printf '%s\n' "${subjects}"; fi)
    ;;
  *)
    echo "usage: scripts/check-commit-messages.sh title | range <old> <new>" >&2
    exit 2
    ;;
esac

echo "Judged ${judged}, failed ${failed}"
if [[ "${judged}" -eq 0 ]]; then
  echo "no commit was judged" >&2
  exit 1
fi
if [[ "${failed}" -ne 0 ]]; then
  echo "Expected: type(optional-scope): description. Types: ${TYPES//|/, }" >&2
  exit 1
fi
