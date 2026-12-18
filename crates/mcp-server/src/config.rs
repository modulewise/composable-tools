//! Parses `[server.*]` definitions where `type = "mcp"`.
//!
//! By default a server exposes every component exporting
//! `composable:tools/tool` or `composable:tools/toolset` (excluding tools
//! already imported by a selected toolset). Setting `tool-selector` narrows
//! discovery to components matching the selector.
//!
//! Servers also accept `propagate-request-meta` and `propagate-result-meta`,
//! each a list of `"source"` or `"source as target"` entries. The MCP-side
//! name of each entry is validated against the `_meta` key format from the
//! MCP spec (2025-11-25).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::Result;

use composable_runtime::{
    CategoryClaim, Condition, ConfigHandler, Definition, GenericDefinition, Operator,
    PropagatedHeader, PropertyMap, Selector,
};

/// Parsed MCP server definition.
#[derive(Debug, Clone)]
pub struct McpServerConfig {
    pub name: String,
    pub host: String,
    pub port: u16,
    pub allowed_origins: Option<Vec<String>>,
    /// Optional selector narrowing which `tool` / `toolset` components this
    /// server exposes. `None` exposes all candidates.
    pub tool_selector: Option<Selector>,
    /// MCP `_meta` keys to forward into tool invocations when a `tools/call`
    /// request arrives. Each entry's source is an MCP `_meta` key; target is
    /// the key passed to the tool (defaults to the source).
    pub propagate_request_meta: Vec<PropagatedHeader>,
    /// Tool result `meta` keys to emit as MCP `_meta` entries on the
    /// `CallToolResult`. Each entry's source is a tool result key; target is
    /// the MCP `_meta` key (defaults to the source).
    pub propagate_result_meta: Vec<PropagatedHeader>,
    pub otlp_endpoint: Option<String>,
    pub otlp_protocol: String,
}

pub type SharedConfig = Arc<Mutex<Vec<McpServerConfig>>>;

pub fn shared_config() -> SharedConfig {
    Arc::new(Mutex::new(Vec::new()))
}

/// Create a default server config exposing all discovered tools and toolsets.
pub fn default_server() -> McpServerConfig {
    McpServerConfig {
        name: "mcp".to_string(),
        host: "127.0.0.1".to_string(),
        port: 3001,
        allowed_origins: None,
        tool_selector: None,
        propagate_request_meta: Vec::new(),
        propagate_result_meta: Vec::new(),
        otlp_endpoint: None,
        otlp_protocol: "grpc".to_string(),
    }
}

/// Claims `[server.*]` definitions where `type = "mcp"`.
pub struct McpServerConfigHandler {
    servers: SharedConfig,
}

impl McpServerConfigHandler {
    pub fn new(servers: SharedConfig) -> Self {
        Self { servers }
    }
}

impl ConfigHandler for McpServerConfigHandler {
    fn claimed_categories(&self) -> Vec<CategoryClaim> {
        vec![CategoryClaim::with_selector(
            "server",
            Selector {
                conditions: vec![Condition {
                    key: "type".to_string(),
                    operator: Operator::Equals("mcp".to_string()),
                }],
            },
        )]
    }

    fn claimed_properties(&self) -> HashMap<&str, &[&str]> {
        HashMap::from([(
            "server",
            [
                "type",
                "host",
                "port",
                "allowed-origins",
                "tool-selector",
                "propagate-request-meta",
                "propagate-result-meta",
                "otlp-endpoint",
                "otlp-protocol",
            ]
            .as_slice(),
        )])
    }

