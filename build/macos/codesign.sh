#!/bin/bash
# Code signing script for the Ace-Music-Maker macOS application.
# Borrowed from audiohacking/h3-ws (build/macos), ported from AceForge.
# Default identity "-" = ad-hoc signing (no Apple Developer ID required).
# Prevents the "app is damaged" Gatekeeper quarantine failure.
#
# Usage: ./build/macos/codesign.sh path/to/App.app
# Set MACOS_SIGNING_IDENTITY to a Developer ID identity for real signing
# (adds --timestamp; pair with notarization for distribution beyond local use).

set -euo pipefail

APP_PATH="${1:?usage: codesign.sh path/to/App.app}"
SIGNING_IDENTITY="${MACOS_SIGNING_IDENTITY:--}"
ENTITLEMENTS_PATH="build/macos/entitlements.plist"

echo "=================================================="
echo "Ace-Music-Maker macOS Code Signing"
echo "=================================================="
echo "App path: $APP_PATH"
echo "Signing identity: $SIGNING_IDENTITY"
echo "Entitlements: $ENTITLEMENTS_PATH"
echo ""

if [ ! -d "$APP_PATH" ]; then
    echo "Error: App bundle not found at $APP_PATH"
    exit 1
fi

if [ ! -f "$ENTITLEMENTS_PATH" ]; then
    echo "Error: Entitlements file not found at $ENTITLEMENTS_PATH"
    exit 1
fi

sign_binary() {
    local target="$1"
    echo "Signing: $target"
    local cmd
    if [ "$SIGNING_IDENTITY" = "-" ]; then
        cmd=(
            xcrun codesign
            --sign "$SIGNING_IDENTITY"
            --force
            --options runtime
            --entitlements "$ENTITLEMENTS_PATH"
            --deep
            "$target"
        )
    else
        cmd=(
            xcrun codesign
            --sign "$SIGNING_IDENTITY"
            --force
            --options runtime
            --entitlements "$ENTITLEMENTS_PATH"
            --deep
            --timestamp
            "$target"
        )
    fi
    if "${cmd[@]}"; then
        echo "OK: $target"
        return 0
    fi
    echo "FAIL: $target"
    return 1
}

echo "Step 1: Signing frameworks and libraries..."
find "$APP_PATH/Contents" -type f \( -name "*.dylib" -o -name "*.so" \) -print0 | while IFS= read -r -d '' lib; do
    sign_binary "$lib" || true
done

if [ -d "$APP_PATH/Contents/Frameworks" ]; then
    find "$APP_PATH/Contents/Frameworks" -type f -perm -111 -print0 | while IFS= read -r -d '' binary; do
        sign_binary "$binary" || true
    done
done

echo ""
echo "Step 2: Signing main executables (the app and the daemon sidecar)..."
for exe in "$APP_PATH/Contents/MacOS"/*; do
    if [ -f "$exe" ] && [ -x "$exe" ]; then
        sign_binary "$exe"
    fi
done

echo ""
echo "Step 3: Signing the app bundle..."
if sign_binary "$APP_PATH"; then
    echo ""
    echo "=================================================="
    echo "Code signing completed"
    echo "=================================================="
    xcrun codesign --verify --deep --strict --verbose=2 "$APP_PATH" 2>&1 || true
    xcrun codesign -dv --verbose=4 "$APP_PATH" 2>&1 || true
    exit 0
fi

echo "Code signing failed"
exit 1