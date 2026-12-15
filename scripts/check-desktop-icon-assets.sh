#!/usr/bin/env bash
set -euo pipefail

# 在临时目录重新生成，避免门禁悄悄修复工作区里的旧资源。
output="$(mktemp -d)"
trap 'rm -rf "$output"' EXIT
pnpm exec tauri icon src-tauri/app-icon.svg --output "$output"
for icon in src-tauri/icons/*.png; do
  cmp "$icon" "$output/${icon##*/}"
done
# ICNS 各尺寸的块顺序会随生成时变化；校验完整块、忽略排序。
python3 - src-tauri/icons/icon.icns "$output/icon.icns" <<'PYTHON'
from pathlib import Path
import struct
import sys

def frames(path):
    data = Path(path).read_bytes()
    kind, size = struct.unpack_from(">4sI", data)
    if kind != b"icns" or size != len(data):
        raise ValueError(f"Invalid ICNS header: {path}")
    frames = []
    offset = 8
    while offset < size:
        _, chunk_size = struct.unpack_from(">4sI", data, offset)
        if chunk_size <= 8 or offset + chunk_size > size:
            raise ValueError(f"Invalid ICNS chunk: {path}")
        frames.append(data[offset:offset + chunk_size])
        offset += chunk_size
    if not frames:
        raise ValueError(f"No icon frames: {path}")
    return sorted(frames)

if frames(sys.argv[1]) != frames(sys.argv[2]):
    sys.exit("The tracked ICNS frames do not match the master artwork.")
PYTHON
# 这些小尺寸 Windows 图标已经过验收，保留手工调整的 ICO。
test -s src-tauri/icons/icon.ico
echo "Desktop PNG / ICNS match the master; existing Windows ICO is present."
