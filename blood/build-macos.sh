#!/bin/bash
# Build an ad-hoc signed local app. No installation or release packaging.
set -euo pipefail
cd "$(dirname "$0")"
./setup.sh
(cd app && blood build -o nightcap-blood)
bundle=".blood/Nightcap Blood.app"
mkdir -p "$bundle/Contents/MacOS"
cp app/nightcap-blood "$bundle/Contents/MacOS/nightcap-blood"
cat > "$bundle/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key><string>com.Nightcap.Blood</string>
    <key>CFBundleExecutable</key><string>nightcap-blood</string>
    <key>CFBundleName</key><string>Nightcap Blood</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>NSHighResolutionCapable</key><true/>
    <key>NSAppleEventsUsageDescription</key>
    <string>Nightcap uses System Events to request shutdown when you choose Shut Down.</string>
</dict>
</plist>
PLIST
codesign --force --sign - "$bundle"
codesign --verify --strict "$bundle"
echo "Built $bundle"
