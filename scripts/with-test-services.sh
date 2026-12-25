#!/usr/bin/env bash
# Starts PostgreSQL for the tests, runs a command, and removes what it started, also when the
# command fails or is interrupted. Runs side by side do not share anything.
# Usage: scripts/with-test-services.sh <command> [arguments...]
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PASSWORD="ironloom-tests-only"

if [[ $# -eq 0 ]]; then
  echo "usage: scripts/with-test-services.sh <command> [arguments...]" >&2
  exit 2
fi

work="$(mktemp -d "${TMPDIR:-/tmp}/ironloom-tests.XXXXXX")"
suffix="$(basename "${work}" | tr '[:upper:]' '[:lower:]')"
command_group=""

compose() {
  docker compose --project-name "ironloom-tests-${suffix#ironloom-tests.}-$$" \
    --file "${ROOT_DIR}/tests/services/compose.yaml" "$@"
}

cleanup() {
  local status=$?
  trap '' INT TERM
  # A stopped test run can leave servers behind that its tests started.
  [[ -z "${command_group}" ]] || kill -KILL -- "-${command_group}" 2>/dev/null || true
  compose --profile program down --volumes --timeout 1 >/dev/null 2>&1 \
    || { echo "could not remove the test services" >&2; [[ "${status}" -ne 0 ]] || status=1; }
  rm -rf "${work}"
  exit "${status}"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

compose up --detach --wait --quiet-pull postgres
compose create --quiet-pull openfga
compose cp openfga:/openfga "${work}/openfga"

address="$(compose port postgres 5432)"
export IRONLOOM_TEST_DATABASE_URL="postgres://postgres:${PASSWORD}@${address}/postgres"
export IRONLOOM_TEST_OPENFGA_PROGRAM="${work}/openfga"

# Its own process group lets an interrupt end the command and everything it started.
set -m
"$@" &
command_group=$!
set +m
wait "${command_group}"
