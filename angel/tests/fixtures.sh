#!/bin/sh
#
# Render every saved fixture page through "angel --render" into a
# work directory, then compare against tests/saved/ when that exists.
# This script never writes to tests/saved/; accepting output is a
# manual step.
#
# Each page is rendered twice: the reader view into the work
# directory, the page view (--mode page) into its page/ subdirectory,
# compared with tests/saved/page/ when that exists.
#
# usage: tests/fixtures.sh [work-dir]     (default: target/fixtures)
#

set -u
here=$(cd "$(dirname "$0")/.." && pwd)
work=${1:-$here/target/fixtures}
angel=$here/target/release/angel
saved=$here/tests/saved

(cd "$here" && cargo build --release -q) || exit 1
mkdir -p "$work/page"

# compare SAVED-FILE OUT NAME: report a new or differing output
compare() {
    [ -d "$(dirname "$1")" ] || return 0
    if [ ! -f "$1" ]; then
        echo "NEW  $3"
    elif ! cmp -s "$1" "$2"; then
        echo "DIFF $3"
        fail=$((fail + 1))
    fi
}

fail=0
total=0
for html in "$here"/tests/fixtures/*/*.html; do
    site=$(basename "$(dirname "$html")")
    stem=$(basename "$html" .html)
    out="$work/$site-$stem.html"
    total=$((total + 1))
    # --explain writes the rendering decision (article / headlines /
    # ...) and its measurements next to the output.
    if ! "$angel" --render "$html" --explain > "$out" 2> "$work/$site-$stem.explain"; then
        echo "FAIL render $site/$stem"
        fail=$((fail + 1))
        continue
    fi
    compare "$saved/$site-$stem.html" "$out" "$site/$stem"

    pout="$work/page/$site-$stem.html"
    if ! "$angel" --render "$html" --mode page --explain > "$pout" 2> "$work/page/$site-$stem.explain"; then
        echo "FAIL render page $site/$stem"
        fail=$((fail + 1))
        continue
    fi
    compare "$saved/page/$site-$stem.html" "$pout" "page $site/$stem"
done

echo "$total rendered into $work, $fail failed"
[ "$fail" -eq 0 ]