    fn handle_definition(&mut self, definition: GenericDefinition) -> Result<Vec<Definition>> {
        let GenericDefinition {
            category,
            name,
            mut properties,
        } = definition;
        if category != "server" {
            return Err(anyhow::anyhow!(
                "McpServerConfigHandler received unexpected category '{category}'"
            ));
        }

        // type is only used by the selector
        properties.remove("type");

        let port = match properties.remove("port") {
            Some(serde_json::Value::Number(n)) => n
                .as_u64()
                .and_then(|p| u16::try_from(p).ok())
                .ok_or_else(|| {
                    anyhow::anyhow!("Server '{name}': 'port' must be a valid port number")
                })?,
            Some(got) => {
                return Err(anyhow::anyhow!(
                    "Server '{name}': 'port' must be a number, got {got}"
                ));
            }
            None => {
                return Err(anyhow::anyhow!(
                    "Server '{name}' missing required 'port' field"
                ));
            }
        };

        let host = match properties.remove("host") {
            Some(serde_json::Value::String(s)) => s,
            Some(got) => {
                return Err(anyhow::anyhow!(
                    "Server '{name}': 'host' must be a string, got {got}"
                ));
            }
            None => "127.0.0.1".to_string(),
        };

        let allowed_origins = match properties.remove("allowed-origins") {
            Some(serde_json::Value::Array(arr)) => {
                let mut origins = Vec::new();
                for item in arr {
                    match item {
                        serde_json::Value::String(s) => origins.push(s),
                        got => {
                            return Err(anyhow::anyhow!(
                                "Server '{name}': 'allowed-origins' items must be strings, got {got}"
                            ));
                        }
                    }
                }
                Some(origins)
            }
            Some(serde_json::Value::String(s)) if s == "*" => Some(vec!["*".to_string()]),
            Some(got) => {
                return Err(anyhow::anyhow!(
                    "Server '{name}': 'allowed-origins' must be an array or '*', got {got}"
                ));
            }
            None => None,
        };

        let tool_selector = match properties.remove("tool-selector") {
            Some(serde_json::Value::String(s)) => Some(Selector::parse(&s).map_err(|e| {
                anyhow::anyhow!("Server '{name}': invalid tool-selector '{s}': {e}")
            })?),
            Some(got) => {
                return Err(anyhow::anyhow!(
                    "Server '{name}': 'tool-selector' must be a string, got {got}"
                ));
            }
            None => None,
        };

        let propagate_request_meta = parse_propagated_meta_list(
            &mut properties,
            "propagate-request-meta",
            PropagationDirection::Inbound,
            &name,
        )?;
        let propagate_result_meta = parse_propagated_meta_list(
            &mut properties,
            "propagate-result-meta",
            PropagationDirection::Outbound,
            &name,
        )?;

        let otlp_endpoint = match properties.remove("otlp-endpoint") {
            Some(serde_json::Value::String(s)) => Some(s),
            Some(got) => {
                return Err(anyhow::anyhow!(
                    "Server '{name}': 'otlp-endpoint' must be a string, got {got}"
                ));
            }
            None => None,
        };

        let otlp_protocol = match properties.remove("otlp-protocol") {
            Some(serde_json::Value::String(s)) => s,
            Some(got) => {
                return Err(anyhow::anyhow!(
                    "Server '{name}': 'otlp-protocol' must be a string, got {got}"
                ));
            }
            None => "grpc".to_string(),
        };

        if !properties.is_empty() {
            let unknown: Vec<_> = properties.keys().collect();
            return Err(anyhow::anyhow!(
                "Server '{name}' has unknown properties: {unknown:?}"
            ));
        }

        self.servers.lock().unwrap().push(McpServerConfig {
            name,
            host,
            port,
            allowed_origins,
            tool_selector,
            propagate_request_meta,
            propagate_result_meta,
            otlp_endpoint,
            otlp_protocol,
        });
        Ok(Vec::new())
    }
}

// The direction of propagation. Determines which side of each entry
// (source / target) must conform to MCP `_meta` key syntax.
#[derive(Debug, Clone, Copy)]
enum PropagationDirection {
    // Inbound: source is the MCP `_meta` key on the request; target is the
    // key passed to the tool.
    Inbound,
    // Outbound: source is the key returned in tool result `meta`; target is
    // the MCP `_meta` key emitted on the `CallToolResult`.
    Outbound,
}

