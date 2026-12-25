#!/usr/bin/env bash
# Makes sure Xcode's Metal compiler is there, because the local engine needs it. Some CI images
# come without it. Fails when it is still missing after Apple's own download.
set -euo pipefail

xcrun metal --version || {
  xcodebuild -downloadComponent MetalToolchain
  xcrun metal --version
}
