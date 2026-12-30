#!/bin/bash
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
prefix=${1:?usage: build-ffmpeg-windows.sh <install prefix> <deps dir> [work dir]}
deps=${2:?usage: build-ffmpeg-windows.sh <install prefix> <deps dir> [work dir]}
work=${3:-}

triplet=x64-windows-static-md
vcpkg_ref=${VCPKG_REF:-2026.10.16}

export MSYS2_ARG_CONV_EXCL='*'

if ! command -v cl >/dev/null 2>&1; then
    echo "cl.exe is not on the path: run this from an environment set up with vcvars64.bat" >&2
    exit 1
fi

msvc_bin=$(dirname "$(command -v cl)")
export PATH="$msvc_bin:$PATH"
if [ ! -f "$msvc_bin/link.exe" ]; then
    echo "no link.exe beside cl.exe in $msvc_bin: repair the MSVC install" >&2
    exit 1
fi

mkdir -p "$deps" "$prefix"
deps=$(cd "$deps" && pwd)
native_deps=$(cygpath -m "$deps")

if [ ! -d "$deps/vcpkg" ]; then
    git clone --quiet https://github.com/microsoft/vcpkg.git "$deps/vcpkg"
fi
git -C "$deps/vcpkg" checkout --quiet "$vcpkg_ref"
if [ ! -f "$deps/vcpkg/vcpkg.exe" ]; then
    (cd "$deps/vcpkg" && cmd.exe /d /c bootstrap-vcpkg.bat -disableMetrics < /dev/null)
fi
if [ ! -f "$deps/vcpkg/vcpkg.exe" ]; then
    echo "vcpkg bootstrap did not produce vcpkg.exe" >&2
    exit 1
fi

mkdir -p "$deps/triplets"
{
    printf 'set(VCPKG_TARGET_ARCHITECTURE x64)\n'
    printf 'set(VCPKG_CRT_LINKAGE dynamic)\n'
    printf 'set(VCPKG_LIBRARY_LINKAGE static)\n'
    if [ -n "${VCPKG_MSVC_TOOLSET:-}" ]; then
        printf 'set(VCPKG_PLATFORM_TOOLSET_VERSION %s)\n' "$VCPKG_MSVC_TOOLSET"
    fi
} > "$deps/triplets/$triplet.cmake"

"$deps/vcpkg/vcpkg.exe" install \
    "dav1d" \
    "libxml2[core]" \
    --triplet "$triplet" \
    --overlay-triplets="$native_deps/triplets" \
    --x-install-root="$native_deps/installed"

root=$(cygpath -u "$native_deps/installed/$triplet")
export PKG_CONFIG_PATH="$root/lib/pkgconfig"
export INCLUDE="$(cygpath -w "$root/include");$(cygpath -w "$root/include/libxml2");${INCLUDE:-}"
export LIB="$(cygpath -w "$root/lib");${LIB:-}"

for pc in dav1d libxml-2.0; do
    if ! pkg-config --exists "$pc"; then
        echo "pkg-config cannot find $pc under $PKG_CONFIG_PATH" >&2
        exit 1
    fi
done

FFMPEG_TARGET_OS=windows exec "$here/build-ffmpeg.sh" "$prefix" ${work:+"$work"}
