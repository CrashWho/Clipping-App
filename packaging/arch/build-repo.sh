#!/usr/bin/env bash
# Repo pacman di Clipping da un'AppImage già fatta: pacchetto + database.
# Uso: build-repo.sh <AppImage> <build> <nome repo> <cartella uscita>
# Con GPG_KEY_ID (chiave già importata) firma pacchetto e database.
# Serve makepkg/repo-add (Arch, o pacman-package-manager su Ubuntu).
set -euo pipefail
APP=$(realpath "$1") BUILD=$2 REPO=$3 OUT=$(realpath -m "$4")
HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/../.." && pwd)
# Versione come nell'app: <serie>.<build - base> (version.txt).
read -r SERIES BASE < <(grep -v '^#' "$ROOT/app/version.txt" | head -n1)
PKGVER="$SERIES.$((BUILD - BASE))"
WORK=$(mktemp -d)
cp "$HERE/PKGBUILD" "$WORK/"
(cd "$WORK" && APPIMAGE_EXTRACT_AND_RUN=1 "$APP" --appimage-extract >/dev/null && mv squashfs-root AppDir)
sign=()
[ -n "${GPG_KEY_ID:-}" ] && sign=(--sign --key "$GPG_KEY_ID")
(cd "$WORK" && CLIPPING_PKGVER="$PKGVER" CLIPPING_BUILD="$BUILD" PKGEXT=.pkg.tar.zst \
  makepkg --nodeps --noconfirm --clean "${sign[@]}")
mkdir -p "$OUT"
rm -f "$OUT"/*
cp "$WORK"/clipping-*.pkg.tar.zst* "$OUT/"
pkg=$(cd "$OUT" && ls clipping-*.pkg.tar.zst)
# Database con il solo pacchetto nuovo. SFTP non porta i link simbolici:
# REPO.db e REPO.files diventano copie vere.
(cd "$OUT" && repo-add ${GPG_KEY_ID:+--sign --key "$GPG_KEY_ID"} "$REPO.db.tar.gz" "$pkg")
for f in db files; do
  for s in "" .sig; do
    [ -e "$OUT/$REPO.$f.tar.gz$s" ] || continue
    rm -f "$OUT/$REPO.$f$s"
    cp "$OUT/$REPO.$f.tar.gz$s" "$OUT/$REPO.$f$s"
  done
done
chmod 644 "$OUT"/*
rm -rf "$WORK"
ls -la "$OUT"
