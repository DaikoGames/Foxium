#!/usr/bin/env bash
# Builds the patched GStreamer MSE plugin and library into out/.
#
# The patch is needed because GStreamer 1.24.2 (and newer) cannot play web
# players such as YouTube correctly. See README.md.
#
# Usage: vendor/gst-mse-patch/build.sh
# Needs: cc, ninja, python3. Meson is installed into .cache/venv when missing.
set -euo pipefail

VERSION=1.24.2
SHA256=448e32787bc82b586c6cb2f81c9a8ef404fea4f77f25566fe06e597a3f59136b
URL="https://gstreamer.freedesktop.org/src/gst-plugins-bad/gst-plugins-bad-$VERSION.tar.xz"

HERE=$(cd "$(dirname "$0")" && pwd)
CACHE="${FOXIUM_GST_CACHE:-$HERE/.cache}"
SRC="$CACHE/gst-plugins-bad-$VERSION"
BUILD="$CACHE/build"
OUT="$HERE/out"
TARBALL="$CACHE/gst-plugins-bad-$VERSION.tar.xz"

mkdir -p "$CACHE"

if [ ! -f "$TARBALL" ]; then
  echo "fetching $URL"
  curl -sSL -o "$TARBALL" "$URL"
fi
echo "$SHA256  $TARBALL" | sha256sum -c - >/dev/null

rm -rf "$SRC"
tar xf "$TARBALL" -C "$CACHE"
for patch in "$HERE"/patches/*.patch; do
  echo "applying $(basename "$patch")"
  patch -d "$SRC" -p1 --forward < "$patch"
done

if ! command -v meson >/dev/null; then
  if [ ! -x "$CACHE/venv/bin/meson" ]; then
    python3 -m venv "$CACHE/venv"
    "$CACHE/venv/bin/pip" install -q meson
  fi
  MESON="$CACHE/venv/bin/meson"
else
  MESON=meson
fi

rm -rf "$BUILD"
$MESON setup "$BUILD" "$SRC" \
  -Dauto_features=disabled -Dmse=enabled \
  -Dintrospection=disabled -Dexamples=disabled -Dtests=disabled \
  -Ddoc=disabled -Dtools=disabled > "$CACHE/meson-setup.log"

ninja -C "$BUILD" \
  gst-libs/gst/mse/libgstmse-1.0.so.0.2402.0 \
  gst/mse/libgstmse.so > "$CACHE/ninja.log"

mkdir -p "$OUT"
cp "$BUILD/gst-libs/gst/mse/libgstmse-1.0.so.0.2402.0" "$OUT/"
ln -sf libgstmse-1.0.so.0.2402.0 "$OUT/libgstmse-1.0.so.0"
ln -sf libgstmse-1.0.so.0 "$OUT/libgstmse-1.0.so"
cp "$BUILD/gst/mse/libgstmse.so" "$OUT/"

echo "built:"
ls -l "$OUT"
