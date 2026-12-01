#!/usr/bin/env bash
# Builds the release app into a signed Hush.app (macOS): Info.plist, the icon compiled from
# core/desktop/AppIcon.icon, the hardened runtime with the microphone (calls) and Contacts (photos)
# allowed. Signed with
# the owner's Apple Development identity (team 95KQ82C586) when it is in the keychain, which then
# trusts every rebuild; else ad-hoc. Built in a .noindex folder, which Spotlight skips, and
# unregistered from LaunchServices: the Dock and Spotlight open only the installed copy (until this
# one is opened).
# Usage: scripts/bundle.sh [--install]   (make bundle; make install also puts it in /Applications)
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
APP="$ROOT/core/target/bundle.noindex/Hush.app"
TEAM=95KQ82C586
# GPUI's Metal shaders are built for macOS 12 (gpui-pre-apple's build.rs)
MIN_MACOS=12.0
LSREGISTER=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister
[ "$(uname)" = Darwin ] || { echo "✗ Hush.app is built on macOS only" >&2; exit 1; }

(cd "$ROOT/core" && cargo build --release --locked -p hush-desktop)
# the release's (`make publish` sets it; the app's About shows it too), else Cargo's
version=${HUSH_VERSION:-$(cd "$ROOT/core" && cargo pkgid -p hush-desktop)}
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
	<key>NSMicrophoneUsageDescription</key>
	<string>Hush uses the microphone for voice calls.</string>
	<key>NSContactsUsageDescription</key>
	<string>Hush shows your contacts' photos in chats that have no picture of their own.</string>
</dict>
</plist>
EOF

# Assets.car (macOS 26's layered icon) and AppIcon.icns (earlier systems'), and the keys naming them
partial=$(mktemp) entitlements=$(mktemp)
trap 'rm -f "$partial" "$entitlements"' EXIT
out=$(xcrun actool "$ROOT/core/desktop/AppIcon.icon" --compile "$APP/Contents/Resources" --platform macosx \
  --minimum-deployment-target "$MIN_MACOS" --app-icon AppIcon --output-partial-info-plist "$partial" \
  --output-format human-readable-text --errors --warnings) || { echo "$out" >&2; exit 1; }
if grep -q 'actool\.\(errors\|warnings\)' <<<"$out"; then echo "$out" >&2; fi
# it can fail without a word and exit 0 (a malformed icon.json): what it made is the test
for f in Assets.car AppIcon.icns; do
  [ -s "$APP/Contents/Resources/$f" ] || { echo "✗ actool made no $f from AppIcon.icon" >&2; exit 1; }
done
/usr/libexec/PlistBuddy -c "Merge $partial" "$APP/Contents/Info.plist" >/dev/null
plutil -lint -s "$APP/Contents/Info.plist"

# The team's Apple Development identity, by its certificate's OU (the name shows a member id)
identity=- signer=ad-hoc
identities=$(security find-identity -p codesigning -v)
while read -r hash name; do
  subject=$(security find-certificate -c "$name" -p | openssl x509 -noout -subject)
  if grep -q "OU *= *$TEAM" <<<"$subject"; then
    identity=$hash signer=$name
    break
  fi
done < <(sed -n 's/^ *[0-9]*) \([0-9A-F]\{40\}\) "\(Apple Development: .*\)"$/\1 \2/p' <<<"$identities")
if [ "$identity" = - ]; then
  echo "⚠ no valid Apple Development identity of team $TEAM in the keychain (security find-identity" >&2
  echo "  -p codesigning lists them): signed ad-hoc. The keychain trusts this build only: Hush asks" >&2
  echo "  for its key again after every rebuild (Always Allow)." >&2
fi
# only what the hardened runtime would otherwise deny: the microphone, for voice calls (no camera:
# calls are voice only; RingRTC needs no JIT, unsigned memory or outside libraries), and Contacts,
# for the photos of chats without a picture
cat >"$entitlements" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>com.apple.security.device.audio-input</key>
	<true/>
	<key>com.apple.security.personal-information.addressbook</key>
	<true/>
</dict>
</plist>
EOF
codesign --force --sign "$identity" --options runtime --entitlements "$entitlements" --timestamp=none "$APP"
codesign --verify --strict --deep -vv "$APP"
# -10814: this copy isn't registered, the usual case
out=$("$LSREGISTER" -u "$APP" 2>&1) || [[ $out == *-10814* ]] || echo "⚠ LaunchServices still lists $APP: $out" >&2
echo "✓ $APP ($version, signed $signer)"

if [ "${1:-}" = --install ]; then
  # copied whole before the installed one goes (the disk has filled up before)
  rm -rf /Applications/Hush.app.new
  ditto "$APP" /Applications/Hush.app.new
  rm -rf /Applications/Hush.app
  mv /Applications/Hush.app.new /Applications/Hush.app
  "$LSREGISTER" -f /Applications/Hush.app
  echo "✓ installed /Applications/Hush.app"
fi
