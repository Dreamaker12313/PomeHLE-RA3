#!/bin/sh
# Build the iOS ARM64 dispatch-semaphore and abort ABI test apps using the
# real iOS SDK, leaving the libSystem symbols to be bound by PomeHLE's HLE.
set -eu
cd "$(dirname "$0")"
SDK=$(xcrun --sdk iphoneos --show-sdk-path)
OUT=build/DispatchTestApp.app
ABORT_OUT=build/AbortTestApp.app
rm -rf build
mkdir -p "$OUT" "$ABORT_OUT"
xcrun --sdk iphoneos clang \
    -arch arm64 \
    -miphoneos-version-min=11.0 \
    -isysroot "$SDK" \
    -O0 \
    -fblocks \
    -Wl,-undefined,dynamic_lookup \
    -Wl,-no_fixup_chains \
    -o "$OUT/DispatchTestApp" \
    main.c
cp Info.plist "$OUT/Info.plist"
xcrun --sdk iphoneos clang \
    -arch arm64 \
    -miphoneos-version-min=11.0 \
    -isysroot "$SDK" \
    -O0 \
    -Wl,-undefined,dynamic_lookup \
    -Wl,-no_fixup_chains \
    -o "$ABORT_OUT/AbortTestApp" \
    abort_main.c
cp Abort-Info.plist "$ABORT_OUT/Info.plist"
echo "built $OUT and $ABORT_OUT"
