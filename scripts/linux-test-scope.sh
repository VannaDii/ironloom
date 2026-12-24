#!/usr/bin/env bash
# Runs a command as a normal user inside its own delegated cgroup, with the command root the
# sandbox tests need. Usage: scripts/linux-test-scope.sh <command> [arguments...]
set -euo pipefail

INSIDE="--inside-scope"

if [[ "${1:-}" == "${INSIDE}" ]]; then
  shift
  scope="/sys/fs/cgroup$(sed -n 's/^0:://p' /proc/self/cgroup)"
  export IRONLOOM_COMMAND_CGROUP_ROOT="${scope}/commands"
  mkdir "${IRONLOOM_COMMAND_CGROUP_ROOT}"
  echo "Running as $(id -un) (uid $(id -u)) in ${scope}"
  exec "$@"
fi

if [[ $# -eq 0 ]]; then
  echo "usage: scripts/linux-test-scope.sh <command> [arguments...]" >&2
  exit 2
fi
if [[ "$(id -u)" -eq 0 ]]; then
  echo "sandbox tests must run as a normal user, not root" >&2
  exit 1
fi

export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
exec systemd-run --user --scope --quiet -p Delegate=yes -- bash "${BASH_SOURCE[0]}" "${INSIDE}" "$@"
