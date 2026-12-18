# Composable MCP Server

A [Model Context Protocol](https://modelcontextprotocol.io/) (MCP) server (`mcp-server`) that exposes [Wasm Components](https://component-model.bytecodealliance.org) exporting `composable:tools/tool` or `composable:tools/toolset` over Streamable HTTP.

## Build

Prerequisite: a current [Rust toolchain](https://www.rust-lang.org/tools/install).

From the [composable-tools](https://github.com/modulewise/composable-tools) repository root:

```sh
cargo install --path crates/mcp-server
```

## Quick Start

Define a `[tool]` pointing at a `[component]` (see the [root README](../../README.md) for all tool and toolset config categories):

`greet.toml`
```toml
[component.hello]
uri = "oci://ghcr.io/modulewise/demo/hello:0.2.0"

[tool.greet]
target = "hello"
description = "Greets someone by name"
spec-version = "2026-07-28"
```

Start the MCP server (defaults to `http://127.0.0.1:3001/mcp`):

```sh
mcp-server greet.toml
```

If a `.wasm` file already exports `composable:tools/tool` or `composable:tools/toolset`, it can be passed directly without a `[tool]` block:

```sh
mcp-server my-tool.wasm
```

## Configure the MCP Server

When no `[server.*]` with `type = "mcp"` is configured, `mcp-server` starts a default server on `127.0.0.1:3001` exposing all discovered `tool` and `toolset` components (excluding tools already included in a selected toolset).

Add a `[server.*]` block with `type = "mcp"` for explicit server settings:

```toml
[server.mcp]
type = "mcp"
port = 3001
```

### Filter Tools and Toolsets with `tool-selector`

Without `tool-selector`, a server exposes every top-level `tool` and `toolset` component. Add `tool-selector` to opt in to a specific subset by `name` or `labels.KEY`:

```toml
[server.mcp]
type = "mcp"
port = 3001
tool-selector = "labels.mcp=true"

[tool.greet]
target = "hello"
description = "Greets someone by name"
labels.mcp = "true"
```

`labels` can be set on `[tool]`, `[toolset]`, `[http-tool]`, `[http-toolset]`, `[mcp-tool]`, `[mcp-toolset]`, or `[component]`. Selectors also support matching by name, for example `tool-selector = "name in (greet, travel)"`.

### Propagate MCP `_meta`

By default, only W3C trace context (`traceparent`, `tracestate`, `baggage`) flows automatically across the MCP boundary. Use `propagate-request-meta` and `propagate-result-meta` on `[server.*]` to allowlist additional `_meta` keys:

```toml
[server.mcp]
type = "mcp"
port = 3001
propagate-request-meta = [
    "com.example.tools/tag",
    "com.example.tools/correlation-id as correlation-id",
]
propagate-result-meta = [
    "x-ratelimit-remaining as com.example.tools/ratelimit-remaining",
]
```

Each entry is either `"key"` or `"source as target"`:
- For `propagate-request-meta`, `source` is the incoming MCP `_meta` key and `target` is the key passed to the tool (which a `[tool]` can bind to a WIT parameter via `request-meta`).
- For `propagate-result-meta`, `source` is the key returned by the tool (e.g. via `response-meta`) and `target` is the MCP `_meta` key emitted on the `CallToolResult`.

MCP-side keys are validated against the [MCP `_meta` key format](https://modelcontextprotocol.io/specification/2025-11-25/basic#_meta).

### Origin Validation

`mcp-server` validates the `Origin` header when present per the MCP spec. Binding to a loopback address allows localhost origins by default; binding to any other address denies all origins unless configured explicitly:

```toml
[server.mcp]
type = "mcp"
port = 3001
host = "0.0.0.0"
allowed-origins = ["app.example.com", "localhost"]
```

### OpenTelemetry Tracing

Add `otlp-endpoint` to export spans via OTLP:

```toml
[server.mcp]
type = "mcp"
port = 3001
otlp-endpoint = "http://localhost:4317"
otlp-protocol = "grpc"  # or "http/protobuf"; defaults to "grpc"
```

Spans are emitted for `tools/list` and `tools/call` following the [gen_ai MCP semantic conventions](https://opentelemetry.io/docs/specs/semconv/gen-ai/mcp/). Trace context propagates from client to server via `_meta` in request params and from server into Wasm component invocations via `traceparent` in the propagation context.

See [examples/mcp-server/otel](../../examples/mcp-server/otel) for a complete example with Jaeger.

## Test with MCP Inspector

1. Start the server (e.g. `mcp-server greet.toml`).
2. Start the [MCP Inspector](https://github.com/modelcontextprotocol/inspector#quick-start-development).
3. Select `Streamable HTTP` as the Transport Type.
4. Set the URL to `http://127.0.0.1:3001/mcp` (adjust host/port if configured).
5. Click `Connect` and then `List Tools`.
6. Select a tool, provide arguments, and click `Run Tool`.

## Examples

- [calculator](../../examples/mcp-server/calculator): a calculator component's functions exposed as MCP tools via `[tool]`
- [curl](../../examples/mcp-server/curl): scripts to initialize a session, list tools, and call a tool
- [hosted-tool](../../examples/mcp-server/hosted-tool): hosting `[tool]` components over MCP, with default discovery and `tool-selector`
- [otel](../../examples/mcp-server/otel): tracing with OTLP span export
