#!/bin/sh
set -e

# Bundles the PomeHLE executable with the basic set of files needed for
# PomeHLE to run (the same ones found in the macOS .app bundle or Android APK).
# This does not prepare a full release.

if [[ $# == 1 ]]; then
    PATH_TO_BINARY="$1"
    shift

    rm -rf PomeHLE_windows_bundle
    mkdir PomeHLE_windows_bundle
    cp $PATH_TO_BINARY PomeHLE_windows_bundle/
    cp -r ../PomeHLE_dylibs PomeHLE_windows_bundle/
    cp -r ../PomeHLE_default_options.txt PomeHLE_windows_bundle/
else
    echo "Incorrect usage."
    exit 1
fi