// Parse a request or result propagation property into Vec<PropagatedHeader>.
// Each entry is a string in the `"source"` or `"source as target"` form. The
// direction determines which side must conform to MCP `_meta` key syntax.
fn parse_propagated_meta_list(
    props: &mut PropertyMap,
    key: &str,
    direction: PropagationDirection,
    server_name: &str,
) -> Result<Vec<PropagatedHeader>> {
    let raw = match props.remove(key) {
        Some(serde_json::Value::Array(items)) => items
            .into_iter()
            .map(|v| match v {
                serde_json::Value::String(s) => Ok(s),
                other => Err(anyhow::anyhow!(
                    "Server '{server_name}': '{key}' entries must be strings, got {other}"
                )),
            })
            .collect::<Result<Vec<_>>>()?,
        Some(got) => {
            return Err(anyhow::anyhow!(
                "Server '{server_name}': '{key}' must be an array of strings, got {got}"
            ));
        }
        None => Vec::new(),
    };
    raw.into_iter()
        .map(|s| {
            let entry = PropagatedHeader::parse(&s)
                .map_err(|e| anyhow::anyhow!("Server '{server_name}': '{key}' entry '{s}': {e}"))?;
            let meta_side = match direction {
                PropagationDirection::Inbound => entry.source(),
                PropagationDirection::Outbound => entry.target(),
            };
            validate_mcp_meta_key(meta_side).map_err(|e| {
                anyhow::anyhow!(
                    "Server '{server_name}': '{key}' entry '{s}': '{meta_side}' is not a valid MCP _meta key: {e}"
                )
            })?;
            Ok(entry)
        })
        .collect()
}

// Validate an MCP `_meta` key per the spec (2025-11-25).
fn validate_mcp_meta_key(key: &str) -> std::result::Result<(), String> {
    if key.is_empty() {
        return Err("empty key".to_string());
    }
    let (prefix, name) = match key.rsplit_once('/') {
        Some((p, n)) => (Some(p), n),
        None => (None, key),
    };
    if let Some(prefix) = prefix {
        validate_meta_prefix(prefix)?;
    }
    validate_meta_name(name)?;
    Ok(())
}

fn validate_meta_prefix(prefix: &str) -> std::result::Result<(), String> {
    if prefix.is_empty() {
        return Err("prefix before '/' is empty".to_string());
    }
    for label in prefix.split('.') {
        validate_meta_label(label)?;
    }
    Ok(())
}

fn validate_meta_label(label: &str) -> std::result::Result<(), String> {
    let bytes = label.as_bytes();
    if bytes.is_empty() {
        return Err("empty prefix label".to_string());
    }
    if !bytes[0].is_ascii_alphabetic() {
        return Err(format!("prefix label '{label}' must start with a letter"));
    }
    if bytes.len() == 1 {
        return Ok(());
    }
    let last = *bytes.last().unwrap();
    if !last.is_ascii_alphanumeric() {
        return Err(format!(
            "prefix label '{label}' must end with a letter or digit"
        ));
    }
    for b in &bytes[1..bytes.len() - 1] {
        if !(b.is_ascii_alphanumeric() || *b == b'-') {
            return Err(format!(
                "prefix label '{label}' has invalid interior character"
            ));
        }
    }
    Ok(())
}

