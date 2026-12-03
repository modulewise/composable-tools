//! `[http-tool]` and `[http-toolset]` describe HTTP endpoints by URI templates
//! where each endpoint becomes a function of a component the url-api-factory
//! generates.

use anyhow::{Result, bail};
use composable_runtime::{Definition, PropertyMap};
use serde_json::{Map, Value, json};

use super::tool::{tool, toolset};
use super::{ADAPTER_OPTIONS, HTTP_CLIENT, capability, component};

/// Generates a component with one typed function per configured HTTP endpoint.
const URL_API_FACTORY: &str = "oci://ghcr.io/modulewise/component/url-api-factory:0.1.0";

/// Expands a URI template with typed values and sends the request, for the
/// components the url-api-factory generates.
const TEMPLATED_HTTP_CLIENT: &str =
    "oci://ghcr.io/modulewise/component/templated-http-client:0.1.0";

/// Reads JSON into WIT values, for the components the url-api-factory
/// generates.
const JSON_MAPPER: &str = "oci://ghcr.io/modulewise/component/json-mapper:0.4.0";

/// The templated HTTP client every API's component imports, emitted once.
const API_TEMPLATED_HTTP_CLIENT_NAME: &str = "_api-templated-http-client";

/// The HTTP client behind the templated HTTP client, emitted once.
const API_HTTP_CLIENT_NAME: &str = "_api-http-client";

/// The JSON mapper every API's component imports, emitted once.
const API_JSON_MAPPER_NAME: &str = "_api-json-mapper";

/// The `wasi:http` capability of the API HTTP client, emitted once.
const API_HTTP_NAME: &str = "_api-http";

/// The url-api-factory options an `[http-tool]` or `[http-toolset]` passes
/// through.
const FACTORY_OPTIONS: [&str; 6] = [
    "package",
    "interface",
    "types",
    "names",
    "overrides",
    "headers",
];

/// One function, and the tool over it, from `template` and `result`, and the
/// tool-adapter options.
pub(super) fn http_tool(name: &str, properties: &mut PropertyMap) -> Result<Vec<Definition>> {
    let kind = "HTTP tool";
    let base_url = base_url(kind, name, properties)?;
    let endpoint = endpoint(kind, name, name, base_url.as_deref(), properties)?;
    let api = format!("_{name}-api");

    let mut tool_properties = PropertyMap::new();
    tool_properties.insert("target".to_string(), json!(api));
    tool_properties.insert("function".to_string(), json!(name));
    for option in ADAPTER_OPTIONS {
        if let Some(value) = properties.remove(option) {
            tool_properties.insert(option.to_string(), value);
        }
    }

    let endpoints = Map::from_iter([(name.to_string(), endpoint)]);
    let mut definitions = api_component(name, factory_config(endpoints, properties));
    definitions.extend(tool(name, &mut tool_properties)?);
    Ok(definitions)
}

/// A function per entry in `endpoints`, a tool over each named for its entry,
/// and a toolset of those tools.
pub(super) fn http_toolset(name: &str, properties: &mut PropertyMap) -> Result<Vec<Definition>> {
    let kind = "HTTP toolset";
    let base_url = base_url(kind, name, properties)?;
    let entries = match properties.remove("endpoints") {
        Some(Value::Object(entries)) if !entries.is_empty() => entries,
        Some(Value::Object(_)) | None => {
            bail!("{kind} '{name}' needs at least one entry in 'endpoints'")
        }
        Some(got) => bail!("{kind} '{name}': 'endpoints' must be a table, got {got}"),
    };
    let api = format!("_{name}-api");

    let mut endpoints = Map::new();
    let mut tools = Vec::new();
    let mut definitions = Vec::new();
    for (function, entry) in entries {
        let Value::Object(entry) = entry else {
            bail!("{kind} '{name}': endpoint '{function}' must be a table, got {entry}");
        };
        let mut entry: PropertyMap = entry.into_iter().collect();
        let endpoint = endpoint(kind, name, &function, base_url.as_deref(), &mut entry)?;

        let mut tool_properties = PropertyMap::new();
        tool_properties.insert("target".to_string(), json!(api));
        tool_properties.insert("function".to_string(), json!(function));
        for option in ADAPTER_OPTIONS {
            if let Some(value) = entry.remove(option) {
                tool_properties.insert(option.to_string(), value);
            }
        }
        if let Some(unknown) = entry.keys().next() {
            bail!("{kind} '{name}': endpoint '{function}' has an unknown property '{unknown}'");
        }

        definitions.extend(tool(&function, &mut tool_properties)?);
        endpoints.insert(function.clone(), endpoint);
        tools.push(json!(function));
    }

    let mut toolset_properties = PropertyMap::new();
    toolset_properties.insert("tools".to_string(), Value::Array(tools));

    definitions.extend(api_component(name, factory_config(endpoints, properties)));
    definitions.extend(toolset(name, &mut toolset_properties)?);
    Ok(definitions)
}

