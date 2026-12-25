#!/usr/bin/env bash
# Runs the real script against Docker: what it starts must go away after a success, a failure and
# an interrupt, and a run beside it must keep its own services.
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
tmp_dir="$(mktemp -d)"
WAIT_SECONDS=120

# Also ends the runs in the background when a check fails.
cleanup() {
  jobs -p | while read -r job; do kill -TERM "${job}" 2>/dev/null || true; done
  wait || true
  rm -rf "${tmp_dir}"
}
trap cleanup EXIT

fail() {
  echo "$1" >&2
  exit 1
}

# Writes down what a run got: its container, its OpenFGA program and a process that it left behind.
cat >"${tmp_dir}/probe" <<'PROBE'
#!/usr/bin/env bash
set -euo pipefail
address="${IRONLOOM_TEST_DATABASE_URL##*@}"
[[ -x "${IRONLOOM_TEST_OPENFGA_PROGRAM}" ]]
container="$(docker ps --format '{{.ID}} {{.Ports}}' | awk -v address="${address%%/*}" 'index($2, address "->") == 1 { print $1 }')"
[[ -n "${container}" ]]
sleep 600 &
{
  echo "${container}"
  dirname "${IRONLOOM_TEST_OPENFGA_PROGRAM}"
  echo "$!"
} >"$1.partial"
mv "$1.partial" "$1"
until [[ -e "$2" ]]; do sleep 0.2; done
exit "$3"
PROBE
chmod +x "${tmp_dir}/probe"

wait_for() {
  local waited=0
  until [[ -e "$1" ]]; do
    [[ "${waited}" -lt "${WAIT_SECONDS}" ]] || fail "the run did not write $1"
    sleep 1
    waited=$((waited + 1))
  done
}

# Prints the container, folder and process of a run that still exist.
left_from() {
  local container folder process
  { read -r container && read -r folder && read -r process; } <"$1"
  docker ps --all --quiet --filter "id=${container}"
  if [[ -e "${folder}" ]]; then echo "${folder}"; fi
  if kill -0 "${process}" 2>/dev/null; then echo "process ${process}"; fi
}

run="${repo_root}/scripts/with-test-services.sh"
touch "${tmp_dir}/go"

status=0
"${run}" "${tmp_dir}/probe" "${tmp_dir}/success" "${tmp_dir}/go" 0 || status=$?
[[ "${status}" -eq 0 ]] || fail "a passing command ended with ${status}"
[[ -z "$(left_from "${tmp_dir}/success")" ]] || fail "a passing run left something behind"

status=0
"${run}" "${tmp_dir}/probe" "${tmp_dir}/failure" "${tmp_dir}/go" 7 || status=$?
[[ "${status}" -eq 7 ]] || fail "a command that ended with 7 was reported as ${status}"
[[ -z "$(left_from "${tmp_dir}/failure")" ]] || fail "a failing run left something behind"

"${run}" "${tmp_dir}/probe" "${tmp_dir}/interrupted" "${tmp_dir}/never" 0 &
interrupted=$!
"${run}" "${tmp_dir}/probe" "${tmp_dir}/beside" "${tmp_dir}/later" 0 &
beside=$!
wait_for "${tmp_dir}/interrupted"
wait_for "${tmp_dir}/beside"
kill -TERM "${interrupted}"
status=0
wait "${interrupted}" || status=$?
[[ "${status}" -eq 143 ]] || fail "an interrupted run ended with ${status}"
[[ -z "$(left_from "${tmp_dir}/interrupted")" ]] || fail "an interrupted run left something behind"
[[ "$(left_from "${tmp_dir}/beside" | wc -l)" -eq 3 ]] || fail "a run removed what another run uses"
touch "${tmp_dir}/later"
wait "${beside}" || fail "the run beside an interrupted one failed"
[[ -z "$(left_from "${tmp_dir}/beside")" ]] || fail "the second run left something behind"

if "${run}" 2>/dev/null; then fail "a run without a command passed"; fi

echo "test services script checks passed"
