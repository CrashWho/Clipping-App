#!/usr/bin/env bash
# AppImage di Clipping: binario + librerie FFmpeg (LGPL, shared).
# Uso: build-appimage.sh <binario clipping> <cartella FFmpeg> <appimagetool> <uscita.AppImage>
# Le librerie di sistema (glibc, PipeWire, xcb, Wayland, Vulkan, libva) restano
# quelle della distro: le usano driver e desktop.
set -euo pipefail
BIN=$1 FF=$2 TOOL=$3 OUT=$4
HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/../.." && pwd)
WORK=$(mktemp -d)
AD="$WORK/Clipping.AppDir"
mkdir -p "$AD/usr/bin" "$AD/usr/lib" "$AD/usr/share/applications" \
  "$AD/usr/share/icons/hicolor/256x256/apps"
install -m 755 "$BIN" "$AD/usr/bin/clipping"
# avdevice serve solo al programma `ffmpeg`, che l'app non usa.
for lib in avcodec avfilter avformat avutil swresample swscale; do
  cp -P "$FF"/lib/lib$lib.so.* "$AD/usr/lib/"
done
install -m 644 "$HERE/clipping.desktop" "$AD/clipping.desktop"
install -m 644 "$HERE/clipping.desktop" "$AD/usr/share/applications/clipping.desktop"
install -m 644 "$ROOT/app/assets/linux/clipping.png" "$AD/clipping.png"
install -m 644 "$ROOT/app/assets/linux/clipping.png" "$AD/usr/share/icons/hicolor/256x256/apps/clipping.png"
ln -s usr/bin/clipping "$AD/AppRun"
# Il binario deve cercare FFmpeg in ../lib.
readelf -d "$AD/usr/bin/clipping" | grep -q 'ORIGIN/../lib' || { echo "manca rpath \$ORIGIN/../lib"; exit 1; }
# Tutte le librerie FFmpeg richieste (anche fra loro) devono esserci.
for lib in $(readelf -d "$AD/usr/bin/clipping" "$AD"/usr/lib/*.so.* | grep -oE 'lib(av|sw)[a-z]+\.so\.[0-9]+'); do
  [ -e "$AD/usr/lib/$lib" ] || { echo "manca $lib"; exit 1; }
done
# appimagetool è anch'esso un AppImage: senza FUSE si estrae e basta.
ARCH=x86_64 APPIMAGE_EXTRACT_AND_RUN=1 "$TOOL" --no-appstream "$AD" "$OUT"
rm -rf "$WORK"
ls -la "$OUT"
