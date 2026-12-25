#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
check="${repo_root}/scripts/check-commit-messages.sh"
tmp_dir="$(mktemp -d)"
trap 'rm -rf "${tmp_dir}"' EXIT

fail() {
  echo "FAILED: $1" >&2
  exit 1
}

accepts() {
  "$@" >"${tmp_dir}/out" 2>&1 || fail "should pass: $* ($(cat "${tmp_dir}/out"))"
}

refuses() {
  local reason="$1"
  shift
  if "$@" >"${tmp_dir}/out" 2>&1; then
    fail "should be refused: $*"
  fi
  grep -qF -- "${reason}" "${tmp_dir}/out" || fail "wrong reason: $(cat "${tmp_dir}/out")"
}

for title in \
  "docs: define corrective execution architecture plan" \
  "chore(deploy): retire native Linux systemd example" \
  "feat(api)!: remove the old route" \
  'fix: keep $(touch marker) and `touch marker` as text'; do
  accepts env PR_TITLE="${title}" "${check}" title
done

for title in \
  "Merge commit '5610d839440e30965b695c03e096c8137b001bcd' into feat/native-command-runtime" \
  'Revert "feat: add a route"' \
  "feature: unknown type" \
  "fix missing colon" \
  "fix:missing space" \
  "fix: " \
  "Fix: capital type" \
  '$(touch marker)'; do
  refuses "Not a Conventional Commit" env PR_TITLE="${title}" "${check}" title
done
refuses "PR_TITLE is required" env -u PR_TITLE "${check}" title
refuses "usage:" "${check}"

repo="${tmp_dir}/repo"
git init -q "${repo}"
cd "${repo}"
commit() {
  git -c user.name=Test -c user.email=test@example.invalid -c commit.gpgSign=false \
    commit -q --allow-empty -m "$1"
  git rev-parse HEAD
}
none="0000000000000000000000000000000000000000"
bad_first="$(commit "Initial commit")"
good_one="$(commit "feat: first")"
good_two="$(commit "fix(core): second")"
bad="$(commit "oops")"
last="$(commit "docs: last")"

accepts "${check}" range "${bad_first}" "${good_two}"
grep -qx "Judged 2, failed 0" "${tmp_dir}/out" || fail "both landed commits should be judged"
refuses "Not a Conventional Commit: oops" "${check}" range "${good_one}" "${last}"
grep -qx "Judged 3, failed 1" "${tmp_dir}/out" || fail "one bad commit among good ones"
refuses "no commit was judged" "${check}" range "${last}" "${last}"
refuses "fatal" "${check}" range "1111111111111111111111111111111111111111" "${last}"
accepts "${check}" range "${none}" "${last}"
grep -qx "Judged 1, failed 0" "${tmp_dir}/out" || fail "a first push judges its newest commit"
refuses "Not a Conventional Commit: oops" "${check}" range "${none}" "${bad}"

[[ "$(git rev-parse HEAD)" == "${last}" ]] || fail "the check moved the branch"
[[ -z "$(git status --porcelain)" ]] || fail "the check changed the repository"
[[ -z "$(find "${tmp_dir}" "${repo_root}" -maxdepth 1 -name marker)" ]] || fail "a title was executed"
echo "commit message checks passed"
