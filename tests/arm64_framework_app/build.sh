#!/bin/sh
# Build the ARM64 embedded-framework test app without chained fixups.
set -eu
cd "$(dirname "$0")"
SDK=$(xcrun --sdk iphoneos --show-sdk-path)
OUT=build/FrameworkTestApp.app
TINY="$OUT/Frameworks/Tiny.framework"
BAD="$OUT/Frameworks/Bad.framework"
rm -rf build
mkdir -p "$TINY" "$BAD"
xcrun --sdk iphoneos clang \
    -arch arm64 \
    -miphoneos-version-min=11.0 \
    -isysroot "$SDK" \
    -fno-objc-arc \
    -fblocks \
    -dynamiclib \
    -install_name @rpath/Tiny.framework/Tiny \
    -framework Foundation \
    -Wl,-no_fixup_chains \
    -o "$TINY/Tiny" \
    Tiny.m
cp Tiny-Info.plist "$TINY/Info.plist"
xcrun --sdk iphoneos clang \
    -arch arm64 \
    -miphoneos-version-min=11.0 \
    -isysroot "$SDK" \
    -fno-objc-arc \
    -fblocks \
    -framework UIKit -framework Foundation \
    -Wl,-rpath,@executable_path/Frameworks \
    -Wl,-no_fixup_chains \
    -o "$OUT/FrameworkTestApp" \
    main.m
cp Info.plist "$OUT/Info.plist"
cp Bad-Info.plist "$BAD/Info.plist"
printf 'not a mach-o executable\n' > "$BAD/Bad"
echo "built $OUT"
