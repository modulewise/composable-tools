//! `[mcp-tool]` and `[mcp-toolset]`.

use anyhow::{Result, bail};
use composable_runtime::{Definition, PropertyMap};
use serde_json::{Map, Value, json};

use super::{HTTP_CLIENT, capability, component};

/// Exports `composable:tools/tool` for one tool of a remote MCP server.
const MCP_TOOL: &str = "oci://ghcr.io/modulewise/component/mcp-tool:0.3.0";

/// Exports `composable:tools/toolset` for the tools of a remote MCP server.
const MCP_TOOLSET: &str = "oci://ghcr.io/modulewise/component/mcp-toolset:0.3.0";

/// An MCP client.
const MCP_CLIENT: &str = "oci://ghcr.io/modulewise/component/mcp-client:0.4.0";

/// Drops log records below a configured level.
const LOG_LEVELS: &str = "oci://ghcr.io/componentized/logging/levels:0.3.0";

/// Writes log records to stderr.
const LOG_TO_STDERR: &str = "oci://ghcr.io/componentized/logging/to-stderr:0.3.1";

/// The logger every MCP client imports, emitted once.
const MCP_LOGGER_NAME: &str = "_mcp-logger";

/// The writer behind the MCP logger, emitted once.
const MCP_LOG_WRITER_NAME: &str = "_mcp-log-writer";

/// The `wasi:http` capability every MCP HTTP client imports, emitted once.
const MCP_HTTP_NAME: &str = "_mcp-http";

/// The `wasi:cli` capability of the MCP log writer, writing to the host's
/// stderr, emitted once.
const MCP_CLI_NAME: &str = "_mcp-cli";

/// The `wasi:clocks` capability of the MCP log writer, emitted once.
const MCP_CLOCKS_NAME: &str = "_mcp-clocks";

/// The lowest level of the MCP clients' log records that is written.
const MCP_LOG_LEVEL: &str = "warn";

pub(super) fn mcp_tool(name: &str, properties: &mut PropertyMap) -> Result<Vec<Definition>> {
    let server_url = server_url("MCP tool", name, properties)?;
    let tool_name = match properties.remove("tool-name") {
        None => name.to_string(),
        Some(Value::String(tool_name)) => tool_name,
        Some(got) => bail!("MCP tool '{name}': 'tool-name' must be a string, got {got}"),
    };
    let config = Map::from_iter([
        ("server-url".to_string(), json!(server_url)),
        ("tool-name".to_string(), json!(tool_name)),
    ]);
    Ok(with_mcp_client(name, MCP_TOOL, config))
}

pub(super) fn mcp_toolset(name: &str, properties: &mut PropertyMap) -> Result<Vec<Definition>> {
    let server_url = server_url("MCP toolset", name, properties)?;
    let config = Map::from_iter([("server-url".to_string(), json!(server_url))]);
    Ok(with_mcp_client(name, MCP_TOOLSET, config))
}

/// The logger and capabilities every MCP client shares.
pub(super) fn mcp_shared() -> Vec<Definition> {
    vec![
        component(
            MCP_LOGGER_NAME,
            json!({
                "uri": LOG_LEVELS,
                "imports": [MCP_LOG_WRITER_NAME],
                "config": { "*": MCP_LOG_LEVEL },
            }),
        ),
        component(
            MCP_LOG_WRITER_NAME,
            json!({
                "uri": LOG_TO_STDERR,
                "imports": [MCP_CLI_NAME, MCP_CLOCKS_NAME],
            }),
        ),
        capability(MCP_HTTP_NAME, json!({ "type": "wasi:http" })),
        capability(
            MCP_CLI_NAME,
            json!({ "type": "wasi:cli", "inherit-stderr": true }),
        ),
        capability(MCP_CLOCKS_NAME, json!({ "type": "wasi:clocks" })),
    ]
}

/// The component named `name` from `uri` with `config`, with an MCP client
/// and an HTTP client of its own.
fn with_mcp_client(name: &str, uri: &str, config: Map<String, Value>) -> Vec<Definition> {
    let mcp_client = format!("_{name}-mcp-client");
    let http_client = format!("_{name}-http-client");
    vec![
        component(
            name,
            json!({ "uri": uri, "imports": [mcp_client], "config": config }),
        ),
        component(
            &mcp_client,
            json!({ "uri": MCP_CLIENT, "imports": [http_client, MCP_LOGGER_NAME] }),
        ),
        component(
            &http_client,
            json!({ "uri": HTTP_CLIENT, "imports": [MCP_HTTP_NAME] }),
        ),
    ]
}

/// The required `server-url`, an `http` or `https` URL.
fn server_url(kind: &str, name: &str, properties: &mut PropertyMap) -> Result<String> {
    match properties.remove("server-url") {
        Some(Value::String(url)) if url.starts_with("http://") || url.starts_with("https://") => {
            Ok(url)
        }
        Some(Value::String(url)) => {
            bail!("{kind} '{name}': 'server-url' must be an http or https URL, got '{url}'")
        }
        Some(got) => bail!("{kind} '{name}': 'server-url' must be a string, got {got}"),
        None => bail!("{kind} '{name}' is missing required 'server-url'"),
    }
}

#[cfg(test)]
mod tests {
    use composable_runtime::ConfigHandler;
    use serde_json::json;

    use super::*;
    use crate::config::ToolConfigHandler;
    use crate::config::test_support::*;

