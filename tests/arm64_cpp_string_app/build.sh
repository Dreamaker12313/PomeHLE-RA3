#!/bin/sh
# Build the iOS ARM64 C++ basic_string ABI test app without linking libc++.
# Out-of-line libc++ string symbols stay undefined imports so the ARM64 dyld
# layer binds them to PomeHLE's HLE trampolines, exactly like PlayFabParty.
set -eu
cd "$(dirname "$0")"
SDK=$(xcrun --sdk iphoneos --show-sdk-path)
OUT=build/StringTestApp.app
rm -rf build
mkdir -p "$OUT"
xcrun --sdk iphoneos clang++ \
    -arch arm64 \
    -miphoneos-version-min=11.0 \
    -isysroot "$SDK" \
    -std=c++17 \
    -O0 \
    -fno-exceptions \
    -fno-rtti \
    -nostdlib++ \
    -Wl,-undefined,dynamic_lookup \
    -Wl,-no_fixup_chains \
    -o "$OUT/StringTestApp" \
    main.cpp
cp Info.plist "$OUT/Info.plist"
echo "built $OUT"