/// The optional `base-url`, an `http` or `https` URL that relative templates
/// are joined to.
fn base_url(kind: &str, name: &str, properties: &mut PropertyMap) -> Result<Option<String>> {
    match properties.remove("base-url") {
        None => Ok(None),
        Some(Value::String(url)) if url.starts_with("http://") || url.starts_with("https://") => {
            Ok(Some(url.trim_end_matches('/').to_string()))
        }
        Some(Value::String(url)) => {
            bail!("{kind} '{name}': 'base-url' must be an http or https URL, got '{url}'")
        }
        Some(got) => bail!("{kind} '{name}': 'base-url' must be a string, got {got}"),
    }
}

/// The url-api-factory's entry for `function`, with its `template` and its
/// `result`. The template is a request line whose URI is joined to `base_url`
/// when it is a path.
fn endpoint(
    kind: &str,
    name: &str,
    function: &str,
    base_url: Option<&str>,
    properties: &mut PropertyMap,
) -> Result<Value> {
    let template = match properties.remove("template") {
        Some(Value::String(template)) => template,
        Some(got) => bail!("{kind} '{name}': '{function}' template must be a string, got {got}"),
        None => bail!("{kind} '{name}': '{function}' is missing required 'template'"),
    };
    let Some((method, uri)) = template.trim().split_once(char::is_whitespace) else {
        bail!(
            "{kind} '{name}': '{function}' template must be 'METHOD uri-template', got '{template}'"
        );
    };
    let uri = uri.trim();
    let uri = match (uri.starts_with('/'), base_url) {
        (true, Some(base_url)) => format!("{base_url}{uri}"),
        (true, None) => bail!(
            "{kind} '{name}': '{function}' template is a path, which needs a 'base-url', got '{uri}'"
        ),
        (false, _) => uri.to_string(),
    };

    let mut endpoint = Map::from_iter([("template".to_string(), json!(format!("{method} {uri}")))]);
    match properties.remove("result") {
        None => {}
        Some(Value::String(result)) => {
            endpoint.insert("result".to_string(), json!(result));
        }
        Some(got) => bail!("{kind} '{name}': '{function}' result must be a string, got {got}"),
    }
    Ok(Value::Object(endpoint))
}

/// The url-api-factory's config, holding its `endpoints` and the options
/// passed through from `properties`.
fn factory_config(
    endpoints: Map<String, Value>,
    properties: &mut PropertyMap,
) -> Map<String, Value> {
    let mut config = Map::new();
    for option in FACTORY_OPTIONS {
        if let Some(value) = properties.remove(option) {
            config.insert(option.to_string(), value);
        }
    }
    config.insert("endpoints".to_string(), Value::Object(endpoints));
    config
}

/// The component `_NAME-api`, which the url-api-factory `_NAME-api-factory`
/// generates from `config`. The url-api-factory imports the JSON mapper only
/// when an endpoint has a typed `result`, so the mapper is imported only then.
fn api_component(name: &str, config: Map<String, Value>) -> Vec<Definition> {
    let api = format!("_{name}-api");
    let factory = format!("_{name}-api-factory");
    let typed = config
        .get("endpoints")
        .and_then(Value::as_object)
        .is_some_and(|endpoints| {
            endpoints
                .values()
                .any(|endpoint| endpoint.get("result").is_some())
        });
    let mut imports = vec![API_TEMPLATED_HTTP_CLIENT_NAME];
    if typed {
        imports.push(API_JSON_MAPPER_NAME);
    }
    vec![
        component(
            &api,
            json!({ "uri": format!("factory:{factory}"), "imports": imports }),
        ),
        component(
            &factory,
            json!({ "uri": URL_API_FACTORY, "config": config }),
        ),
    ]
}

