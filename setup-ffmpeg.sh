#!/usr/bin/env bash
# Downloads a static FFmpeg build (johnvansickle.com) and puts ffmpeg/ffprobe
# where Tauri expects them, so they're bundled into the Linux packages.
# Run once:  ./setup-ffmpeg.sh
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
bin="$here/src-tauri/binaries"

triple="$(rustc -vV | sed -n 's/^host: //p')"
case "$triple" in
    x86_64-*-linux-*)  arch=amd64 ;;
    aarch64-*-linux-*) arch=arm64 ;;
    *) echo "No static FFmpeg build for $triple" >&2; exit 1 ;;
esac

ffmpeg="$bin/ffmpeg-$triple"
ffprobe="$bin/ffprobe-$triple"
licence="$bin/FFMPEG-LICENSE.txt"
version="$bin/FFMPEG-VERSION.txt"

if [[ -x $ffmpeg && -x $ffprobe && -f $licence && -f $version ]]; then
    echo 'FFmpeg is already in place.'
    exit 0
fi

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
url="https://johnvansickle.com/ffmpeg/releases/ffmpeg-release-$arch-static.tar.xz"

echo 'Downloading FFmpeg (about 40 MB)...'
curl -fL --progress-bar -o "$tmp/ffmpeg.tar.xz" "$url"
curl -fsSL -o "$tmp/ffmpeg.tar.xz.md5" "$url.md5"
(cd "$tmp" && echo "$(cut -d' ' -f1 ffmpeg.tar.xz.md5)  ffmpeg.tar.xz" | md5sum -c --quiet -)

mkdir -p "$tmp/x"
tar -xJf "$tmp/ffmpeg.tar.xz" -C "$tmp/x"
src="$(dirname "$(find "$tmp/x" -type f -name ffmpeg | head -n1)")"

mkdir -p "$bin"
install -m 755 "$src/ffmpeg" "$ffmpeg"
install -m 755 "$src/ffprobe" "$ffprobe"

# Licence text + exact version, shipped with the packages (GPL requirement)
if [[ -f $src/GPLv3.txt ]]; then
    cp "$src/GPLv3.txt" "$licence"
else
    curl -fsSL -o "$licence" https://www.gnu.org/licenses/gpl-3.0.txt
fi
{
    echo 'FFmpeg build shipped with ShotSynq:'
    echo
    "$ffmpeg" -hide_banner -version | head -n3
    echo
    echo 'Static build by John Van Sickle: https://johnvansickle.com/ffmpeg/'
    echo 'Source: https://github.com/FFmpeg/FFmpeg'
} > "$version"

echo "Done. FFmpeg is in $bin"
