# Composable Tools

Tools and toolsets as [Wasm Components](https://component-model.bytecodealliance.org), plus a [Model Context Protocol](https://modelcontextprotocol.io/) (MCP) server (`mcp-server`) and CLI (`tools`) for running them.

**This is currently an early-stage non-production prototype.**

## Build

Prerequisite: a current [Rust toolchain](https://www.rust-lang.org/tools/install).

Clone [composable-tools](https://github.com/modulewise/composable-tools) and install both binaries from the repository root:

```sh
cargo install --path crates/mcp-server
cargo install --path crates/cli
```

This builds `mcp-server` and `tools` in release mode and installs them into your Cargo bin directory.

## Define and Run a Tool

`mcp-server` exposes components that export `composable:tools/tool` or `composable:tools/toolset`. To turn any WIT component into a tool, add a `[tool]` definition pointing at the `[component]` as its `target`:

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

Or list and invoke tools directly with the `tools` CLI:

```sh
tools list greet.toml
tools call greet.toml -- greet '{"name": "World"}'
```

If a `.wasm` file already exports `composable:tools/tool` or `composable:tools/toolset`, it can be passed directly without a `[tool]` block:

```sh
mcp-server my-tool.wasm
```

### Components with Capabilities and Toolsets

By default, components run with no host capabilities. Declare capabilities and compose components across one or more `.toml` files:

```toml
[capability.http]
type = "wasi:http"

[component.flights]
uri = "file:///path/to/flight-search.wasm"
imports = ["http"]

[tool.search-flights]
target = "flights"
function = "search"
description = "Search available flights"
```

Multiple tools and nested toolsets can be grouped with `[toolset]`, and HTTP APIs or remote MCP servers can be declared directly with `[http-tool]` / `[http-toolset]` and `[mcp-tool]` / `[mcp-toolset]`:

```toml
[toolset.travel]
tools = ["search-flights"]
toolsets = ["weather"]

[mcp-toolset.weather]
server-url = "http://localhost:3002/mcp"
```

A toolset's tools are exposed prefixed by the toolset name (`travel_search-flights`, `travel_weather_forecast`). Tools already included in a selected toolset are not duplicated at the top level.

## How `[tool]` Works Under the Hood

A `[tool]` definition expands into a composition of two components provided by the runtime and `composable-tools`:

1. **`function-factory`** inspects the target component's WIT signature and generates an adapter exporting `composable:runtime/function`. It derives the JSON Schema for inputs and outputs directly from the WIT types and uses `json-mapper` to convert JSON arguments into typed WIT parameters and typed WIT results back to JSON.
2. **`tool-adapter`** wraps that function as `composable:tools/tool`, supplying tool-level metadata and MCP behavior:
   - `description`, `title`, and annotation hints (`read-only-hint`, `destructive-hint`, `idempotent-hint`, `open-world-hint`)
   - `spec-version` (e.g. `"2026-07-28"` to emit structured content for non-object return types)
   - `request-meta` and `response-meta` to bind MCP `_meta` entries to WIT parameters or lift WIT result fields into result `_meta` (automatically omitting those fields from the advertised input and output schemas)

If the target component exports more than one function, set `function` (and optionally `world`) on `[tool]` to select which one to expose:

```toml
[tool.add]
target = "calculator"
function = "add"
description = "Add a plus b"
read-only-hint = true
```

## Configure the MCP Server

When no `[server.*]` with `type = "mcp"` is configured, `mcp-server` starts a default server on `127.0.0.1:3001` exposing all discovered `tool` and `toolset` components.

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

See [examples/otel](examples/otel) for a complete example with Jaeger.

## Test with MCP Inspector

1. Start the server (e.g. `mcp-server greet.toml`).
2. Start the [MCP Inspector](https://github.com/modelcontextprotocol/inspector?tab=readme-ov-file#quick-start-ui-mode).
3. Select `Streamable HTTP` as the Transport Type.
4. Set the URL to `http://127.0.0.1:3001/mcp` (adjust host/port if configured).
5. Click `Connect` and then `List Tools`.
6. Select a tool, provide arguments, and click `Run Tool`.

## Examples

- [http-toolset](examples/http-toolset): weather.gov endpoints as a toolset over components generated by `url-api-factory`
- [calculator](examples/calculator): a calculator component's functions exposed as MCP tools via `[tool]`
- [curl](examples/curl): scripts to initialize a session, list tools, and call a tool
- [hosted-tool](examples/hosted-tool): hosting `[tool]` components over MCP, with default discovery and `tool-selector`
- [mcp-tool](examples/mcp-tool): one tool of a remote MCP server, as a tool component
- [mcp-toolset](examples/mcp-toolset): all tools of a remote MCP server, as a toolset component
- [otel](examples/otel): tracing with OTLP span export
- [tool](examples/tool): a component's function as a tool
- [toolset](examples/toolset): a toolset that includes a local tool and a nested remote toolset

## License

Copyright (c) 2026 Modulewise Inc and the Modulewise Composable MCP contributors.

Apache License v2.0: see [LICENSE](./LICENSE) for details.
