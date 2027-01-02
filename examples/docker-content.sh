#!/bin/sh
# Run a content-mode awrap job inside a container, mounting only the workspace
# and passing API credentials via environment variables.
#
# Usage:
#   OPENAI_API_KEY=... ./examples/docker-content.sh prompt.md out.json
set -eu

PROMPT_FILE=${1:?usage: docker-content.sh <prompt-file> <out-file>}
OUT_FILE=${2:?usage: docker-content.sh <prompt-file> <out-file>}
IMAGE=${AWRAP_IMAGE:-ghcr.io/example/awrap-agent:latest}

docker run --rm -i \
  -e OPENAI_API_KEY \
  -e ANTHROPIC_API_KEY \
  -v "$PWD:/work:ro" \
  -w /work \
  "$IMAGE" \
  awrap run \
    --harness pi \
    --prompt-file - \
    --gate json 'jq -e . "$AWRAP_CANDIDATE" >/dev/null' \
    --hard-timeout 10m \
    --max-attempts 3 \
    -- --no-approve --no-extensions --no-mcp \
  < "$PROMPT_FILE" > "$OUT_FILE"
