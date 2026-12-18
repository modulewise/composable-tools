//! The config handler for tools, each pair of categories in its own module:
//! - `[tool]` and `[toolset]` (`tool`)
//! - `[mcp-tool]` and `[mcp-toolset]` (`mcp`)
//! - `[http-tool]` and `[http-toolset]` (`http`)

mod http;
mod mcp;
mod tool;

use std::collections::HashMap;

use anyhow::{Result, bail};
use composable_runtime::{CategoryClaim, ConfigHandler, Definition, GenericDefinition};
use serde_json::Value;

/// An HTTP client over `wasi:http`.
pub(super) const HTTP_CLIENT: &str = "oci://ghcr.io/componentized/http/client:0.1.0";

/// The tool-adapter options a `[tool]` passes through.
pub(super) const ADAPTER_OPTIONS: [&str; 9] = [
    "description",
    "title",
    "read-only-hint",
    "destructive-hint",
    "idempotent-hint",
    "open-world-hint",
    "spec-version",
    "request-meta",
    "response-meta",
];

/// Handles `[tool.NAME]`, `[toolset.NAME]`, `[mcp-tool.NAME]`,
/// `[mcp-toolset.NAME]`, `[http-tool.NAME]` and `[http-toolset.NAME]`
/// definitions.
///
/// A tool is a tool-adapter named `NAME` over a `[function]` for its
/// `target`. A toolset is a component named `NAME`, generated over its `tools`
/// and/or `toolsets`. An MCP tool or toolset is a component named `NAME`
/// composed with an MCP client and an HTTP client, for its `server-url`. An
/// HTTP tool or toolset is a component the url-api-factory generates, with a
/// function per endpoint, and a tool over each function. An HTTP tool is one
/// tool named `NAME`, and an HTTP toolset is a toolset named `NAME` of a tool
/// per endpoint.
#[derive(Default)]
pub(crate) struct ToolConfigHandler {
    mcp_shared_emitted: bool,
    http_shared_emitted: bool,
}

impl ConfigHandler for ToolConfigHandler {
    fn claimed_categories(&self) -> Vec<CategoryClaim> {
        vec![
            CategoryClaim::all("tool"),
            CategoryClaim::all("toolset"),
            CategoryClaim::all("mcp-tool"),
            CategoryClaim::all("mcp-toolset"),
            CategoryClaim::all("http-tool"),
            CategoryClaim::all("http-toolset"),
        ]
    }

    fn claimed_properties(&self) -> HashMap<&str, &[&str]> {
        const TOOL: [&str; 13] = [
            "target",
            "function",
            "world",
            "description",
            "title",
            "read-only-hint",
            "destructive-hint",
            "idempotent-hint",
            "open-world-hint",
            "spec-version",
            "request-meta",
            "response-meta",
            "labels",
        ];
        const HTTP_TOOL: [&str; 19] = [
            "base-url",
            "template",
            "result",
            "package",
            "interface",
            "types",
            "names",
            "overrides",
            "headers",
            "description",
            "title",
            "read-only-hint",
            "destructive-hint",
            "idempotent-hint",
            "open-world-hint",
            "spec-version",
            "request-meta",
            "response-meta",
            "labels",
        ];
        const HTTP_TOOLSET: [&str; 9] = [
            "base-url",
            "endpoints",
            "package",
            "interface",
            "types",
            "names",
            "overrides",
            "headers",
            "labels",
        ];
        HashMap::from([
            ("tool", TOOL.as_slice()),
            ("toolset", ["tools", "toolsets", "labels"].as_slice()),
            ("mcp-tool", ["server-url", "tool-name", "labels"].as_slice()),
            ("mcp-toolset", ["server-url", "labels"].as_slice()),
            ("http-tool", HTTP_TOOL.as_slice()),
            ("http-toolset", HTTP_TOOLSET.as_slice()),
        ])
    }

    fn handle_definition(&mut self, definition: GenericDefinition) -> Result<Vec<Definition>> {
        let GenericDefinition {
            category,
            name,
            mut properties,
        } = definition;
        let labels = properties.remove("labels");
        let mut definitions = match category.as_str() {
            "tool" => tool::tool(&name, &mut properties)?,
            "toolset" => tool::toolset(&name, &mut properties)?,
            "mcp-tool" => with_shared(
                &mut self.mcp_shared_emitted,
                mcp::mcp_tool(&name, &mut properties)?,
                mcp::mcp_shared,
            ),
            "mcp-toolset" => with_shared(
                &mut self.mcp_shared_emitted,
                mcp::mcp_toolset(&name, &mut properties)?,
                mcp::mcp_shared,
            ),
            "http-tool" => with_shared(
                &mut self.http_shared_emitted,
                http::http_tool(&name, &mut properties)?,
                http::api_shared,
            ),
            "http-toolset" => with_shared(
                &mut self.http_shared_emitted,
                http::http_toolset(&name, &mut properties)?,
                http::api_shared,
            ),
            other => bail!("ToolConfigHandler received unexpected category '{other}'"),
        };
        if let Some(labels) = labels {
            for def in &mut definitions {
                if let Definition::Generic(generic) = def
                    && generic.category == "component"
                    && generic.name == name
                {
                    generic.properties.insert("labels".to_string(), labels);
                    break;
                }
            }
        }
        Ok(definitions)
    }
}

