#!/usr/bin/env bash
set -euo pipefail
bundle_root="$(realpath "${1:?Expected Linux bundle root}")"
source_icons="$(realpath "${2:?Expected Linux icon source directory}")"
shopt -s nullglob
debs=("$bundle_root"/deb/*.deb)
rpms=("$bundle_root"/rpm/*.rpm)
images=("$bundle_root"/appimage/*.AppImage)
if [[ "${#debs[@]}" != 1 || "${#rpms[@]}" != 1 || "${#images[@]}" != 1 ]]; then
  echo "Expected one each of DEB, RPM and AppImage." >&2
  exit 1
fi

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
dpkg-deb -x "${debs[0]}" "$tmp/deb"
mkdir "$tmp/rpm"
(cd "$tmp/rpm"; rpm2cpio "${rpms[0]}" | cpio -idm --quiet)
# 使用镜像运行时的解包选项，不启动 NexaTerm 本身，也不需要 FUSE。
(cd "$tmp"; "${images[0]}" --appimage-extract >/dev/null)

for root in "$tmp/deb" "$tmp/rpm" "$tmp/squashfs-root"; do
  desktop="$root/usr/share/applications/NexaTerm.desktop"
  grep -Fx 'Icon=nexaterm' "$desktop"
  desktop-file-validate "$desktop"
  cmp "$source_icons/32x32.png" "$root/usr/share/icons/hicolor/32x32/apps/nexaterm.png"
  cmp "$source_icons/128x128.png" "$root/usr/share/icons/hicolor/128x128/apps/nexaterm.png"
  cmp "$source_icons/128x128@2x.png" "$root/usr/share/icons/hicolor/256x256@2/apps/nexaterm.png"
done
cmp "$source_icons/128x128.png" "$tmp/squashfs-root/.DirIcon"
