#!/usr/bin/env bash
# Removes the temporary logs, screenshots and run directories of the media
# investigations. Run it when a feature is done, before the results are
# written. Evidence that must stay goes to docs/evidence first.
#
# Usage: tools/clean_run_logs.sh [--dry-run]
#
# The script deletes only these things:
#   - the run root, default $TMPDIR/foxium-runs (all new runs write there)
#   - the legacy leftovers of milestones G4.10 to G4.13
#
# It keeps the test profiles (/tmp/fox-g4*) and the downloaded plugin
# sources (/tmp/gst-*), because the next run needs them.
set -u

RUN_ROOT="${FOXIUM_RUNS:-${TMPDIR:-/tmp}/foxium-runs}"
DRY=0
for arg in "$@"; do
  case "$arg" in
    --dry-run) DRY=1 ;;
    *) echo "unknown option: $arg" >&2; exit 2 ;;
  esac
done

TMP="${TMPDIR:-/tmp}"

# Legacy files of the finished milestones. They all carry a milestone tag or a
# short scratch name that this project alone uses.
LEGACY=(
  "$TMP/g410-checkpoint"
  "$TMP/g412"
  "$TMP"/app*.log
  "$TMP"/bhost*.log
  "$TMP"/b11*.log
  "$TMP"/t10*.log
  "$TMP"/mse*.log
  "$TMP"/build*.log
  "$TMP"/t1*.log
  "$TMP"/full*.log
  "$TMP"/serve*.log
  "$TMP"/*.xwd
  "$TMP"/*.png
)

remove() {
  local path="$1"
  [ -e "$path" ] || return 0
  local size
  size=$(du -sk "$path" 2>/dev/null | cut -f1)
  if [ "$DRY" -eq 1 ]; then
    printf 'would remove %s (%s KiB)\n' "$path" "$size"
  else
    rm -rf -- "$path" && printf 'removed %s (%s KiB)\n' "$path" "$size"
  fi
}

remove "$RUN_ROOT"
for path in "${LEGACY[@]}"; do
  remove "$path"
done

if [ "$DRY" -eq 0 ]; then
  printf 'free space now: %s\n' "$(df -h "$TMP" | awk 'NR==2 {print $4}')"
fi
