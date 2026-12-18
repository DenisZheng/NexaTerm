#!/usr/bin/env bash
# 从 native/ 调用：验证本机架构、构建身份及无窗口自检，只保留文本证据。
set -euo pipefail
export LC_ALL=C

if [[ $# != 3 ]]; then
    printf 'Usage: %s <target> <release executable> <receipt path>\n' "$0" >&2
    exit 2
fi
target="$1"
binary="$2"
receipt="$3"
case "$target" in
    x86_64-unknown-linux-gnu) expected_host=Linux:x86_64 ;;
    aarch64-apple-darwin) expected_host=Darwin:arm64 ;;
    *) echo 'Unsupported platform target.' >&2; exit 2 ;;
esac
if [[ "$(uname -s):$(uname -m)" != "$expected_host" ]]; then
    echo "Native runner mismatch: expected $expected_host." >&2
    exit 2
fi
[[ -f "$binary" && -x "$binary" ]]

mkdir -p -- "$(dirname -- "$receipt")"
pending="$(mktemp "${receipt}.XXXXXX")"
trap 'rm -f -- "$pending"' EXIT
{
    printf 'commit=%s\ntarget=%s\nhost=%s\n' "$(git rev-parse HEAD)" "$target" "$expected_host"
    rustc -Vv
    cargo -V
    file "$binary"

    features="$(cargo tree --locked --target "$target" -p nexaterm-native -e features -i gpui-pre-platform)"
    printf '\nGPUI platform features:\n%s\n\n' "$features"

    if [[ "$target" == x86_64-unknown-linux-gnu ]]; then
        linux_features="$(cargo tree --locked --target "$target" -p nexaterm-native -e features -i gpui-pre-linux)"
        printf 'GPUI Linux backend features:\n%s\n\n' "$linux_features"
        grep -F 'gpui-pre-linux feature "wayland"' <<< "$linux_features" >/dev/null
        if grep -Eq 'gpui-pre-(platform|linux) feature "x11"' <<< "$features"$'\n'"$linux_features"; then
            echo 'Unexpected X11 feature in the Wayland baseline.' >&2
            exit 1
        fi
        header="$(readelf -h "$binary")"
        grep -Eq 'Class:[[:space:]]+ELF64' <<< "$header"
        grep -Eq 'Machine:[[:space:]]+Advanced Micro Devices X86-64' <<< "$header"
        cat /etc/os-release
        printf 'runner_libc=%s\n' "$(getconf GNU_LIBC_VERSION)"
        readelf -d "$binary"
        version_info="$(readelf --version-info "$binary")"
        # 仅声明动态符号需要的最高版本，不将其当作完整 OS 支持声明。
        glibc="$(grep -Eo 'GLIBC_[0-9]+(\.[0-9]+)+' <<< "$version_info" | sort -Vu | tail -n 1)"
        [[ -n "$glibc" ]]
        printf 'max_required_glibc_symbol=%s\n' "$glibc"
    else
        [[ "$(lipo -archs "$binary")" == arm64 ]]
        sw_vers
        xcodebuild -version
        printf 'runner_macos_sdk=%s\n' "$(xcrun --sdk macosx --show-sdk-version)"
        otool -L "$binary"
        load_commands="$(otool -l -arch arm64 "$binary")"
        grep -F 'cmd LC_BUILD_VERSION' <<< "$load_commands" >/dev/null
        grep -A 5 -F 'cmd LC_BUILD_VERSION' <<< "$load_commands"
    fi

    python3 -B - "$binary" <<'PY'
import hashlib
import os
from pathlib import Path
import subprocess
import sys

exe = Path(sys.argv[1]).resolve(strict=True)
with exe.open("rb") as source:
    print("sha256=" + hashlib.file_digest(source, "sha256").hexdigest(), flush=True)
env = os.environ.copy()
for key in ("DISPLAY", "WAYLAND_DISPLAY"):
    env.pop(key, None)
subprocess.run([str(exe), "--self-test"], env=env, check=True, timeout=30)
print("headless_self_test=pass\ngui_acceptance=not_run")
PY
} > "$pending"
mv -f -- "$pending" "$receipt"
cat -- "$receipt"
