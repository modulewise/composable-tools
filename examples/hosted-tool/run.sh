#!/bin/bash

set -euo pipefail

DIR="$(cd "$(dirname "$0")" && pwd)"
cd "$DIR"

NAME="${1:-World}"

# Build first so compile time does not count against the wait below.
cargo build --quiet -p composable-mcp-server
cargo run --quiet -p composable-mcp-server -- config.toml &
SERVER_PID=$!
trap 'kill "$SERVER_PID" 2>/dev/null || true' EXIT

# The tool's metadata() is called at startup, so the server is not listening
# until that has finished.
for _ in $(seq 30); do
  if curl -s -o /dev/null "http://127.0.0.1:3001/mcp"; then
    break
  fi
  sleep 1
done

echo "==> All tools (default discovery), on 3001"
../curl/initialize.sh http://127.0.0.1:3001/mcp >/dev/null
../curl/list_tools.sh | jq -c '.result.tools[] | {name, inputSchema, outputSchema}'
../curl/call_tool.sh greet "name=$NAME"

echo
echo "==> Filtered by tool-selector, on 3002"
../curl/initialize.sh http://127.0.0.1:3002/mcp >/dev/null
../curl/list_tools.sh | jq -c '.result.tools[] | {name, inputSchema, outputSchema}'
../curl/call_tool.sh greet "name=$NAME"
