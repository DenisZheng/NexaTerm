#!/usr/bin/env bash
set -euo pipefail

bundle_root="${1:?Expected macOS bundle root}"
expected_icon="${2:?Expected ICNS source file}"
shopt -s nullglob
images=("$bundle_root"/dmg/*.dmg)
if [[ "${#images[@]}" != 1 ]]; then
  echo "Expected exactly one DMG in $bundle_root/dmg, found ${#images[@]}." >&2
  exit 1
fi

mount_dir="$(mktemp -d)"
mounted=false
cleanup() {
  if [[ "$mounted" == true ]]; then
    hdiutil detach "$mount_dir" -quiet || return
  fi
  rmdir "$mount_dir"
}
trap cleanup EXIT
hdiutil attach -readonly -nobrowse -mountpoint "$mount_dir" "${images[0]}"
mounted=true

app="$mount_dir/NexaTerm.app"
test -f "$app/Contents/_CodeSignature/CodeResources"
icon="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIconFile' "$app/Contents/Info.plist")"
test "$icon" = icon.icns
cmp "$expected_icon" "$app/Contents/Resources/$icon"
codesign --verify --deep --strict --verbose=2 "$app"
