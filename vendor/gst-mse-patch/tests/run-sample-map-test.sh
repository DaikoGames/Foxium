#!/usr/bin/env bash
# Builds the sample map test against the MSE library sources and runs it.
#
# The test is small and fast. It runs with G_DEBUG=fatal-criticals, so a GLib
# critical stops it instead of spinning, and with a timeout, so an endless
# loop is a failure and not a hang.
#
# Needs: cc, pkg-config, gstreamer-1.0 development headers, the source tree
# that build.sh left in .cache (run build.sh once first).
#
# usage: vendor/gst-mse-patch/tests/run-sample-map-test.sh
set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
PATCHDIR=$(cd "$HERE/.." && pwd)
CACHE="${FOXIUM_GST_CACHE:-$PATCHDIR/.cache}"
SRC="$CACHE/gst-plugins-bad-1.24.2"
OUT="${TMPDIR:-/tmp}/gst-mse-sample-map-test"

if [ ! -f "$SRC/gst-libs/gst/mse/gstmediasourcesamplemap.c" ]; then
  echo "no source tree at $SRC; run vendor/gst-mse-patch/build.sh first" >&2
  exit 2
fi

mkdir -p "$OUT"
cc -O1 -g -o "$OUT/sample-map-test" \
  "$HERE/sample-map-remove-range.c" \
  "$SRC/gst-libs/gst/mse/gstmediasourcesamplemap.c" \
  "$SRC/gst-libs/gst/mse/gstmselogging.c" \
  -I"$SRC" -I"$SRC/gst-libs/gst/mse" \
  $(pkg-config --cflags --libs gstreamer-1.0)

echo "running with fatal criticals"
G_DEBUG=fatal-criticals timeout 20 "$OUT/sample-map-test"
