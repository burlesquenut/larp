#!/usr/bin/env bash
# Usage: scripts/linux/build.sh [--accept-ms-license] [--rebuild] [-- cargo args...]
#
# Cross-compiles bandaid.exe for Windows from Linux inside a container (podman, else docker).
# First run downloads the Windows SDK/CRT with xwin: needs --accept-ms-license (Microsoft's license).
# Outputs: <repo>/target/x86_64-pc-windows-msvc/release/bandaid.exe and target/shader-replace/.
set -euo pipefail

usage() { echo "usage: $0 [--accept-ms-license] [--rebuild] [-- cargo args...]" >&2; exit 2; }

ACCEPT_LICENSE=0
REBUILD=0
while [ $# -gt 0 ]; do
    case "$1" in
        --accept-ms-license) ACCEPT_LICENSE=1; shift ;;
        --rebuild) REBUILD=1; shift ;;
        -h|--help) usage ;;
        --) shift; break ;;
        *) break ;;
    esac
done

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$HERE/../.." && pwd)"
WORK="$REPO/.linux-build"
IMAGE=bandaid-build

if command -v podman >/dev/null 2>&1; then
    ENGINE=podman
    SEL_RW=":Z"       # SELinux relabel; podman only
    SEL_RO=":ro,Z"
elif command -v docker >/dev/null 2>&1; then
    ENGINE=docker
    SEL_RW=""
    SEL_RO=":ro"
else
    echo "build.sh: neither podman nor docker found" >&2
    exit 1
fi

mkdir -p "$WORK" "$WORK/cargo-registry"

if [ "$REBUILD" = 1 ] || ! "$ENGINE" image inspect "$IMAGE" >/dev/null 2>&1; then
    "$ENGINE" build -t "$IMAGE" -f "$HERE/Containerfile" "$HERE"
fi

# Windows SDK and CRT, once (xwin splats them into .linux-build/msvc).
if [ ! -d "$WORK/msvc/VC" ]; then
    if [ "$ACCEPT_LICENSE" != 1 ]; then
        echo "build.sh: the Windows SDK is not present yet. xwin downloads Microsoft's Visual C++ tools" >&2
        echo "and Windows SDK; you must accept Microsoft's license. Re-run with --accept-ms-license." >&2
        exit 1
    fi
    mkdir -p "$WORK/xwin-cache" "$WORK/msvc"
    "$ENGINE" run --rm \
        -v "$WORK:/work$SEL_RW" \
        "$IMAGE" \
        xwin --accept-license --arch x86_64 --cache-dir /work/xwin-cache splat \
            --use-winsysroot-style --preserve-ms-arch-notation --output /work/msvc
fi

# dxc: the Linux build named by DXC, else Microsoft's official Linux release from GitHub.
DXC_MOUNT=()
if [ -n "${DXC:-}" ]; then
    DXC_DIR="$(cd "$(dirname "$DXC")" && pwd)"
    DXC_BIN="$(basename "$DXC")"
    DXC_ROOT="$(cd "$DXC_DIR/.." && pwd)"
    mkdir -p "$WORK/dxc"
    printf '#!/bin/sh\nLD_LIBRARY_PATH=/dxc/lib exec /dxc/bin/%s "$@"\n' "$DXC_BIN" > "$WORK/dxc/dxc.sh"
    DXC_MOUNT=(-v "$DXC_ROOT:/dxc$SEL_RO")
    chmod +x "$WORK/dxc/dxc.sh"
else
    if [ ! -x "$WORK/dxc/bin/dxc" ]; then
        mkdir -p "$WORK/dxc"
        URL="$(curl -fsSL -H 'Accept: application/vnd.github+json' \
            https://api.github.com/repos/microsoft/DirectXShaderCompiler/releases/latest \
            | python3 -c 'import json,sys
for a in json.load(sys.stdin)["assets"]:
    # Microsoft spells the arch both x86_64 and x86_x64 across releases.
    if a["name"].startswith("linux_dxc_") and a["name"].endswith(".tar.gz") and "x86" in a["name"]:
        print(a["browser_download_url"]); break')"
        if [ -z "$URL" ]; then
            echo "build.sh: no linux_dxc_*.x86_64.tar.gz asset in the latest DirectXShaderCompiler release" >&2
            exit 1
        fi
        curl -fsSL "$URL" -o "$WORK/dxc.tar.gz"
        tar -xzf "$WORK/dxc.tar.gz" -C "$WORK/dxc"
        rm -f "$WORK/dxc.tar.gz"
    fi
    printf '#!/bin/sh\nLD_LIBRARY_PATH=/dxc/lib exec /dxc/bin/dxc "$@"\n' > "$WORK/dxc/dxc.sh"
    chmod +x "$WORK/dxc/dxc.sh"
    DXC_MOUNT=(-v "$WORK/dxc:/dxc$SEL_RO")
fi

MEM_ARGS=()
if [ -n "${BANDAID_BUILD_MEM:-}" ]; then
    MEM_ARGS=(--memory "$BANDAID_BUILD_MEM")
fi

# No CARGO_TARGET_DIR: build.rs writes shaders to <repo>/target/shader-replace.
"$ENGINE" run --rm "${MEM_ARGS[@]}" \
    -v "$REPO:/src$SEL_RW" \
    -v "$WORK/msvc:/msvc$SEL_RO" \
    "${DXC_MOUNT[@]}" \
    -v "$WORK/cargo-registry:/opt/cargo/registry$SEL_RW" \
    -e DXC=/dxc/dxc.sh \
    -e CARGO_BUILD_TARGET=x86_64-pc-windows-msvc \
    -e CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER=lld-link \
    -e "CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS=-C target-cpu=x86-64-v3 -Clink-arg=/winsysroot:/msvc" \
    -e CC_x86_64_pc_windows_msvc=clang-cl \
    -e CXX_x86_64_pc_windows_msvc=clang-cl \
    -e AR_x86_64_pc_windows_msvc=llvm-lib \
    -e "CFLAGS_x86_64_pc_windows_msvc=--target=x86_64-pc-windows-msvc -Wno-unused-command-line-argument -fuse-ld=lld-link -winsysroot /msvc" \
    -e "CXXFLAGS_x86_64_pc_windows_msvc=--target=x86_64-pc-windows-msvc -Wno-unused-command-line-argument -fuse-ld=lld-link -winsysroot /msvc" \
    -w /src \
    "$IMAGE" \
    cargo build --locked --release -p larp "$@"

EXE="$REPO/target/x86_64-pc-windows-msvc/release/bandaid.exe"
DXIL_COUNT="$(find "$REPO/target/shader-replace" -name '*.dxil' 2>/dev/null | wc -l | tr -d ' ')"
echo "exe: $EXE"
echo "dxil: $DXIL_COUNT files in $REPO/target/shader-replace"