/// The clients and capability every API's component shares.
pub(super) fn api_shared() -> Vec<Definition> {
    vec![
        component(
            API_TEMPLATED_HTTP_CLIENT_NAME,
            json!({ "uri": TEMPLATED_HTTP_CLIENT, "imports": [API_HTTP_CLIENT_NAME] }),
        ),
        component(
            API_HTTP_CLIENT_NAME,
            json!({ "uri": HTTP_CLIENT, "imports": [API_HTTP_NAME] }),
        ),
        component(API_JSON_MAPPER_NAME, json!({ "uri": JSON_MAPPER })),
        capability(API_HTTP_NAME, json!({ "type": "wasi:http" })),
    ]
}

#[cfg(test)]
mod tests {
    use composable_runtime::ConfigHandler;
    use serde_json::json;

    use super::*;
    use crate::config::ToolConfigHandler;
    use crate::config::test_support::*;
    use crate::config::tool::TOOL_ADAPTER;

    #[test]
    fn an_http_toolset_is_a_toolset_of_a_tool_per_endpoint_over_a_generated_component() {
        let produced = ToolConfigHandler::default()
            .handle_definition(definition(
                "http-toolset",
                "weather",
                json!({
                    "base-url": "https://api.weather.gov/",
                    "types": "record point { grid-id: string }",
                    "names": { "fields": "camelCase" },
                    "headers": { "User-Agent": "(example)" },
                    "endpoints": {
                        "get-point": {
                            "template": "GET /points/{latitude:f64},{longitude:f64}",
                            "result": "point",
                            "description": "The grid point at a latitude and longitude",
                        },
                        "get-alerts": {
                            "template": "GET https://api.weather.gov/alerts/active/area/{area}",
                            "read-only-hint": true,
                        },
                    },
                }),
            ))
            .unwrap();
        let components = components(&produced);

        assert_eq!(
            components["_weather-api-factory"],
            json!({
                "uri": URL_API_FACTORY,
                "config": {
                    "types": "record point { grid-id: string }",
                    "names": { "fields": "camelCase" },
                    "headers": { "User-Agent": "(example)" },
                    "endpoints": {
                        "get-point": {
                            "template": "GET https://api.weather.gov/points/{latitude:f64},{longitude:f64}",
                            "result": "point",
                        },
                        "get-alerts": {
                            "template": "GET https://api.weather.gov/alerts/active/area/{area}",
                        },
                    },
                },
            })
        );
        assert_eq!(
            components["_weather-api"],
            json!({
                "uri": "factory:_weather-api-factory",
                "imports": [API_TEMPLATED_HTTP_CLIENT_NAME, API_JSON_MAPPER_NAME],
            })
        );
        assert_eq!(
            components["get-point"]["config"],
            json!({ "name": "get-point", "description": "The grid point at a latitude and longitude" })
        );
        assert_eq!(
            functions(&produced)["_get-point-function"],
            json!({ "target": "_weather-api", "function": "get-point" })
        );
        assert_eq!(
            components["get-alerts"]["config"],
            json!({ "name": "get-alerts", "read-only-hint": true })
        );
        // The toolset lists its tools in the order of the endpoints.
        assert_eq!(
            components["weather"],
            json!({ "uri": "factory:_weather-factory", "imports": ["get-point", "get-alerts"] })
        );
        assert_eq!(
            components["_weather-factory"]["config"],
            json!({ "tools": "get-point,get-alerts" })
        );
        // The first HTTP definition also produces the shared clients and
        // capability.
        assert_eq!(produced.len(), 2 * 2 + 2 + 2 + api_shared().len());
    }

