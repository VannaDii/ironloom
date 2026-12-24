#!/usr/bin/env bash
# Prepares a Linux test machine for the command sandbox: installs bubblewrap, loads Ironloom's
# AppArmor profile, and checks that bubblewrap works while a program started directly is still refused.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PROFILE="ironloom-bwrap"

sudo apt-get update -qq
sudo apt-get install -y -qq bubblewrap apparmor >/dev/null
sudo install -m 0644 "${ROOT_DIR}/deploy/apparmor/${PROFILE}" "/etc/apparmor.d/${PROFILE}"
sudo apparmor_parser -r "/etc/apparmor.d/${PROFILE}"

if ! bwrap --unshare-user --ro-bind / / true; then
  echo "bubblewrap cannot create a user namespace with the ${PROFILE} profile loaded" >&2
  exit 1
fi
if refusal="$(LC_ALL=C unshare -U -r true 2>&1)"; then
  echo "another program can create a user namespace; the machine-wide protection is off" >&2
  exit 1
fi
if [[ "${refusal}" != *"Operation not permitted"* ]]; then
  echo "unshare failed for another reason, so the machine-wide protection is unproven: ${refusal}" >&2
  exit 1
fi
echo "bubblewrap can create user namespaces; other programs are refused when started directly"
