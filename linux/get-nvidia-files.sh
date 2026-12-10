#!/usr/bin/env bash
# One-time: fetch NVIDIA's official Streamline SDK and DLSS release DLLs next to bandaid.exe.
# Needs gh (authenticated) and unzip. Target: dir of BANDAID_EXE, default <repo>/target/x86_64-pc-windows-msvc/release.
set -euo pipefail
REPO="$(cd "$(dirname "$0")/.." && pwd)"
EXE="${BANDAID_EXE:-$REPO/target/x86_64-pc-windows-msvc/release/bandaid.exe}"
REL="$(dirname "$EXE")"
[ -f "$EXE" ] || { echo "no $EXE: build bandaid first (or set BANDAID_EXE)"; exit 1; }
WORK="$(mktemp -d "${TMPDIR:-/tmp}/bandaid-nvidia.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT

# Streamline v2.14.16: the x64 SDK zip (not the aarch64 / arm64ec ones).
SL_TAG=v2.14.16
SL_ASSET=streamline-sdk-v2.14.16.zip
mkdir -p "$WORK/sl/zip" "$WORK/sl/x" "$REL/streamline"
gh release download "$SL_TAG" -R NVIDIA-RTX/Streamline -p "$SL_ASSET" -D "$WORK/sl/zip"
unzip -q "$WORK/sl/zip/$SL_ASSET" -d "$WORK/sl/x"
# Production x64 DLLs only: bin/x64/sl.*.dll, not development or debug builds.
mapfile -t SL_DLLS < <(find "$WORK/sl/x" -path '*/bin/x64/sl.*.dll' ! -ipath '*development*' ! -ipath '*debug*' | sort)
[ "${#SL_DLLS[@]}" -gt 0 ] || { echo "no production sl.*.dll in $SL_ASSET"; exit 1; }
cp -f "${SL_DLLS[@]}" "$REL/streamline/"
# Streamline also ships NVIDIA's DLSS models: frame generation (nvngx_dlssg.dll) and ray
# reconstruction (nvngx_dlssd.dll); the DLSS release itself has only nvngx_dlss.dll. Streamline's
# frame-gen plugin loads them from its own folder; bandaid's LARP_DLSS_PATH folder gets a copy too.
mkdir -p "$REL/dlss"
for dll in nvngx_dlssg.dll nvngx_dlssd.dll; do
  f=$(find "$WORK/sl/x" -path "*/bin/x64/$dll" ! -ipath "*development*" ! -ipath "*debug*" | head -1)
  if [ -n "$f" ]; then cp -f "$f" "$REL/streamline/" && cp -f "$f" "$REL/dlss/"; else echo "warning: $dll not in Streamline SDK"; fi
done
[ -f "$REL/streamline/sl.interposer.dll" ] || { echo "sl.interposer.dll missing after copy"; exit 1; }

# DLSS: latest NVIDIA/DLSS release, the Windows demo zip (carries the release DLLs).
DLSS_TAG="$(gh release view -R NVIDIA/DLSS --json tagName -q .tagName)"
DLSS_ASSET=ngx_dlss_demo_windows.zip
mkdir -p "$WORK/dlss/zip" "$WORK/dlss/x" "$REL/dlss"
gh release download "$DLSS_TAG" -R NVIDIA/DLSS -p "$DLSS_ASSET" -D "$WORK/dlss/zip"
unzip -q "$WORK/dlss/zip/$DLSS_ASSET" -d "$WORK/dlss/x"
# The release carries nvngx_dlss.dll only; frame generation (nvngx_dlssg.dll) and ray reconstruction
# (nvngx_dlssd.dll) are copied if a release has them, and reported missing otherwise.
for dll in nvngx_dlss.dll nvngx_dlssg.dll nvngx_dlssd.dll; do
  src="$(find "$WORK/dlss/x" -iname "$dll" ! -ipath '*development*' | sort | head -n1)"
  if [ -z "$src" ]; then
    [ "$dll" = nvngx_dlss.dll ] && { echo "nvngx_dlss.dll not in $DLSS_ASSET"; exit 1; }
    echo "missing in $DLSS_ASSET: $dll"
    continue
  fi
  cp -f "$src" "$REL/dlss/$dll"
done

echo "Streamline release: $SL_TAG ($SL_ASSET)"
(cd "$REL/streamline" && sha256sum sl.*.dll)
echo "DLSS release: $DLSS_TAG ($DLSS_ASSET)"
(cd "$REL/dlss" && sha256sum nvngx_dlss*.dll)
