# Hosted Tool Example

A `[tool]` component hosted over MCP. The server discovers components exporting
`composable:tools/tool` (and `composable:tools/toolset`), calls their metadata
functions at startup, and serves them over Streamable HTTP.

## Prerequisites

- `mcp-server` (from the repository root: `cargo install --path crates/mcp-server`)

## Run

Start the MCP servers and call their tools:

```sh
./run.sh
```

When that runs, two servers start:

- Port 3001 (`[server.all]`) has no `tool-selector`, so it exposes all
  discovered tools.
- Port 3002 (`[server.selected]`) sets `tool-selector = "labels.mcp=true"`, so
  it exposes only tools matching that label.

You can also call either server with the scripts in `../curl`:

```sh
../curl/initialize.sh http://127.0.0.1:3001/mcp
../curl/list_tools.sh
../curl/call_tool.sh greet name=World
```
