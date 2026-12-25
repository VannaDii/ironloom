#!/usr/bin/env bash
# Runs the workspace tests on Linux from a Mac, in a small Ubuntu 24.04 virtual machine (Lima).
# The machine has the size of a GitHub Linux runner. It is created on first use, reused afterwards, and stopped when the tests end.
# Extra arguments go to cargo test. Remove the machine with: limactl delete ironloom-tests
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
MACHINE="ironloom-tests"

if ! limactl list --quiet | grep -qx "${MACHINE}"; then
  limactl create --tty=false --name="${MACHINE}" --mount-none --containerd=none \
    --cpus=4 --memory=16 --disk=60 template:ubuntu-24.04
fi
if [[ "$(limactl list --format '{{.Status}}' "${MACHINE}")" == "Running" ]]; then
  echo "${MACHINE} is already running, so another test run may be using it. If none is, run: limactl stop ${MACHINE}" >&2
  exit 1
fi
trap 'limactl stop "${MACHINE}"' EXIT
limactl start --tty=false "${MACHINE}"

# The machine sees a copy of the source, never the working folder itself.
(cd "${ROOT_DIR}" && git ls-files -z --cached --others --exclude-standard \
  | while IFS= read -r -d '' file; do [[ ! -e "${file}" ]] || printf '%s\0' "${file}"; done \
  | COPYFILE_DISABLE=1 tar --null --no-xattrs -cf - -T -) \
  | limactl shell --workdir=/ "${MACHINE}" bash -c \
    'rm -rf ~/ironloom && mkdir ~/ironloom && tar -xf - -C ~/ironloom'

limactl shell --workdir=/ "${MACHINE}" bash -c '
  set -euo pipefail
  cd ~/ironloom
  scripts/linux-test-setup.sh
  sudo apt-get install -y -qq build-essential curl docker.io docker-compose-v2 git pkg-config >/dev/null
  # Lets the tests, which run as a normal user, start their services in this machine.
  sudo chown "$(id -un)" /run/docker.sock
  export PATH="${HOME}/.cargo/bin:${PATH}" CARGO_TARGET_DIR="${HOME}/target"
  if ! command -v rustup >/dev/null; then
    curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain none
  fi
  rustup toolchain install
  # The engine has half-precision ARM code that a build without this flag refuses.
  if [[ "$(uname -m)" == "aarch64" ]]; then
    export RUSTFLAGS="-C target-feature=+fp16"
  fi
  scripts/with-test-services.sh scripts/linux-test-scope.sh cargo test --workspace --all-features --locked "$@"
' bash "$@"
