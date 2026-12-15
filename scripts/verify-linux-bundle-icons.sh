#!/usr/bin/env bash
set -Eeuo pipefail
trap 'echo "Linux bundle check failed at line $LINENO: $BASH_COMMAND" >&2' ERR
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
echo "Extracting DEB payload"
dpkg-deb -x "${debs[0]}" "$tmp/deb"
echo "Extracting RPM payload"
mkdir "$tmp/rpm"
# Read the RPM payload directly via libarchive; do not run RPM scriptlets.
bsdtar -xf "${rpms[0]}" -C "$tmp/rpm"

# A type-2 x86-64 AppImage appends SquashFS immediately after the ELF
# section header table. Read its offset without launching any bundled code.
echo "Extracting AppImage SquashFS payload"
offset="$(python3 - "${images[0]}" <<'PYTHON'
import os
import struct
import sys

with open(sys.argv[1], "rb") as stream:
    header = stream.read(64)
    if len(header) != 64 or header[:7] != b"\x7fELF\x02\x01\x01" or header[8:11] != b"AI\x02":
        sys.exit("Expected a little-endian ELF64 type-2 AppImage.")
    section_table = struct.unpack_from("<Q", header, 40)[0]
    entry_size, entry_count = struct.unpack_from("<HH", header, 58)
    offset = section_table + entry_size * entry_count
    if section_table < 64 or entry_size != 64 or entry_count == 0 or offset + 96 > os.fstat(stream.fileno()).st_size:
        sys.exit("Invalid AppImage section table.")
    stream.seek(offset)
    if stream.read(4) != b"hsqs":
        sys.exit("AppImage section table is not followed by a SquashFS payload.")
    print(offset)
PYTHON
)"
unsquashfs -no-progress -offset "$offset" -d "$tmp/squashfs-root" "${images[0]}" >/dev/null

for root in "$tmp/deb" "$tmp/rpm" "$tmp/squashfs-root"; do
  echo "Comparing launcher and PNGs in ${root##*/}"
  desktop="$root/usr/share/applications/NexaTerm.desktop"
  grep -Fx 'Icon=nexaterm' "$desktop"
  desktop-file-validate "$desktop"
  cmp "$source_icons/32x32.png" "$root/usr/share/icons/hicolor/32x32/apps/nexaterm.png"
  cmp "$source_icons/128x128.png" "$root/usr/share/icons/hicolor/128x128/apps/nexaterm.png"
  cmp "$source_icons/128x128@2x.png" "$root/usr/share/icons/hicolor/256x256@2/apps/nexaterm.png"
done
cmp "$source_icons/128x128.png" "$tmp/squashfs-root/.DirIcon"
