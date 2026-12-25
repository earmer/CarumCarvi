#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
VERSION="${1:-0.1.0}"
DIST="$ROOT/dist"
STAGE="$DIST/stage"
APP="$STAGE/CarumCarvi.app"
ARCHIVE_NAME="carumcarvi-${VERSION}-macos-arm64.tar.gz"

echo "Building stripped release binary for macos-arm64..."
cargo build --release -p carumcarvi --manifest-path "$ROOT/Cargo.toml"

BIN="$ROOT/target/release/carumcarvi"
rm -rf "$STAGE"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources" "$STAGE/licenses"

cp "$BIN" "$APP/Contents/MacOS/carumcarvi"
chmod +x "$APP/Contents/MacOS/carumcarvi"
cp "$ROOT/assets/CarumCarvi.icns" "$APP/Contents/Resources/CarumCarvi.icns"

cat > "$APP/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleExecutable</key>
  <string>carumcarvi</string>
  <key>CFBundleIconFile</key>
  <string>CarumCarvi</string>
  <key>CFBundleIdentifier</key>
  <string>com.101application.carumcarvi</string>
  <key>CFBundleName</key>
  <string>CarumCarvi</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>${VERSION}</string>
  <key>CFBundleVersion</key>
  <string>${VERSION}</string>
  <key>NSHighResolutionCapable</key>
  <true/>
</dict>
</plist>
EOF

cp "$ROOT/LICENSE" "$STAGE/LICENSE"
cp "$ROOT/NOTICE" "$STAGE/NOTICE"
cp "$ROOT/README.md" "$STAGE/README.md"
cp "$ROOT/licenses/"* "$STAGE/licenses/"

tar -C "$STAGE" -czf "$DIST/$ARCHIVE_NAME" .
(cd "$DIST" && shasum -a 256 "$ARCHIVE_NAME" > "$ARCHIVE_NAME.sha256")

BIN_BYTES=$(wc -c < "$BIN" | tr -d ' ')
APP_KB=$(du -sk "$APP" | awk '{print $1}')
ARC_BYTES=$(wc -c < "$DIST/$ARCHIVE_NAME" | tr -d ' ')
echo "=== Size report (macos-arm64) ==="
echo "Executable size: ${BIN_BYTES} bytes"
echo "App bundle size: ${APP_KB} KiB"
echo "Compressed archive: ${ARC_BYTES} bytes ($DIST/$ARCHIVE_NAME)"
cat "$DIST/$ARCHIVE_NAME.sha256"
