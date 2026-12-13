#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
APP_NAME="VibeBar"
APP_BUNDLE="${ROOT_DIR}/dist/${APP_NAME}.app"
BIN_PATH="${ROOT_DIR}/src-tauri/target/release/vibebar"
APP_VERSION="$(python3 -c 'import json, sys; print(json.load(open(sys.argv[1]))["version"])' "${ROOT_DIR}/src-tauri/tauri.conf.json")"

# Always run cargo build --release so Rust/UI edits are never skipped with a stale binary.
(cd "${ROOT_DIR}/src-tauri" && cargo build --release)

rm -rf "${APP_BUNDLE}"
mkdir -p "${APP_BUNDLE}/Contents/MacOS" "${APP_BUNDLE}/Contents/Resources"

cp "${BIN_PATH}" "${APP_BUNDLE}/Contents/MacOS/vibebar"
chmod +x "${APP_BUNDLE}/Contents/MacOS/vibebar"
cp "${ROOT_DIR}/src-tauri/icons/icon.icns" "${APP_BUNDLE}/Contents/Resources/icon.icns"

cat > "${APP_BUNDLE}/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>en</string>
  <key>CFBundleDisplayName</key>
  <string>VibeBar</string>
  <key>CFBundleExecutable</key>
  <string>vibebar</string>
  <key>CFBundleIconFile</key>
  <string>icon.icns</string>
  <key>CFBundleIdentifier</key>
  <string>io.github.vibebar.desktop</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>VibeBar</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>${APP_VERSION}</string>
  <key>CFBundleVersion</key>
  <string>${APP_VERSION}</string>
  <key>LSMinimumSystemVersion</key>
  <string>11.0</string>
  <key>LSUIElement</key>
  <false/>
  <key>NSHighResolutionCapable</key>
  <true/>
</dict>
</plist>
PLIST

SIGN_IDENTITY="${MACOS_SIGN_IDENTITY:-}"
if [ "${1:-}" = "--sign" ]; then
  if [ -z "${SIGN_IDENTITY}" ]; then
    SIGN_IDENTITY="$(
      security find-identity -v -p codesigning 2>/dev/null \
        | grep -E '"Developer ID Application:' \
        | head -1 \
        | sed -E 's/^[^"]*"([^"]+)".*$/\1/'
    )"
  fi
  if [ -z "${SIGN_IDENTITY}" ]; then
    echo "Error: no 'Developer ID Application' certificate found in local Keychain." >&2
    exit 1
  fi
fi

if [ -n "${SIGN_IDENTITY}" ]; then
  echo "Signing with Developer ID: ${SIGN_IDENTITY}"
  codesign --force --deep --options runtime --timestamp --sign "${SIGN_IDENTITY}" "${APP_BUNDLE}"
  codesign --verify --deep --strict --verbose=2 "${APP_BUNDLE}"
else
  codesign --force --deep --sign - "${APP_BUNDLE}" 2>/dev/null || true
fi
echo "Built: ${APP_BUNDLE}"
du -sh "${APP_BUNDLE}"
