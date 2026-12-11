#!/usr/bin/env bash
# Lints the workspace: rustfmt, clippy with warnings as errors (function length and cognitive
# complexity bounded by clippy.toml), and the length of every source file.
#
# A source file holds at most MAX_FILE_LINES lines before its `#[cfg(test)]` module, if any;
# tests under crates/*/tests are not bounded. Clippy does not count the body of an
# `async move` block towards cognitive complexity, so the length bound is what holds such
# handlers small.
set -euo pipefail
cd "$(dirname "$0")/.."

MAX_FILE_LINES=${MAX_FILE_LINES:-800}

cargo fmt --all --check
cargo clippy --workspace --all-targets -q -- -D warnings

over=0
while IFS= read -r f; do
    tests=$(grep -n '^#\[cfg(test)\]' "$f" | head -1 | cut -d: -f1 || true)
    if [ -n "$tests" ]; then n=$((tests - 1)); else n=$(wc -l <"$f"); fi
    if [ "$n" -gt "$MAX_FILE_LINES" ]; then
        echo "$f: $n lines (at most $MAX_FILE_LINES before its tests)" >&2
        over=1
    fi
done < <(find crates -path '*/src/*' -name '*.rs' | sort)
exit "$over"
