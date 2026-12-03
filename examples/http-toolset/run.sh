#!/bin/bash

set -e

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
cd "$SCRIPT_DIR"

if ! command -v tools &>/dev/null; then
  echo "Error: tools CLI not found (cargo install --path crates/cli, from the repository root)" >&2
  exit 1
fi

NAME="${1:-get-point}"
DEFAULT_ARGS='{"latitude":39.7456,"longitude":-97.0892}'
ARGS="${2:-$DEFAULT_ARGS}"

echo "Listing tools..."
tools list config.toml

echo
echo "Calling weather_${NAME} with arguments: ${ARGS}"
tools call config.toml -- "weather_${NAME}" "$ARGS" | jq .