    #[test]
    fn an_mcp_tool_is_a_tool_composed_with_mcp_and_http_clients() {
        let produced = ToolConfigHandler::default()
            .handle_definition(definition(
                "mcp-tool",
                "multiply",
                json!({ "server-url": "http://localhost:3001/mcp" }),
            ))
            .unwrap();
        let components = components(&produced);

        assert_eq!(
            components["multiply"],
            json!({
                "uri": MCP_TOOL,
                "imports": ["_multiply-mcp-client"],
                "config": { "server-url": "http://localhost:3001/mcp", "tool-name": "multiply" },
            })
        );
        assert_eq!(
            components["_multiply-mcp-client"],
            json!({ "uri": MCP_CLIENT, "imports": ["_multiply-http-client", MCP_LOGGER_NAME] })
        );
        assert_eq!(
            components["_multiply-http-client"],
            json!({ "uri": HTTP_CLIENT, "imports": [MCP_HTTP_NAME] })
        );
        // The first MCP definition also produces the shared logger and
        // capabilities.
        assert_eq!(produced.len(), 3 + mcp_shared().len());
    }

    #[test]
    fn an_mcp_tool_is_named_on_the_server_by_its_tool_name() {
        let produced = ToolConfigHandler::default()
            .handle_definition(definition(
                "mcp-tool",
                "sum",
                json!({ "server-url": "https://example.com/mcp", "tool-name": "get-sum" }),
            ))
            .unwrap();
        assert_eq!(
            components(&produced)["sum"]["config"],
            json!({ "server-url": "https://example.com/mcp", "tool-name": "get-sum" })
        );
    }

    #[test]
    fn an_mcp_tool_requires_a_string_tool_name() {
        let error = ToolConfigHandler::default()
            .handle_definition(definition(
                "mcp-tool",
                "multiply",
                json!({ "server-url": "http://localhost:3001/mcp", "tool-name": ["multiply"] }),
            ))
            .unwrap_err()
            .to_string();
        assert!(error.contains("'tool-name' must be a string"), "{error}");
    }

    #[test]
    fn an_mcp_toolset_is_a_toolset_composed_with_mcp_and_http_clients() {
        let produced = ToolConfigHandler::default()
            .handle_definition(definition(
                "mcp-toolset",
                "calculator",
                json!({ "server-url": "http://localhost:3001/mcp" }),
            ))
            .unwrap();
        let components = components(&produced);

        assert_eq!(
            components["calculator"],
            json!({
                "uri": MCP_TOOLSET,
                "imports": ["_calculator-mcp-client"],
                "config": { "server-url": "http://localhost:3001/mcp" },
            })
        );
        assert_eq!(
            components["_calculator-mcp-client"],
            json!({ "uri": MCP_CLIENT, "imports": ["_calculator-http-client", MCP_LOGGER_NAME] })
        );
        assert_eq!(
            components["_calculator-http-client"],
            json!({ "uri": HTTP_CLIENT, "imports": [MCP_HTTP_NAME] })
        );
        // The first MCP definition also produces the shared logger and
        // capabilities.
        assert_eq!(produced.len(), 3 + mcp_shared().len());
    }

    #[test]
    fn the_mcp_logger_and_capabilities_are_emitted_only_once_and_shared_by_all_clients() {
        let mut handler = ToolConfigHandler::default();
        let first = handler
            .handle_definition(definition(
                "mcp-tool",
                "multiply",
                json!({ "server-url": "http://localhost:3001/mcp" }),
            ))
            .unwrap();
        let second = handler
            .handle_definition(definition(
                "mcp-toolset",
                "calculator",
                json!({ "server-url": "http://localhost:3001/mcp" }),
            ))
            .unwrap();

        let shared_components = components(&first);
        assert_eq!(
            shared_components[MCP_LOGGER_NAME],
            json!({
                "uri": LOG_LEVELS,
                "imports": [MCP_LOG_WRITER_NAME],
                "config": { "*": "warn" },
            })
        );
        assert_eq!(
            shared_components[MCP_LOG_WRITER_NAME],
            json!({
                "uri": LOG_TO_STDERR,
                "imports": [MCP_CLI_NAME, MCP_CLOCKS_NAME],
            })
        );
        let shared_capabilities = capabilities(&first);
        assert_eq!(
            shared_capabilities[MCP_HTTP_NAME],
            json!({ "type": "wasi:http" })
        );
        assert_eq!(
            shared_capabilities[MCP_CLI_NAME],
            json!({ "type": "wasi:cli", "inherit-stderr": true })
        );
        assert_eq!(
            shared_capabilities[MCP_CLOCKS_NAME],
            json!({ "type": "wasi:clocks" })
        );

        assert_eq!(second.len(), 3);
        let second = components(&second);
        assert_eq!(
            second["_calculator-mcp-client"]["imports"],
            json!(["_calculator-http-client", MCP_LOGGER_NAME])
        );
        assert_eq!(
            second["_calculator-http-client"]["imports"],
            json!([MCP_HTTP_NAME])
        );
    }

    #[test]
    fn an_mcp_tool_or_toolset_requires_an_http_server_url() {
        for category in ["mcp-tool", "mcp-toolset"] {
            for (properties, expected) in [
                (json!({}), "missing required 'server-url'"),
                (
                    json!({ "server-url": 3001 }),
                    "'server-url' must be a string",
                ),
                (
                    json!({ "server-url": "localhost:3001/mcp" }),
                    "'server-url' must be an http or https URL",
                ),
            ] {
                let error = ToolConfigHandler::default()
                    .handle_definition(definition(category, "calculator", properties))
                    .unwrap_err()
                    .to_string();
                assert!(error.contains(expected), "{category}: {error}");
            }
        }
    }
}
