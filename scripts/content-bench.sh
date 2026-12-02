#!/bin/sh
# Content-search benchmark: fixed `content:` queries over a fixed index.
#   scripts/content-bench.sh <index-file> [bin...]
# With several binaries (builds of the content_bench example), each query
# runs on each binary in turn, so background load hits them alike.
# Build the index first (once):
#   cargo run --release -p findest-core --example content_bench -- build <index-file> <root>...
set -e
INDEX=$1; shift
RUNS=${RUNS:-9}
if [ $# -eq 0 ]; then
  cargo build -q --release -p findest-core --example content_bench
  set -- target/release/examples/content_bench
fi

q() {
  label=$1; shift
  for bin in $BINS; do
    printf '%-30s %-10s ' "$label" "$(basename "$bin")"
    "$bin" run "$INDEX" "$RUNS" "$@"
  done
}
BINS="$*"

q "no match (reads everything)"  'content:zqxjwvq_nomatch'
q "common, case-sensitive"       'content:TODO'
q "common, case-insensitive"     'content:todo'
q "narrowed by ext"              'ext:h content:NSString'
q "regex"                        'regex:content:\bdef\s+__init__\b'
q "typing T, TO, TOD, TODO"      'content:T' 'content:TO' 'content:TOD' 'content:TODO'
