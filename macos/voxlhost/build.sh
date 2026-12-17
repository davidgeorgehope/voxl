#!/bin/bash
# Build and sign VoxlHost.app, the stable host that holds voxl's macOS privacy grants.
# Usage: macos/voxlhost/build.sh [output dir, default ~/Applications]
# Sign with SIGN_ID (default: the Apple Development identity). Never rebuild or re-sign
# it casually: it is the app macOS remembers the Screen Recording grant for.
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
OUT=${1:-$HOME/Applications}
ID=${SIGN_ID:-9D7999546DECE1B0D46BAB09D4AE24732AA98ACC}
A="$OUT/VoxlHost.app"
mkdir -p "$A/Contents/MacOS"
cp "$HERE/Info.plist" "$A/Contents/Info.plist"
clang -O2 -Wall -Wextra -o "$A/Contents/MacOS/VoxlHost" "$HERE/VoxlHost.c"
codesign --force --options runtime --timestamp=none --identifier com.davidhope.voxlhost --sign "$ID" "$A"
codesign --verify --strict --verbose=2 "$A"
codesign -d -r- "$A" 2>&1