fn validate_meta_name(name: &str) -> std::result::Result<(), String> {
    if name.is_empty() {
        // Empty name is permitted.
        return Ok(());
    }
    let bytes = name.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        return Err(format!(
            "name '{name}' must begin with an alphanumeric character"
        ));
    }
    if bytes.len() == 1 {
        return Ok(());
    }
    let last = *bytes.last().unwrap();
    if !last.is_ascii_alphanumeric() {
        return Err(format!(
            "name '{name}' must end with an alphanumeric character"
        ));
    }
    for b in &bytes[1..bytes.len() - 1] {
        if !(b.is_ascii_alphanumeric() || matches!(*b, b'-' | b'_' | b'.')) {
            return Err(format!("name '{name}' has invalid interior character"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_handler() -> (McpServerConfigHandler, SharedConfig) {
        let config = shared_config();
        let handler = McpServerConfigHandler::new(Arc::clone(&config));
        (handler, config)
    }

    fn props(pairs: Vec<(&str, serde_json::Value)>) -> PropertyMap {
        pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
    }

    fn server(name: &str, properties: PropertyMap) -> GenericDefinition {
        GenericDefinition {
            category: "server".to_string(),
            name: name.to_string(),
            properties,
        }
    }

    #[test]
    fn parse_basic_server_defaults_to_all_tools() {
        let (mut handler, config) = make_handler();
        let properties = props(vec![
            ("type", serde_json::json!("mcp")),
            ("port", serde_json::json!(3001)),
        ]);

        handler
            .handle_definition(server("mcp", properties))
            .unwrap();

        let servers = config.lock().unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, "mcp");
        assert_eq!(servers[0].host, "127.0.0.1");
        assert_eq!(servers[0].port, 3001);
        assert!(servers[0].allowed_origins.is_none());
        assert!(servers[0].tool_selector.is_none());
        assert!(servers[0].propagate_request_meta.is_empty());
        assert!(servers[0].propagate_result_meta.is_empty());
    }

    #[test]
    fn parse_server_with_all_options() {
        let (mut handler, config) = make_handler();
        let properties = props(vec![
            ("type", serde_json::json!("mcp")),
            ("host", serde_json::json!("0.0.0.0")),
            ("port", serde_json::json!(8080)),
            (
                "allowed-origins",
                serde_json::json!(["example.com", "localhost"]),
            ),
            ("tool-selector", serde_json::json!("labels.domain=api")),
            (
                "propagate-request-meta",
                serde_json::json!(["com.example.x/foo", "com.example.y/bar as tracked-bar"]),
            ),
            (
                "propagate-result-meta",
                serde_json::json!(["x-ratelimit as com.example.tools/ratelimit"]),
            ),
            ("otlp-endpoint", serde_json::json!("http://localhost:4317")),
            ("otlp-protocol", serde_json::json!("http/protobuf")),
        ]);

        handler
            .handle_definition(server("api", properties))
            .unwrap();

        let servers = config.lock().unwrap();
        assert_eq!(servers[0].host, "0.0.0.0");
        assert_eq!(servers[0].port, 8080);
        assert_eq!(
            servers[0].allowed_origins.as_deref(),
            Some(["example.com".to_string(), "localhost".to_string()].as_slice())
        );
        assert!(servers[0].tool_selector.is_some());
        assert_eq!(servers[0].propagate_request_meta.len(), 2);
        assert_eq!(
            servers[0].propagate_request_meta[0].source(),
            "com.example.x/foo"
        );
        assert_eq!(
            servers[0].propagate_request_meta[0].target(),
            "com.example.x/foo"
        );
        assert_eq!(
            servers[0].propagate_request_meta[1].source(),
            "com.example.y/bar"
        );
        assert_eq!(servers[0].propagate_request_meta[1].target(), "tracked-bar");
        assert_eq!(servers[0].propagate_result_meta.len(), 1);
        assert_eq!(servers[0].propagate_result_meta[0].source(), "x-ratelimit");
        assert_eq!(
            servers[0].propagate_result_meta[0].target(),
            "com.example.tools/ratelimit"
        );
        assert_eq!(
            servers[0].otlp_endpoint.as_deref(),
            Some("http://localhost:4317")
        );
        assert_eq!(servers[0].otlp_protocol, "http/protobuf");
    }

    #[test]
    fn missing_port() {
        let (mut handler, _) = make_handler();
        let properties = props(vec![("type", serde_json::json!("mcp"))]);

        let result = handler.handle_definition(server("mcp", properties));
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("missing required 'port'")
        );
    }

    #[test]
    fn invalid_tool_selector_is_error() {
        let (mut handler, _) = make_handler();
        let properties = props(vec![
            ("type", serde_json::json!("mcp")),
            ("port", serde_json::json!(3001)),
            ("tool-selector", serde_json::json!("")),
        ]);

        let err = handler
            .handle_definition(server("mcp", properties))
            .unwrap_err()
            .to_string();
        assert!(err.contains("invalid tool-selector"), "unexpected: {err}");
    }

    #[test]
    fn propagate_request_meta_non_string_entry_is_error() {
        let (mut handler, _) = make_handler();
        let properties = props(vec![
            ("type", serde_json::json!("mcp")),
            ("port", serde_json::json!(3001)),
            ("propagate-request-meta", serde_json::json!(["num", 42])),
        ]);
        let err = handler
            .handle_definition(server("mcp", properties))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("'propagate-request-meta' entries must be strings"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn propagate_request_meta_invalid_meta_key_source_is_error() {
        let (mut handler, _) = make_handler();
        let properties = props(vec![
            ("type", serde_json::json!("mcp")),
            ("port", serde_json::json!(3001)),
            (
                "propagate-request-meta",
                serde_json::json!(["-bad-prefix/x"]),
            ),
        ]);
        let err = handler
            .handle_definition(server("mcp", properties))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("not a valid MCP _meta key"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn propagate_result_meta_invalid_meta_key_target_is_error() {
        let (mut handler, _) = make_handler();
        let properties = props(vec![
            ("type", serde_json::json!("mcp")),
            ("port", serde_json::json!(3001)),
            (
                "propagate-result-meta",
                serde_json::json!(["x-source as bad-name-"]),
            ),
        ]);
        let err = handler
            .handle_definition(server("mcp", properties))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("not a valid MCP _meta key"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn propagate_meta_accepts_reserved_mcp_prefix() {
        let (mut handler, _) = make_handler();
        let properties = props(vec![
            ("type", serde_json::json!("mcp")),
            ("port", serde_json::json!(3001)),
            (
                "propagate-request-meta",
                serde_json::json!(["io.modelcontextprotocol/related-task"]),
            ),
        ]);
        handler
            .handle_definition(server("mcp", properties))
            .unwrap();
    }

    #[test]
    fn selector_matches_mcp_type() {
        let handler = McpServerConfigHandler::new(shared_config());
        let claims = handler.claimed_categories();
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].category, "server");
        assert!(claims[0].selector.is_some());

        let selector = claims[0].selector.as_ref().unwrap();
        let mut matching = HashMap::new();
        matching.insert("type".to_string(), Some("mcp".to_string()));
        assert!(selector.matches(&matching));

        let mut non_matching = HashMap::new();
        non_matching.insert("type".to_string(), Some("http".to_string()));
        assert!(!selector.matches(&non_matching));
    }

    #[test]
    fn unknown_server_property() {
        for key in ["component-selector", "tool", "bogus"] {
            let (mut handler, _) = make_handler();
            let properties = props(vec![
                ("type", serde_json::json!("mcp")),
                ("port", serde_json::json!(3001)),
                (key, serde_json::json!("value")),
            ]);

            let result = handler.handle_definition(server("mcp", properties));
            assert!(result.is_err(), "expected '{key}' to be rejected");
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("unknown properties")
            );
        }
    }

    #[test]
    fn wildcard_allowed_origins() {
        let (mut handler, config) = make_handler();
        let properties = props(vec![
            ("type", serde_json::json!("mcp")),
            ("port", serde_json::json!(3001)),
            ("allowed-origins", serde_json::json!("*")),
            ("tool-selector", serde_json::json!("labels.mcp=true")),
        ]);

        handler
            .handle_definition(server("mcp", properties))
            .unwrap();

        let servers = config.lock().unwrap();
        assert_eq!(
            servers[0].allowed_origins.as_deref(),
            Some(["*".to_string()].as_slice())
        );
        assert!(servers[0].tool_selector.is_some());
    }
}
