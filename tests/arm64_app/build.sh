#!/bin/sh
# Build the minimal ARM64 test app without chained fixups: the experimental
# dyld layer only understands LC_DYLD_INFO_ONLY.
set -eu
cd "$(dirname "$0")"
SDK=$(xcrun --sdk iphoneos --show-sdk-path)
OUT=build/TestApp.app
rm -rf build
mkdir -p "$OUT"
xcrun --sdk iphoneos clang \
    -arch arm64 \
    -miphoneos-version-min=11.0 \
    -isysroot "$SDK" \
    -fno-objc-arc \
    -fblocks \
    -framework UIKit -framework Foundation \
    -Wl,-no_fixup_chains \
    -o "$OUT/TestApp" \
    main.m
cp Info.plist "$OUT/Info.plist"
echo "built $OUT/TestApp"
