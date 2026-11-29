#!/usr/bin/env bash
# Builds the release app into a signed Hush.app (macOS): Info.plist, the icon compiled from
# core/desktop/AppIcon.icon, the hardened runtime. Signed with the owner's Apple Development
# identity (team 95KQ82C586) when it is in the keychain, which then trusts every rebuild; else
# ad-hoc. Built in a .noindex folder, which Spotlight skips, and unregistered from LaunchServices:
# the Dock and Spotlight open only the installed copy.
# Usage: scripts/bundle.sh [--install]   (make bundle; make install also puts it in /Applications)
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
APP="$ROOT/core/target/bundle.noindex/Hush.app"
TEAM=95KQ82C586
# GPUI's Metal shaders are built for macOS 12 (gpui-pre-apple's build.rs)
MIN_MACOS=12.0
LSREGISTER=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister
[ "$(uname)" = Darwin ] || { echo "✗ Hush.app is built on macOS only" >&2; exit 1; }

(cd "$ROOT/core" && cargo build --release -p hush-desktop)
version=$(cd "$ROOT/core" && cargo pkgid -p hush-desktop)
version=${version##*[#@]}

rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$ROOT/core/target/release/hush" "$APP/Contents/MacOS/hush"
cat >"$APP/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleDisplayName</key>
	<string>Hush</string>
	<key>CFBundleExecutable</key>
	<string>hush</string>
	<key>CFBundleIdentifier</key>
	<string>dev.pitis.hush</string>
	<key>CFBundleInfoDictionaryVersion</key>
	<string>6.0</string>
	<key>CFBundleName</key>
	<string>Hush</string>
	<key>CFBundlePackageType</key>
	<string>APPL</string>
	<key>CFBundleShortVersionString</key>
	<string>$version</string>
	<key>CFBundleVersion</key>
	<string>$version</string>
	<key>LSApplicationCategoryType</key>
	<string>public.app-category.social-networking</string>
	<key>LSMinimumSystemVersion</key>
	<string>$MIN_MACOS</string>
	<key>NSHighResolutionCapable</key>
	<true/>
</dict>
</plist>
EOF

# Assets.car (macOS 26's layered icon) and AppIcon.icns (earlier systems'), and the keys naming them
partial=$(mktemp)
trap 'rm -f "$partial"' EXIT
xcrun actool "$ROOT/core/desktop/AppIcon.icon" --compile "$APP/Contents/Resources" --platform macosx \
  --minimum-deployment-target "$MIN_MACOS" --app-icon AppIcon --output-partial-info-plist "$partial" \
  --output-format human-readable-text --errors --warnings >/dev/null
/usr/libexec/PlistBuddy -c "Merge $partial" "$APP/Contents/Info.plist" >/dev/null
# actool reports a failure in its output but exits 0
for f in Assets.car AppIcon.icns; do
  [ -s "$APP/Contents/Resources/$f" ] || { echo "✗ actool made no $f from AppIcon.icon" >&2; exit 1; }
done
plutil -lint -s "$APP/Contents/Info.plist"

# The team's Apple Development identity, by its certificate's OU (the name shows a member id)
identity=- signer=ad-hoc
while read -r hash name; do
  if security find-certificate -c "$name" -p | openssl x509 -noout -subject | grep -q "OU *= *$TEAM"; then
    identity=$hash signer=$name
    break
  fi
done < <(security find-identity -p codesigning -v | sed -n 's/^ *[0-9]*) \([0-9A-F]\{40\}\) "\(Apple Development: .*\)"$/\1 \2/p')
if [ "$identity" = - ]; then
  echo "⚠ no Apple Development identity of team $TEAM in the keychain: signed ad-hoc. The keychain" >&2
  echo "  trusts this build only: Hush asks for its key again after every rebuild (Always Allow)." >&2
fi
codesign --force --sign "$identity" --options runtime --timestamp=none "$APP"
codesign --verify --strict --deep -vv "$APP"
# fails (-10814) for a copy that isn't registered, the usual case
"$LSREGISTER" -u "$APP" 2>/dev/null || true
echo "✓ $APP ($version, signed $signer)"

if [ "${1:-}" = --install ]; then
  rm -rf /Applications/Hush.app
  ditto "$APP" /Applications/Hush.app
  "$LSREGISTER" -f /Applications/Hush.app
  echo "✓ installed /Applications/Hush.app"
fi
