//! `[tool]` and `[toolset]`.

use anyhow::{Result, bail};
use composable_runtime::{Definition, PropertyMap};
use serde_json::{Map, Value, json};

use super::{ADAPTER_OPTIONS, component, generic};

/// Adapts a `composable:runtime/function` to `composable:tools/tool`.
pub(super) const TOOL_ADAPTER: &str = "oci://ghcr.io/modulewise/component/tool-adapter:0.2.0";

/// Generates a `composable:tools/toolset` over named tools and toolsets.
const TOOLSET_FACTORY: &str = "oci://ghcr.io/modulewise/component/toolset-factory:0.1.2";

/// The `[function]` options a `[tool]` passes through.
const FUNCTION_OPTIONS: [&str; 2] = ["function", "world"];

pub(super) fn tool(name: &str, properties: &mut PropertyMap) -> Result<Vec<Definition>> {
    let target = match properties.remove("target") {
        Some(Value::String(target)) => target,
        Some(got) => bail!("Tool '{name}': 'target' must be a string, got {got}"),
        None => bail!("Tool '{name}' is missing required 'target'"),
    };
    let function = format!("_{name}-function");

    let mut function_properties = Map::from_iter([("target".to_string(), json!(target))]);
    for option in FUNCTION_OPTIONS {
        if let Some(value) = properties.remove(option) {
            function_properties.insert(option.to_string(), value);
        }
    }
    let mut adapter_config = Map::from_iter([("name".to_string(), json!(name))]);
    for option in ADAPTER_OPTIONS {
        if let Some(value) = properties.remove(option) {
            adapter_config.insert(option.to_string(), value);
        }
    }

    Ok(vec![
        component(
            name,
            json!({ "uri": TOOL_ADAPTER, "imports": [function], "config": adapter_config }),
        ),
        generic("function", &function, Value::Object(function_properties)),
    ])
}

pub(super) fn toolset(name: &str, properties: &mut PropertyMap) -> Result<Vec<Definition>> {
    let tools = names(name, "tools", properties)?;
    let toolsets = names(name, "toolsets", properties)?;
    let factory = format!("_{name}-factory");

    // The toolset-factory reads each as a comma-separated list, absent if empty.
    let mut factory_config = Map::new();
    for (key, members) in [("tools", &tools), ("toolsets", &toolsets)] {
        if !members.is_empty() {
            factory_config.insert(key.to_string(), json!(members.join(",")));
        }
    }
    let imports: Vec<&String> = tools.iter().chain(&toolsets).collect();

    Ok(vec![
        component(
            name,
            json!({ "uri": format!("factory:{factory}"), "imports": imports }),
        ),
        component(
            &factory,
            json!({ "uri": TOOLSET_FACTORY, "config": factory_config }),
        ),
    ])
}

/// A list of component names, or empty if absent.
fn names(name: &str, key: &str, properties: &mut PropertyMap) -> Result<Vec<String>> {
    match properties.remove(key) {
        None => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .into_iter()
            .map(|item| match item {
                Value::String(member) => Ok(member),
                got => bail!("Toolset '{name}': '{key}' must list names, got {got}"),
            })
            .collect(),
        Some(got) => bail!("Toolset '{name}': '{key}' must be a list of names, got {got}"),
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
    fn a_tool_is_an_adapter_over_a_function() {
        let produced = ToolConfigHandler::default()
            .handle_definition(definition(
                "tool",
                "forecast",
                json!({ "target": "weather", "description": "The forecast" }),
            ))
            .unwrap();

        assert_eq!(
            components(&produced)["forecast"],
            json!({
                "uri": TOOL_ADAPTER,
                "imports": ["_forecast-function"],
                "config": { "name": "forecast", "description": "The forecast" },
            })
        );
        assert_eq!(
            functions(&produced)["_forecast-function"],
            json!({ "target": "weather" })
        );
        assert_eq!(produced.len(), 2);
    }

    #[test]
    fn a_tool_passes_its_options_to_the_function_and_the_adapter() {
        let produced = ToolConfigHandler::default()
            .handle_definition(definition(
                "tool",
                "forecast",
                json!({
                    "target": "weather",
                    "function": "daily",
                    "world": "forecaster",
                    "read-only-hint": true,
                    "request-meta": { "units": "x-units" },
                }),
            ))
            .unwrap();

        assert_eq!(
            functions(&produced)["_forecast-function"],
            json!({ "target": "weather", "function": "daily", "world": "forecaster" })
        );
        assert_eq!(
            components(&produced)["forecast"]["config"],
            json!({
                "name": "forecast",
                "read-only-hint": true,
                "request-meta": { "units": "x-units" },
            })
        );
    }

    #[test]
    fn a_tool_requires_a_target() {
        let error = ToolConfigHandler::default()
            .handle_definition(definition("tool", "forecast", json!({})))
            .unwrap_err()
            .to_string();
        assert!(error.contains("missing required 'target'"), "{error}");
    }

    #[test]
    fn a_toolset_is_generated_over_its_members() {
        let produced = ToolConfigHandler::default()
            .handle_definition(definition(
                "toolset",
                "outlook",
                json!({ "tools": ["forecast", "alerts"], "toolsets": ["warnings"] }),
            ))
            .unwrap();
        let components = components(&produced);

        assert_eq!(
            components["outlook"],
            json!({
                "uri": "factory:_outlook-factory",
                "imports": ["forecast", "alerts", "warnings"],
            })
        );
        assert_eq!(
            components["_outlook-factory"],
            json!({
                "uri": TOOLSET_FACTORY,
                "config": { "tools": "forecast,alerts", "toolsets": "warnings" },
            })
        );
        assert_eq!(produced.len(), 2);
    }

    #[test]
    fn a_toolset_leaves_out_an_empty_member_list() {
        let produced = ToolConfigHandler::default()
            .handle_definition(definition(
                "toolset",
                "outlook",
                json!({ "tools": ["forecast"] }),
            ))
            .unwrap();
        assert_eq!(
            components(&produced)["_outlook-factory"]["config"],
            json!({ "tools": "forecast" })
        );
    }

    #[test]
    fn a_toolset_can_be_completely_empty() {
        for properties in [json!({}), json!({ "tools": [], "toolsets": [] })] {
            let produced = ToolConfigHandler::default()
                .handle_definition(definition("toolset", "outlook", properties.clone()))
                .unwrap();
            let components = components(&produced);

            assert_eq!(
                components["outlook"],
                json!({ "uri": "factory:_outlook-factory", "imports": [] }),
                "{properties}"
            );
            assert_eq!(
                components["_outlook-factory"],
                json!({ "uri": TOOLSET_FACTORY, "config": {} }),
                "{properties}"
            );
            assert_eq!(produced.len(), 2, "{properties}");
        }
    }
}
