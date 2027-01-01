#!/bin/sh
# Run awrap's agent inside a bubblewrap (bwrap) sandbox while keeping
# gates and artifact delivery outside the sandbox.
#
# Usage:
#   ./examples/bwrap.sh "Write a concise summary of src/." summary.md
set -eu

PROMPT=${1:?usage: bwrap.sh <prompt> <out-file>}
OUT=${2:?usage: bwrap.sh <prompt> <out-file>}

# Adjust bindings for your host toolchain and agent credentials.
exec awrap run \
  --harness cmd \
  --prompt "$PROMPT" \
  --gate nonempty 'test -s "$AWRAP_CANDIDATE"' \
  --out "$OUT" \
  -- \
  bwrap \
    --ro-bind / / \
    --dev /dev \
    --proc /proc \
    --tmpfs /tmp \
    --bind "$PWD" "$PWD" \
    --share-net \
    --chdir "$PWD" \
    sh -c 'pi --no-approve --no-extensions --no-mcp -p "$(cat)" > "$AWRAP_OUT"'