    #[test]
    fn an_http_tool_is_one_tool_over_a_generated_component_with_one_function() {
        let produced = ToolConfigHandler::default()
            .handle_definition(definition(
                "http-tool",
                "get-alerts",
                json!({
                    "template": "GET https://api.weather.gov/alerts/active/area/{area}",
                    "description": "Active alerts in a state",
                }),
            ))
            .unwrap();
        let components = components(&produced);

        // An endpoint without a typed `result` returns the body itself, so the
        // generated component imports no JSON mapper.
        assert_eq!(
            components["_get-alerts-api"]["imports"],
            json!([API_TEMPLATED_HTTP_CLIENT_NAME])
        );
        assert_eq!(
            components["_get-alerts-api-factory"]["config"],
            json!({
                "endpoints": {
                    "get-alerts": { "template": "GET https://api.weather.gov/alerts/active/area/{area}" },
                },
            })
        );
        assert_eq!(
            components["get-alerts"],
            json!({
                "uri": TOOL_ADAPTER,
                "imports": ["_get-alerts-function"],
                "config": { "name": "get-alerts", "description": "Active alerts in a state" },
            })
        );
        assert_eq!(
            functions(&produced)["_get-alerts-function"],
            json!({ "target": "_get-alerts-api", "function": "get-alerts" })
        );
        assert_eq!(produced.len(), 2 + 2 + api_shared().len());
    }

    #[test]
    fn the_http_clients_and_capability_are_emitted_only_once_and_shared() {
        let mut handler = ToolConfigHandler::default();
        let first = handler
            .handle_definition(definition(
                "http-tool",
                "get-alerts",
                json!({ "template": "GET https://api.weather.gov/alerts/active/area/{area}" }),
            ))
            .unwrap();
        let second = handler
            .handle_definition(definition(
                "http-toolset",
                "weather",
                json!({
                    "endpoints": { "get-point": { "template": "GET https://api.weather.gov/points/{p}" } },
                }),
            ))
            .unwrap();

        let shared = components(&first);
        assert_eq!(
            shared[API_TEMPLATED_HTTP_CLIENT_NAME],
            json!({ "uri": TEMPLATED_HTTP_CLIENT, "imports": [API_HTTP_CLIENT_NAME] })
        );
        assert_eq!(
            shared[API_HTTP_CLIENT_NAME],
            json!({ "uri": HTTP_CLIENT, "imports": [API_HTTP_NAME] })
        );
        assert_eq!(shared[API_JSON_MAPPER_NAME], json!({ "uri": JSON_MAPPER }));
        assert_eq!(
            capabilities(&first)[API_HTTP_NAME],
            json!({ "type": "wasi:http" })
        );
        assert!(!components(&second).contains_key(API_HTTP_CLIENT_NAME));
        assert!(capabilities(&second).is_empty());
    }

    #[test]
    fn a_path_template_needs_a_base_url() {
        let error = ToolConfigHandler::default()
            .handle_definition(definition(
                "http-tool",
                "get-alerts",
                json!({ "template": "GET /alerts/active/area/{area}" }),
            ))
            .unwrap_err()
            .to_string();
        assert!(error.contains("which needs a 'base-url'"), "{error}");
    }

    #[test]
    fn a_template_needs_a_method_and_a_uri() {
        let error = ToolConfigHandler::default()
            .handle_definition(definition(
                "http-tool",
                "get-alerts",
                json!({ "template": "https://api.weather.gov/alerts" }),
            ))
            .unwrap_err()
            .to_string();
        assert!(error.contains("must be 'METHOD uri-template'"), "{error}");
    }

    #[test]
    fn a_base_url_must_be_http() {
        let error = ToolConfigHandler::default()
            .handle_definition(definition(
                "http-tool",
                "get-alerts",
                json!({ "base-url": "api.weather.gov", "template": "GET /alerts" }),
            ))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("'base-url' must be an http or https URL"),
            "{error}"
        );
    }

    #[test]
    fn an_http_toolset_needs_endpoints_with_known_properties() {
        for (endpoints, expected) in [
            (json!(null), "needs at least one entry in 'endpoints'"),
            (json!({}), "needs at least one entry in 'endpoints'"),
            (
                json!({ "get-point": "GET /points" }),
                "endpoint 'get-point' must be a table",
            ),
            (
                json!({ "get-point": { "template": "GET https://api.weather.gov/points", "target": "x" } }),
                "endpoint 'get-point' has an unknown property 'target'",
            ),
        ] {
            let mut properties = json!({});
            if !endpoints.is_null() {
                properties["endpoints"] = endpoints;
            }
            let error = ToolConfigHandler::default()
                .handle_definition(definition("http-toolset", "weather", properties))
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected), "{error}");
        }
    }
}
