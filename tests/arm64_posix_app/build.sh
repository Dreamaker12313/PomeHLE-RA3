#!/bin/sh
# Build the iOS ARM64 posix_memalign / pthread / mach-time test app using the
# real iOS SDK, leaving libSystem imports to be bound by PomeHLE's HLE.
set -eu
cd "$(dirname "$0")"
SDK=$(xcrun --sdk iphoneos --show-sdk-path)
OUT=build/PosixTestApp.app
rm -rf build
mkdir -p "$OUT"
xcrun --sdk iphoneos clang \
    -arch arm64 \
    -miphoneos-version-min=11.0 \
    -isysroot "$SDK" \
    -O0 \
    -Wl,-undefined,dynamic_lookup \
    -Wl,-no_fixup_chains \
    -o "$OUT/PosixTestApp" \
    main.c
cp Info.plist "$OUT/Info.plist"
echo "built $OUT"