/// `definitions`, followed by the `shared` definitions unless `emitted` says
/// they were emitted already.
fn with_shared(
    emitted: &mut bool,
    mut definitions: Vec<Definition>,
    shared: fn() -> Vec<Definition>,
) -> Vec<Definition> {
    if !*emitted {
        *emitted = true;
        definitions.extend(shared());
    }
    definitions
}

/// A `[component.NAME]` definition, for the core component handler.
pub(super) fn component(name: &str, properties: Value) -> Definition {
    generic("component", name, properties)
}

/// A `[capability.NAME]` definition, for the core capability handler.
pub(super) fn capability(name: &str, properties: Value) -> Definition {
    generic("capability", name, properties)
}

/// A `[CATEGORY.NAME]` definition, for the handler of its category.
pub(super) fn generic(category: &str, name: &str, properties: Value) -> Definition {
    let Value::Object(properties) = properties else {
        unreachable!("{category} properties are an object");
    };
    Definition::Generic(GenericDefinition {
        category: category.to_string(),
        name: name.to_string(),
        properties: properties.into_iter().collect(),
    })
}

#[cfg(test)]
pub(super) mod test_support {
    use std::collections::HashMap;

    use composable_runtime::{Definition, GenericDefinition};
    use serde_json::Value;

    pub(crate) fn definition(category: &str, name: &str, properties: Value) -> GenericDefinition {
        let Value::Object(properties) = properties else {
            panic!("properties must be an object");
        };
        GenericDefinition {
            category: category.to_string(),
            name: name.to_string(),
            properties: properties.into_iter().collect(),
        }
    }

    /// The `[component.*]` definitions produced, by name.
    pub(crate) fn components(produced: &[Definition]) -> HashMap<String, Value> {
        produced_in("component", produced)
    }

    /// The `[function.*]` definitions produced, by name.
    pub(crate) fn functions(produced: &[Definition]) -> HashMap<String, Value> {
        produced_in("function", produced)
    }

    /// The `[capability.*]` definitions produced, by name.
    pub(crate) fn capabilities(produced: &[Definition]) -> HashMap<String, Value> {
        produced_in("capability", produced)
    }

    /// The `[CATEGORY.*]` definitions produced, by name.
    pub(crate) fn produced_in(category: &str, produced: &[Definition]) -> HashMap<String, Value> {
        produced
            .iter()
            .filter_map(|produced| match produced {
                Definition::Generic(definition) if definition.category == category => Some((
                    definition.name.clone(),
                    Value::Object(definition.properties.clone().into_iter().collect()),
                )),
                Definition::Generic(_) => None,
                other => panic!("expected a generic definition, got {other:?}"),
            })
            .collect()
    }

    #[test]
    fn labels_are_forwarded_to_the_primary_component() {
        use super::ToolConfigHandler;
        use composable_runtime::ConfigHandler;
        use serde_json::json;

        let labels = json!({ "mcp": "true", "domain": "weather" });
        let cases = [
            (
                "tool",
                "greet",
                json!({ "target": "hello", "labels": labels }),
            ),
            (
                "toolset",
                "bundle",
                json!({ "tools": ["greet"], "labels": labels }),
            ),
            (
                "mcp-tool",
                "remote-greet",
                json!({ "server-url": "http://localhost:3001/mcp", "labels": labels }),
            ),
            (
                "mcp-toolset",
                "remote-set",
                json!({ "server-url": "http://localhost:3001/mcp", "labels": labels }),
            ),
            (
                "http-tool",
                "forecast",
                json!({ "template": "GET https://example.com/forecast", "labels": labels }),
            ),
            (
                "http-toolset",
                "weather",
                json!({
                    "base-url": "https://example.com",
                    "endpoints": { "forecast": { "template": "GET /forecast" } },
                    "labels": labels
                }),
            ),
        ];

        for (category, name, properties) in cases {
            let mut handler = ToolConfigHandler::default();
            assert!(
                handler.claimed_properties()[category].contains(&"labels"),
                "{category} should claim 'labels'"
            );
            let produced = handler
                .handle_definition(definition(category, name, properties))
                .unwrap();
            let comps = components(&produced);
            assert_eq!(
                comps[name]["labels"], labels,
                "{category}.{name} should forward labels"
            );
        }
    }
}
