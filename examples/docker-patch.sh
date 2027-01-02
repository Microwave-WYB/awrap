#!/bin/sh
# Run a patch-mode awrap job inside a container and write the verified diff
# back to the host.
#
# Usage:
#   OPENAI_API_KEY=... ./examples/docker-patch.sh task.md fix.patch
set -eu

PROMPT_FILE=${1:?usage: docker-patch.sh <prompt-file> <patch-file>}
PATCH_FILE=${2:?usage: docker-patch.sh <prompt-file> <patch-file>}
IMAGE=${AWRAP_IMAGE:-ghcr.io/example/awrap-agent:latest}

docker run --rm -i \
  -e OPENAI_API_KEY \
  -e ANTHROPIC_API_KEY \
  -v "$PWD:/work" \
  -w /work \
  "$IMAGE" \
  awrap run \
    --harness pi \
    --mode patch \
    --isolate worktree \
    --prompt-file - \
    --gate test 'cargo test --locked' \
    --gate-timeout 3m \
    --hard-timeout 20m \
    --max-attempts 3 \
    -- --no-approve --no-extensions --no-mcp \
  < "$PROMPT_FILE" > "$PATCH_FILE"
