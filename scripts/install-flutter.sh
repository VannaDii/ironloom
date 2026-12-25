#!/usr/bin/env bash
# Installs the exact Flutter revision on a GitHub runner and puts it on the PATH of later steps.
set -euo pipefail

: "${FLUTTER_VERSION:?}" "${FLUTTER_REVISION:?}" "${RUNNER_TEMP:?}" "${GITHUB_PATH:?}"
flutter_dir="${RUNNER_TEMP}/flutter"

git clone -q --depth 1 --branch "${FLUTTER_VERSION}" https://github.com/flutter/flutter.git "${flutter_dir}"
actual="$(git -C "${flutter_dir}" rev-parse HEAD)"
if [[ "${actual}" != "${FLUTTER_REVISION}" ]]; then
  echo "Flutter ${FLUTTER_VERSION} is ${actual}, expected ${FLUTTER_REVISION}" >&2
  exit 1
fi
echo "${flutter_dir}/bin" >>"${GITHUB_PATH}"
