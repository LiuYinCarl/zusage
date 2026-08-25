#!/usr/bin/env bash
# Enforce the coverage gate in CI: fail when the line coverage for the whole
# workspace drops below the configured threshold.
set -euo pipefail

THRESHOLD="${COVERAGE_THRESHOLD:-95.0}"

# --exclude excludes the (untestable) terminal glue? No: we measure everything
# and hold the whole workspace to the threshold; TUI rendering is covered via
# ratatui's TestBackend.
summary="$(cargo llvm-cov --workspace --lib --bins --tests --summary-only 2>/dev/null | grep '^TOTAL')"

# Example: TOTAL 10872 501 95.39% ... (columns vary; grab the % before the /)
percent="$(echo "$summary" | awk '{for (i=1;i<=NF;i++) if ($i ~ /^[0-9]+\.[0-9]+%$/) print $i}' | head -1 | tr -d '%')"

if [[ -z "$percent" ]]; then
    echo "could not parse coverage from: $summary" >&2
    exit 1
fi

echo "line coverage: ${percent}% (threshold: ${THRESHOLD}%)"
awk -v p="$percent" -v t="$THRESHOLD" 'BEGIN { exit (p < t) ? 1 : 0 }' \
    || { echo "coverage below threshold (${THRESHOLD}%)"; exit 1; }
