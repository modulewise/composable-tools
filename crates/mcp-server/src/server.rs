//! MCP server: serves `tools/list` and `tools/call` over Streamable HTTP.
//!
//! Each server wraps a `HostToolset` of components exporting
//! `composable:tools/tool` or `composable:tools/toolset`. On `tools/call`:
//!
//! 1. Validate `arguments` against the tool's input schema.
//! 2. Forward `arguments` and `_meta` entries selected by
//!    `propagate-request-meta` (plus tracing keys from `PROPAGATION_CONTEXT`)
//!    to `HostToolset::call`.
//! 3. Validate any returned `structuredContent` against the tool's output
//!    schema and emit `_meta` entries selected by `propagate-result-meta`.
//!
//! Trace context is extracted from `_meta` (`traceparent` / `tracestate` /
//! `baggage`) on the request side and passed into component invocations through
//! the `PROPAGATION_CONTEXT` task-local.

use anyhow::Result;
use opentelemetry::KeyValue;
use opentelemetry::propagation::TextMapPropagator;
use opentelemetry::trace::{Span, SpanKind, Status, Tracer, TracerProvider as _};
use opentelemetry_otlp::{SpanExporter, WithExportConfig};
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::{BatchSpanProcessor, SdkTracerProvider};
use rmcp::{
    ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, JsonObject,
        ListToolsResult, MetaObject, PaginatedRequestParams, ProtocolVersion, ServerCapabilities,
        ServerConfig, Tool,
    },
    service::{RequestContext, RoleServer},
    transport::StreamableHttpService,
    transport::streamable_http_server::session::local::LocalSessionManager,
};
use std::borrow::Cow;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::watch;

use crate::origin::{OriginPolicy, validate_origin};
use crate::service::ResolvedTool;
use crate::tools;
use composable_runtime::{
    ComponentError, PROPAGATED_HEADERS, PROPAGATION_CONTEXT, PropagatedHeader, PropagationContext,
    Val,
};
use composable_tools::{HostToolset, meta_entries};

#[derive(Clone)]
pub struct McpServer {
    toolset: Arc<HostToolset>,
    tools: Vec<ResolvedTool>,
    tool_index: HashMap<String, usize>,
    propagate_request_meta: Vec<PropagatedHeader>,
    propagate_result_meta: Vec<PropagatedHeader>,
    addr: SocketAddr,
    origin_policy: OriginPolicy,
    tracer_provider: Option<Arc<SdkTracerProvider>>,
}

impl McpServer {
    pub fn new(
        toolset: Arc<HostToolset>,
        tools: Vec<ResolvedTool>,
        propagate_request_meta: Vec<PropagatedHeader>,
        propagate_result_meta: Vec<PropagatedHeader>,
        addr: SocketAddr,
        origin_policy: OriginPolicy,
        tracer_provider: Option<SdkTracerProvider>,
    ) -> Self {
        let tool_index = tools
            .iter()
            .enumerate()
            .map(|(index, resolved)| (resolved.tool.name.to_string(), index))
            .collect();
        Self {
            toolset,
            tools,
            tool_index,
            propagate_request_meta,
            propagate_result_meta,
            addr,
            origin_policy,
            tracer_provider: tracer_provider.map(Arc::new),
        }
    }

    // The Streamable HTTP service at `/mcp`, behind the origin policy.
    fn router(self) -> axum::Router {
        let origin_policy = self.origin_policy.clone();
        let service = StreamableHttpService::new(
            move || Ok(self.clone()),
            LocalSessionManager::default().into(),
            Default::default(),
        );
        axum::Router::new().nest_service("/mcp", service).layer(
            axum::middleware::from_fn_with_state(origin_policy, validate_origin),
        )
    }

    /// Run the MCP server on `listener`, serving HTTP requests until the
    /// shutdown signal fires. The caller binds `listener` to this server's
    /// address before spawning, so an address that is taken fails startup.
    pub async fn run(
        self,
        listener: std::net::TcpListener,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<()> {
        let addr = self.addr;
        // Keep a handle to the tracer provider for shutdown.
        let tracer_provider = self.tracer_provider.clone();

        let router = self.router();
        let tcp_listener = tokio::net::TcpListener::from_std(listener)?;

        tracing::info!("Streamable HTTP endpoint: http://{addr}/mcp");

        tokio::select! {
            result = axum::serve(tcp_listener, router.into_make_service_with_connect_info::<SocketAddr>()) => {
                if let Err(err) = result {
                    tracing::error!("Server error: {err}");
                }
            }
            _ = shutdown.changed() => {
                tracing::info!("MCP server on {addr} shutting down");
            }
        }

        // Shutdown via spawn_blocking since BatchSpanProcessor.shutdown() calls block_on.
        if let Some(provider) = tracer_provider {
            let _ = tokio::task::spawn_blocking(move || provider.shutdown()).await;
        }

        Ok(())
    }

    // Create an MCP server span following the gen_ai semantic conventions.
    // Returns the span and a propagation context map derived from it.
    //
    // Trace context is extracted from `_meta`.
    fn start_mcp_span(
        &self,
        method: &str,
        target: Option<&str>,
        mut attributes: Vec<KeyValue>,
        meta: Option<&MetaObject>,
    ) -> Option<(opentelemetry_sdk::trace::Span, HashMap<String, String>)> {
        let tp = self.tracer_provider.as_ref()?;
        let tracer = tp.tracer("modulewise.composable.mcp.server");

        let span_name = match target {
            Some(t) => format!("{method} {t}"),
            None => method.to_string(),
        };

        // Extract propagated context from _meta (MCP spec trace propagation).
        let mut context: HashMap<String, String> = HashMap::new();
        if let Some(m) = meta {
            for key in PROPAGATED_HEADERS {
                if let Some(val) = m.0.get(*key).and_then(|v| v.as_str()) {
                    context.insert(key.to_string(), val.to_string());
                }
            }
        }

        let parent_cx = if context.contains_key("traceparent") {
            Some(TraceContextPropagator::new().extract(&context))
        } else {
            None
        };

        attributes.push(KeyValue::new("mcp.method.name", method.to_string()));

        let builder = tracer
            .span_builder(span_name)
            .with_kind(SpanKind::Server)
            .with_attributes(attributes);

        let span = match parent_cx {
            Some(cx) => builder.start_with_context(&tracer, &cx),
            None => builder.start(&tracer),
        };

        // Derive traceparent from the span.
        let sc = span.span_context().clone();
        context.insert(
            "traceparent".to_string(),
            format!(
                "00-{:032x}-{:016x}-{:02x}",
                sc.trace_id(),
                sc.span_id(),
                sc.trace_flags()
            ),
        );

        Some((span, context))
    }

    async fn handle_tool_call(
        &self,
        tool_name: &str,
        arguments: &JsonObject,
        meta: Option<&MetaObject>,
        context: Option<HashMap<String, String>>,
    ) -> Result<CallToolResponse, rmcp::ErrorData> {
        let Some(&index) = self.tool_index.get(tool_name) else {
            return Err(rmcp::ErrorData::invalid_params(
                format!("Unknown tool: {tool_name}"),
                None,
            ));
        };
        let resolved = &self.tools[index];

        // Input validation errors are tool execution errors, which the
        // model can correct.
        let args_value = serde_json::Value::Object(arguments.clone());
        if let Err(error) = resolved.input_validator.validate(&args_value) {
            return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "Invalid arguments for tool '{tool_name}': {error}"
            ))])
            .into());
        }

        let dispatch = async {
            let arguments = serde_json::to_string(arguments)
                .map_err(|e| server_error(format!("failed to serialize MCP arguments: {e}")))?;
            let entries = request_meta_entries(meta, &self.propagate_request_meta);
            let request = serde_json::json!({
                "name": tool_name,
                "arguments": arguments,
                "meta": meta_entries(entries),
            });

            // A `tool-error` is the JSON-RPC error the tool reports. Anything
            // that breaks the `composable:tools` contract is a server error.
            let returned = match self.toolset.call(request).await {
                Ok(value) => value,
                Err(e) => {
                    return Err(match e.downcast::<ComponentError>() {
                        Ok(ComponentError {
                            value: Some(Val::Json(error)),
                        }) => tools::tool_error(&error).unwrap_or_else(|e| {
                            server_error(format!("{tool_name}: invalid tool-error: {e}"))
                        }),
                        Ok(error) => server_error(format!("{tool_name}: {error}")),
                        Err(e) => server_error(format!("{tool_name}: {e}")),
                    });
                }
            };

            let result = tools::call_tool_result(&returned)
                .map_err(|e| server_error(format!("{tool_name}: {e}")))?;

            validate_structured_content(
                result,
                &resolved.output_validator,
                &self.propagate_result_meta,
            )
            .map(Into::into)
        };

        // Establish the propagation scope around dispatch so downstream
        // invocations have the tracing context.
        match context {
            Some(entries) if !entries.is_empty() => {
                let ctx = PropagationContext { entries };
                PROPAGATION_CONTEXT.scope(Some(ctx), dispatch).await
            }
            _ => dispatch.await,
        }
    }
}

// The `_meta` entries to forward to a tool, as declared by
// `propagate-request-meta`, plus the tracing keys in the propagation scope.
// Non-string `_meta` values are skipped with a warning since a `meta-entry` is
// a pair of strings.
fn request_meta_entries(
    meta: Option<&MetaObject>,
    propagate_request_meta: &[PropagatedHeader],
) -> Vec<(String, String)> {
    let mut entries: Vec<(String, String)> = PROPAGATION_CONTEXT
        .try_with(|ctx| {
            ctx.as_ref().map(|c| {
                c.entries
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect()
            })
        })
        .ok()
        .flatten()
        .unwrap_or_default();

    if let Some(m) = meta {
        for entry in propagate_request_meta {
            match m.0.get(entry.source()) {
                Some(serde_json::Value::String(s)) => {
                    entries.push((entry.target().to_string(), s.clone()));
                }
                Some(other) => {
                    tracing::warn!(
                        meta_key = %entry.source(),
                        value_type = ?other,
                        "skipping non-string _meta entry declared in propagate-request-meta"
                    );
                }
                None => {}
            }
        }
    }

    entries
}

// Ensure a tool's structured content conforms to its advertised output schema,
// and select which `_meta` entries to include with the result. A result that
// does not conform is a server error.
fn validate_structured_content(
    mut result: CallToolResult,
    output_validator: &Option<jsonschema::Validator>,
    propagate_result_meta: &[PropagatedHeader],
) -> Result<CallToolResult, rmcp::ErrorData> {
    if let Some(validator) = output_validator
        && let Some(structured) = result.structured_content.as_ref()
        && let Err(error) = validator.validate(structured)
    {
        return Err(server_error(format!(
            "tool result does not conform to output-schema: {error}"
        )));
    }

    let emitted = result_meta(result.meta.as_ref(), propagate_result_meta);
    result.meta = None;
    Ok(apply_meta(result, emitted))
}

// A server error, reported as the JSON-RPC internal error.
fn server_error(message: impl Into<String>) -> rmcp::ErrorData {
    rmcp::ErrorData::internal_error(message.into(), None)
}

/// The protocol versions this server supports: those with output schemas,
/// structured content and resource links.
const SUPPORTED_PROTOCOL_VERSIONS: &[ProtocolVersion] = &[
    ProtocolVersion::V_2025_06_18,
    ProtocolVersion::V_2025_11_25,
    ProtocolVersion::V_2026_07_28,
];

// Whether a session's negotiated protocol version predates 2026-07-28, the
// first to admit any JSON Schema as an output schema and any JSON value as
// structured content. Earlier versions require both to be objects.
fn is_legacy(protocol_version: Option<ProtocolVersion>) -> bool {
    !protocol_version.is_some_and(|v| v.as_str() >= ProtocolVersion::V_2026_07_28.as_str())
}

// A tool within a legacy session. If its root is not `type: "object"`, its
// output schema will be omitted.
fn legacy_tool(mut tool: Tool) -> Tool {
    if tool
        .output_schema
        .as_ref()
        .is_some_and(|schema| schema.get("type").and_then(|t| t.as_str()) != Some("object"))
    {
        tool.output_schema = None;
    }
    tool
}

// A result as returned within a legacy session. If not an object, structured
// content is omitted, leaving the content blocks that carry it as text.
fn legacy_result(mut result: CallToolResult) -> CallToolResult {
    if result
        .structured_content
        .as_ref()
        .is_some_and(|value| !value.is_object())
    {
        result.structured_content = None;
    }
    result
}

// The `_meta` to include with a result.
fn result_meta(
    returned: Option<&MetaObject>,
    propagate_result_meta: &[PropagatedHeader],
) -> Option<MetaObject> {
    let returned = returned?;
    let mut map = serde_json::Map::new();
    for entry in propagate_result_meta {
        if let Some(value) = returned.0.get(entry.source()) {
            map.insert(entry.target().to_string(), value.clone());
        }
    }
    (!map.is_empty()).then_some(MetaObject(map))
}

// Attach the optional Meta to a CallToolResult.
fn apply_meta(mut result: CallToolResult, meta: Option<MetaObject>) -> CallToolResult {
    if meta.is_some() {
        result.meta = meta;
    }
    result
}

// Extract gen_ai semantic convention attributes from the request context.
fn request_attributes(context: &RequestContext<RoleServer>) -> Vec<KeyValue> {
    let mut attrs = vec![
        KeyValue::new("jsonrpc.request.id", context.id.to_string()),
        KeyValue::new("network.transport", "tcp"),
        KeyValue::new("network.protocol.name", "http"),
    ];

    // The spec version used for this request as negotiated by `initialize`, or
    // named in the request's `_meta`.
    if let Some(version) = context.protocol_version() {
        attrs.push(KeyValue::new(
            "mcp.protocol.version",
            version.as_str().to_string(),
        ));
    }

    if let Some(parts) = context.extensions.get::<axum::http::request::Parts>() {
        if let Some(session_id) = parts
            .headers
            .get("MCP-Session-Id")
            .and_then(|v| v.to_str().ok())
        {
            attrs.push(KeyValue::new("mcp.session.id", session_id.to_string()));
        }
        if let Some(connect_info) = parts
            .extensions
            .get::<axum::extract::ConnectInfo<SocketAddr>>()
        {
            attrs.push(KeyValue::new(
                "client.address",
                connect_info.0.ip().to_string(),
            ));
            attrs.push(KeyValue::new("client.port", connect_info.0.port() as i64));
        }
    }

    attrs
}

impl ServerHandler for McpServer {
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, rmcp::ErrorData> {
        let tool_name = &request.name;
        let arguments = request.arguments.unwrap_or_default();

        // rmcp extracts _meta from params during deserialization and places it
        // in RequestContext.meta, not in CallToolRequestParams.meta.
        let meta = if context.meta.0.is_empty() {
            None
        } else {
            Some(&context.meta.0)
        };

        let mut attrs = vec![
            KeyValue::new("gen_ai.operation.name", "execute_tool"),
            KeyValue::new("gen_ai.tool.name", tool_name.to_string()),
        ];
        attrs.extend(request_attributes(&context));

        let span_ctx = self.start_mcp_span("tools/call", Some(tool_name), attrs, meta);

        let legacy = is_legacy(context.protocol_version());
        let context = span_ctx.as_ref().map(|(_, ctx)| ctx.clone());

        let (mut span, result) = {
            let result = self
                .handle_tool_call(tool_name, &arguments, meta, context)
                .await;
            (span_ctx.map(|(span, _)| span), result)
        };

        if let Some(ref mut span) = span {
            match &result {
                Ok(CallToolResponse::Complete(complete)) if complete.is_error.unwrap_or(false) => {
                    span.set_status(Status::error(""));
                    span.set_attribute(KeyValue::new("error.type", "tool_error"));
                }
                Err(error) => {
                    span.set_status(Status::error(error.message.to_string()));
                    span.set_attribute(KeyValue::new("error.type", error.code.0.to_string()));
                }
                _ => {}
            }
            span.end();
        }

        match result {
            Ok(CallToolResponse::Complete(complete)) if legacy => {
                Ok(legacy_result(complete).into())
            }
            other => other,
        }
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(SUPPORTED_PROTOCOL_VERSIONS)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, rmcp::ErrorData> {
        let meta = if context.meta.0.is_empty() {
            None
        } else {
            Some(&context.meta.0)
        };
        let span_ctx = self.start_mcp_span("tools/list", None, request_attributes(&context), meta);

        let legacy = is_legacy(context.protocol_version());
        let tools = self
            .tools
            .iter()
            .map(|r| r.tool.clone())
            .map(|tool| if legacy { legacy_tool(tool) } else { tool })
            .collect();
        let result = ListToolsResult::with_all_items(tools);

        if let Some((mut span, _)) = span_ctx {
            span.end();
        }

        Ok(result)
    }

    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(
                rmcp::model::Implementation::new(
                    "composable-mcp-server",
                    env!("CARGO_PKG_VERSION"),
                )
                .with_title("Composable MCP Server")
                .with_website_url("https://github.com/modulewise/composable-tools"),
            )
            .with_instructions(format!(
                "This server provides {} tools. \
                Each tool has typed inputs and outputs described by its schema. \
                Call tools with their required parameters.",
                self.tools.len()
            ))
    }
}

pub fn build_tracer_provider(
    endpoint: &str,
    protocol: &str,
    service_name: &str,
) -> Result<SdkTracerProvider> {
    let exporter = match protocol {
        "http/protobuf" => SpanExporter::builder()
            .with_http()
            .with_endpoint(endpoint)
            .build()
            .map_err(|e| anyhow::anyhow!("failed to build span exporter: {e}"))?,
        _ => {
            if protocol != "grpc" {
                tracing::warn!(protocol, "unrecognized OTLP protocol, defaulting to grpc");
            }
            SpanExporter::builder()
                .with_tonic()
                .with_endpoint(endpoint)
                .build()
                .map_err(|e| anyhow::anyhow!("failed to build span exporter: {e}"))?
        }
    };
    let resource = opentelemetry_sdk::Resource::builder()
        .with_attribute(opentelemetry::KeyValue::new(
            "service.name",
            service_name.to_string(),
        ))
        .build();
    let processor = BatchSpanProcessor::builder(exporter).build();
    Ok(SdkTracerProvider::builder()
        .with_resource(resource)
        .with_span_processor(processor)
        .build())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::McpServerConfig;
    use crate::service::resolve_tools;
    use composable_runtime::{
        Component, ComponentHost, ComponentInstance, ComponentInvoker, ComponentMetadata, Export,
        Interface, InterfaceName, Selector,
    };
    use composable_tools::{TOOL_CALL, TOOL_METADATA, TOOLSET_CALL, TOOLSET_LIST};
    use rmcp::model::ClientConfig;
    use rmcp::{ClientHandler, ClientServiceExt, ServiceExt};
    use serde_json::{Value, json};
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Mutex;

    const TOOL_IFACE: &str = "composable:tools/tool@0.2.0";
    const TOOLSET_IFACE: &str = "composable:tools/toolset@0.2.0";

    macro_rules! args {
        ($($json:tt)+) => {
            serde_json::json!($($json)+).as_object().unwrap().clone()
        };
    }

    fn meta(value: Value) -> MetaObject {
        MetaObject(value.as_object().unwrap().clone())
    }

    type HandlerFn = Arc<dyn Fn(Vec<Value>) -> Result<Value> + Send + Sync>;

    // A mock ComponentHost for testing McpServer over `composable:tools/tool`
    // and `composable:tools/toolset` components without compiling Wasm.
    #[derive(Default)]
    struct MockHost {
        components: HashMap<String, Component>,
        handlers: HashMap<(String, String), HandlerFn>,
        invocations: Mutex<Vec<(String, String, Vec<Value>)>>,
    }

    impl MockHost {
        fn add_component(mut self, name: &str, exports: &[&str], labels: &[(&str, &str)]) -> Self {
            self.components.insert(
                name.to_string(),
                Component {
                    metadata: ComponentMetadata {
                        name: name.to_string(),
                        namespace: None,
                        package: None,
                        labels: labels
                            .iter()
                            .map(|(k, v)| (k.to_string(), v.to_string()))
                            .collect(),
                        dependents: None,
                        exports: exports
                            .iter()
                            .map(|interface| Export {
                                name: interface.to_string(),
                                interface: Some(Interface {
                                    name: Some(InterfaceName::parse(interface).unwrap()),
                                }),
                            })
                            .collect(),
                    },
                    functions: HashMap::new(),
                },
            );
            self
        }

        fn on(
            mut self,
            component: &str,
            function: &str,
            handler: impl Fn(Vec<Value>) -> Result<Value> + Send + Sync + 'static,
        ) -> Self {
            self.handlers.insert(
                (component.to_string(), function.to_string()),
                Arc::new(handler),
            );
            self
        }

        fn returns(self, component: &str, function: &str, value: Value) -> Self {
            self.on(component, function, move |_| Ok(value.clone()))
        }
    }

    impl ComponentInvoker for MockHost {
        fn invoke<'a>(
            &'a self,
            component_name: &'a str,
            function_name: &'a str,
            args: Vec<Val>,
            _env: Option<HashMap<String, String>>,
        ) -> Pin<Box<dyn Future<Output = Result<Option<Val>>> + Send + 'a>> {
            Box::pin(async move {
                let args = args
                    .into_iter()
                    .map(Val::into_json)
                    .collect::<Result<Vec<_>>>()?;
                self.invocations.lock().unwrap().push((
                    component_name.to_string(),
                    function_name.to_string(),
                    args.clone(),
                ));
                let key = (component_name.to_string(), function_name.to_string());
                let handler = self.handlers.get(&key).ok_or_else(|| {
                    anyhow::anyhow!("no handler for {component_name}:{function_name}")
                })?;
                handler(args).map(|v| Some(Val::Json(v)))
            })
        }
    }

    impl ComponentHost for MockHost {
        fn get_component(&self, name: &str) -> Option<&Component> {
            self.components.get(name)
        }

        fn list_components(&self, selector: Option<&Selector>) -> Vec<&Component> {
            self.components
                .values()
                .filter(|c| selector.is_none_or(|s| s.matches(&c.metadata.to_selectable())))
                .collect()
        }

        fn instantiate<'a>(
            &'a self,
            component_name: &'a str,
            _env: Option<HashMap<String, String>>,
        ) -> Pin<Box<dyn Future<Output = Result<ComponentInstance>> + Send + 'a>> {
            Box::pin(async move { anyhow::bail!("{component_name} has no bytes to instantiate") })
        }
    }

    fn tool_metadata(name: &str, input_schema: &str, output_schema: Option<&str>) -> Value {
        json!({
            "name": name,
            "title": null,
            "description": format!("Tool {name}"),
            "input-schema": input_schema,
            "output-schema": output_schema,
            "annotations": null,
            "meta": []
        })
    }

    fn text_result(text: &str, structured: Option<&str>, is_error: bool, meta: Value) -> Value {
        json!({
            "content": [{ "type": "text", "value": { "text": text, "annotations": null, "meta": [] } }],
            "is-error": is_error,
            "structured-content": structured,
            "meta": meta
        })
    }

    // A `tool` component adding 2 to `x` (returning structured number JSON).
    fn add_two_host(output_schema: Option<&str>) -> Arc<MockHost> {
        let input = r#"{"type":"object","properties":{"x":{"type":"integer"}},"required":["x"]}"#;
        let structured = output_schema.is_some();
        Arc::new(
            MockHost::default()
                .add_component("add-two", &[TOOL_IFACE], &[])
                .returns(
                    "add-two",
                    TOOL_METADATA,
                    tool_metadata("add-two", input, output_schema),
                )
                .on("add-two", TOOL_CALL, move |args| {
                    let parsed: Value = serde_json::from_str(args[0].as_str().unwrap())?;
                    let x = parsed["x"].as_i64().unwrap();
                    let sum = (x + 2).to_string();
                    Ok(text_result(
                        &sum,
                        structured.then_some(sum.as_str()),
                        false,
                        json!([]),
                    ))
                }),
        )
    }

    fn server_config(
        tool_selector: Option<&str>,
        propagate_request_meta: Vec<PropagatedHeader>,
        propagate_result_meta: Vec<PropagatedHeader>,
    ) -> McpServerConfig {
        McpServerConfig {
            name: "test".to_string(),
            host: "127.0.0.1".to_string(),
            port: 0,
            allowed_origins: None,
            tool_selector: tool_selector.map(|s| Selector::parse(s).unwrap()),
            propagate_request_meta,
            propagate_result_meta,
            otlp_endpoint: None,
            otlp_protocol: "grpc".to_string(),
        }
    }

    async fn build_test_server(host: Arc<dyn ComponentHost>) -> McpServer {
        build_test_server_with(host, server_config(None, Vec::new(), Vec::new())).await
    }

    async fn build_test_server_with(
        host: Arc<dyn ComponentHost>,
        config: McpServerConfig,
    ) -> McpServer {
        let (toolset, tools) = resolve_tools(&config, host).await.unwrap();
        let dummy_addr = "127.0.0.1:0".parse().unwrap();
        McpServer::new(
            toolset,
            tools,
            config.propagate_request_meta,
            config.propagate_result_meta,
            dummy_addr,
            OriginPolicy::AllowAll,
            None,
        )
    }

    #[test]
    fn request_meta_entries_forwards_declared_keys_and_skips_non_strings() {
        let m = meta(json!({
            "io.example.tools/foo": "bar",
            "com.example.auth/token": "tok-123",
            "io.example/object-value": { "nested": 1 },
            "dev.unrelated/key": "ignored"
        }));
        let propagate = vec![
            PropagatedHeader::parse("io.example.tools/foo").unwrap(),
            PropagatedHeader::parse("com.example.auth/token as auth-token").unwrap(),
            PropagatedHeader::parse("io.example/object-value").unwrap(),
        ];
        let entries = request_meta_entries(Some(&m), &propagate);
        assert_eq!(
            entries,
            vec![
                ("io.example.tools/foo".to_string(), "bar".to_string()),
                ("auth-token".to_string(), "tok-123".to_string()),
            ]
        );
    }

    #[test]
    fn non_conformant_structured_content_is_a_server_error() {
        // The server must not return structured content that does not
        // conform to the tool's output schema.
        let schema = json!({
            "type": "object",
            "properties": { "name": { "type": "string" } },
            "required": ["name"]
        });
        let validator = Some(jsonschema::validator_for(&schema).unwrap());
        let returned = CallToolResult::structured(json!({ "wrong": "field" }));
        let error = validate_structured_content(returned, &validator, &[]).unwrap_err();
        assert_eq!(error.code, rmcp::model::ErrorCode::INTERNAL_ERROR);
        assert!(
            error.message.contains("does not conform to output-schema"),
            "unexpected error message: {}",
            error.message
        );
    }

    #[test]
    fn propagate_result_meta_attaches_to_a_tool_reported_error() {
        // A tool component reporting failure through `is-error` still gets
        // the propagate-result-meta entries from the `meta` it returned.
        let mut returned = CallToolResult::error(vec![ContentBlock::text("the tool failed")]);
        returned.meta = Some(meta(json!({ "x-trace": "abc", "x-other": "1" })));
        let propagate = vec![PropagatedHeader::parse("x-trace").unwrap()];
        let r = validate_structured_content(returned, &None, &propagate).unwrap();
        assert!(r.is_error.unwrap_or(false));
        let meta = r
            .meta
            .expect("expected result.meta to be set even on error");
        assert_eq!(
            meta.0.get("x-trace"),
            Some(&Value::String("abc".to_string()))
        );
        assert!(meta.0.get("x-other").is_none());
    }

    #[test]
    fn sessions_before_2026_07_28_are_legacy() {
        assert!(is_legacy(Some(ProtocolVersion::V_2025_11_25)));
        assert!(is_legacy(Some(ProtocolVersion::V_2025_06_18)));
        assert!(is_legacy(None));
        assert!(!is_legacy(Some(ProtocolVersion::V_2026_07_28)));
    }

    fn tool_with_output_schema(output_schema: Option<Value>) -> Tool {
        let input_schema = json!({ "type": "object" }).as_object().unwrap().clone();
        let mut tool = Tool::new_with_raw("test".to_string(), Some("test".into()), input_schema)
            .with_title("test".to_string());
        if let Some(schema) = output_schema.and_then(|s| s.as_object().cloned()) {
            tool = tool.with_raw_output_schema(schema.into());
        }
        tool
    }

    #[test]
    fn a_legacy_tool_keeps_only_an_object_output_schema() {
        let object = json!({ "type": "object", "properties": {} });
        let number = json!({ "type": "number" });
        let kept = legacy_tool(tool_with_output_schema(Some(object.clone())));
        assert_eq!(
            Value::Object((*kept.output_schema.unwrap()).clone()),
            object
        );
        assert!(
            legacy_tool(tool_with_output_schema(Some(number)))
                .output_schema
                .is_none()
        );
    }

    #[test]
    fn a_legacy_result_keeps_only_object_structured_content() {
        let object = legacy_result(CallToolResult::structured(json!({ "n": 7 })));
        assert_eq!(object.structured_content, Some(json!({ "n": 7 })));

        // Without structured content, the value is still in the text content.
        let number = legacy_result(CallToolResult::structured(json!(7)));
        assert!(number.structured_content.is_none());
        assert_eq!(number.content[0].as_text().unwrap().text, "7");
    }

    // A test client, requesting `protocol_version` in `initialize` when set.
    #[derive(Debug, Clone, Default)]
    struct TestClientHandler {
        protocol_version: Option<ProtocolVersion>,
    }

    impl ClientHandler for TestClientHandler {
        fn get_info(&self) -> ClientConfig {
            match &self.protocol_version {
                Some(version) => ClientConfig::default().with_protocol_version(version.clone()),
                None => ClientConfig::default(),
            }
        }
    }

    struct TestClient {
        client: Option<rmcp::service::RunningService<rmcp::RoleClient, TestClientHandler>>,
        server_handle: Option<tokio::task::JoinHandle<anyhow::Result<()>>>,
    }

    impl std::ops::Deref for TestClient {
        type Target = rmcp::service::RunningService<rmcp::RoleClient, TestClientHandler>;
        fn deref(&self) -> &Self::Target {
            self.client.as_ref().unwrap()
        }
    }

    impl Drop for TestClient {
        fn drop(&mut self) {
            if let Some(client) = &self.client {
                client.cancellation_token().cancel();
            }
            if let Some(handle) = self.server_handle.take() {
                handle.abort();
            }
        }
    }

    async fn setup_test_client(server_handler: McpServer) -> TestClient {
        setup_test_client_as(
            server_handler,
            TestClientHandler::default(),
            rmcp::ClientLifecycleMode::Initialize,
        )
        .await
    }

    async fn setup_test_client_as(
        server_handler: McpServer,
        client_handler: TestClientHandler,
        lifecycle: rmcp::ClientLifecycleMode,
    ) -> TestClient {
        try_setup_test_client(
            server_handler,
            client_handler,
            lifecycle,
            TestTransport::InProcess,
        )
        .await
        .unwrap()
    }

    #[derive(Debug, Clone, Copy)]
    enum TestTransport {
        InProcess,
        Http,
    }

    const TEST_TRANSPORTS: [TestTransport; 2] = [TestTransport::InProcess, TestTransport::Http];

    async fn try_setup_test_client(
        server_handler: McpServer,
        client_handler: TestClientHandler,
        lifecycle: rmcp::ClientLifecycleMode,
        transport: TestTransport,
    ) -> Result<TestClient, Box<rmcp::service::ClientInitializeError>> {
        let (server_handle, client) = match transport {
            TestTransport::InProcess => {
                let (server_transport, client_transport) = tokio::io::duplex(4096);
                let server_handle = tokio::spawn(async move {
                    server_handler
                        .serve(server_transport)
                        .await?
                        .waiting()
                        .await?;
                    anyhow::Ok(())
                });
                let client = client_handler
                    .serve_with_lifecycle(client_transport, lifecycle)
                    .await;
                (server_handle, client)
            }
            TestTransport::Http => {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let router = server_handler.router();
                let server_handle = tokio::spawn(async move {
                    axum::serve(
                        listener,
                        router.into_make_service_with_connect_info::<SocketAddr>(),
                    )
                    .await?;
                    anyhow::Ok(())
                });
                let client_transport = rmcp::transport::StreamableHttpClientTransport::from_uri(
                    format!("http://{addr}/mcp"),
                );
                let client = client_handler
                    .serve_with_lifecycle(client_transport, lifecycle)
                    .await;
                (server_handle, client)
            }
        };

        match client {
            Ok(client) => Ok(TestClient {
                client: Some(client),
                server_handle: Some(server_handle),
            }),
            Err(error) => {
                server_handle.abort();
                Err(Box::new(error))
            }
        }
    }

    fn request_with_meta(
        name: std::borrow::Cow<'static, str>,
        arguments: JsonObject,
        meta_value: Value,
    ) -> CallToolRequestParams {
        let mut request = CallToolRequestParams::new(name).with_arguments(arguments);
        request.meta = Some(rmcp::model::RequestMetaObject(meta(meta_value)));
        request
    }

    #[tokio::test]
    async fn test_tool_invocation() {
        let server = build_test_server(add_two_host(None)).await;
        let client = setup_test_client(server).await;

        let tools_result = client.list_tools(None).await.unwrap();
        assert_eq!(tools_result.tools.len(), 1);
        let tool = &tools_result.tools[0];
        assert_eq!(tool.name, "add-two");

        let input_schema = &tool.input_schema;
        assert_eq!(input_schema.get("type").unwrap(), "object");
        let properties = input_schema.get("properties").unwrap().as_object().unwrap();
        assert!(properties.contains_key("x"));
        let required = input_schema.get("required").unwrap().as_array().unwrap();
        assert_eq!(required, &[json!("x")]);

        let request = CallToolRequestParams::new("add-two").with_arguments(args!({"x": 5}));
        let result = client.call_tool(request).await.unwrap();
        assert!(!result.is_error.unwrap_or(false));
        assert_eq!(result.content[0].as_text().unwrap().text, "7");
    }

    #[tokio::test]
    async fn test_toolset_invocation_and_deterministic_order() {
        let obj = r#"{"type":"object"}"#;
        let host = Arc::new(
            MockHost::default()
                .add_component("zeta", &[TOOL_IFACE], &[])
                .add_component("alpha", &[TOOL_IFACE], &[])
                .add_component("calc", &[TOOLSET_IFACE], &[])
                .returns("zeta", TOOL_METADATA, tool_metadata("zeta", obj, None))
                .returns("alpha", TOOL_METADATA, tool_metadata("alpha", obj, None))
                .returns(
                    "calc",
                    TOOLSET_LIST,
                    json!([
                        tool_metadata("add", obj, None),
                        tool_metadata("multiply", obj, None),
                    ]),
                )
                .on("calc", TOOLSET_CALL, |args| {
                    let name = args[0]["name"].as_str().unwrap();
                    Ok(text_result(
                        &format!("called {name}"),
                        None,
                        false,
                        json!([]),
                    ))
                }),
        );
        let server = build_test_server(host.clone()).await;
        let client = setup_test_client(server).await;

        let names: Vec<String> = client
            .list_tools(None)
            .await
            .unwrap()
            .tools
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        assert_eq!(names, ["alpha", "zeta", "calc_add", "calc_multiply"]);

        let result = client
            .call_tool(CallToolRequestParams::new("calc_multiply").with_arguments(args!({})))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
        assert_eq!(result.content[0].as_text().unwrap().text, "called multiply");
    }

    #[tokio::test]
    async fn test_tool_selector_narrows_exposed_tools() {
        let obj = r#"{"type":"object"}"#;
        let host = Arc::new(
            MockHost::default()
                .add_component("public", &[TOOL_IFACE], &[("mcp", "true")])
                .add_component("internal", &[TOOL_IFACE], &[("mcp", "false")])
                .add_component("bundle", &[TOOLSET_IFACE], &[("mcp", "true")])
                .returns("public", TOOL_METADATA, tool_metadata("public", obj, None))
                .returns(
                    "bundle",
                    TOOLSET_LIST,
                    json!([tool_metadata("ping", obj, None)]),
                ),
        );
        let server =
            build_test_server_with(host, server_config(Some("labels.mcp=true"), vec![], vec![]))
                .await;
        let client = setup_test_client(server).await;

        let names: Vec<String> = client
            .list_tools(None)
            .await
            .unwrap()
            .tools
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        assert_eq!(names, ["public", "bundle_ping"]);
    }

    #[tokio::test]
    async fn test_missing_required_parameter() {
        let server = build_test_server(add_two_host(None)).await;
        let client = setup_test_client(server).await;

        let request = CallToolRequestParams::new("add-two").with_arguments(args!({}));
        let result = client.call_tool(request).await.unwrap();
        assert!(result.is_error.unwrap_or(false));

        let text = result.content[0].as_text().unwrap().text.as_str();
        assert!(
            text.contains("\"x\" is a required property"),
            "unexpected error: {text}"
        );
    }

    #[tokio::test]
    async fn test_tool_not_found() {
        let server = build_test_server(add_two_host(None)).await;
        let client = setup_test_client(server).await;

        // An unknown tool is a protocol error, not a tool execution error.
        let request = CallToolRequestParams::new("nonexistent-tool");
        let error = match client.call_tool(request).await {
            Err(rmcp::service::ServiceError::McpError(error)) => error,
            other => panic!("expected a JSON-RPC error, got {other:?}"),
        };
        assert_eq!(error.code, rmcp::model::ErrorCode::INVALID_PARAMS);
        assert_eq!(error.message, "Unknown tool: nonexistent-tool");
    }

    #[tokio::test]
    async fn test_is_error_and_meta_propagation() {
        let input = r#"{"type":"object","properties":{"x":{"type":"integer"}},"required":["x"]}"#;
        let host = Arc::new(
            MockHost::default()
                .add_component("check", &[TOOL_IFACE], &[])
                .returns("check", TOOL_METADATA, tool_metadata("check", input, None))
                .on("check", TOOL_CALL, |args| {
                    let parsed: Value = serde_json::from_str(args[0].as_str().unwrap())?;
                    let x = parsed["x"].as_i64().unwrap();
                    let passed_meta = args[1].as_array().unwrap();
                    let tenant = passed_meta
                        .iter()
                        .find(|pair| pair[0] == "tenant")
                        .and_then(|pair| pair[1].as_str())
                        .unwrap_or("");
                    if x < 0 {
                        Ok(text_result(
                            "x must not be negative",
                            None,
                            true,
                            json!([["x-tenant", tenant], ["x-internal", "hidden"]]),
                        ))
                    } else {
                        Ok(text_result(
                            &x.to_string(),
                            None,
                            false,
                            json!([["x-tenant", tenant], ["x-internal", "hidden"]]),
                        ))
                    }
                }),
        );
        let config = server_config(
            None,
            vec![PropagatedHeader::parse("com.example/tenant as tenant").unwrap()],
            vec![PropagatedHeader::parse("x-tenant as com.example/tenant").unwrap()],
        );
        let server = build_test_server_with(host, config).await;
        let client = setup_test_client(server).await;

        let ok = client
            .call_tool(request_with_meta(
                "check".into(),
                args!({ "x": 3 }),
                json!({ "com.example/tenant": "acme", "com.example/ignored": "nope" }),
            ))
            .await
            .unwrap();
        assert!(!ok.is_error.unwrap_or(false));
        assert_eq!(ok.content[0].as_text().unwrap().text, "3");
        let ok_meta = ok.meta.expect("expected result.meta");
        assert_eq!(ok_meta.0.get("com.example/tenant"), Some(&json!("acme")));
        assert!(ok_meta.0.get("x-internal").is_none());

        let err = client
            .call_tool(request_with_meta(
                "check".into(),
                args!({ "x": -1 }),
                json!({ "com.example/tenant": "acme" }),
            ))
            .await
            .unwrap();
        assert!(err.is_error.unwrap_or(false));
        assert_eq!(
            err.content[0].as_text().unwrap().text,
            "x must not be negative"
        );
        let err_meta = err.meta.expect("expected result.meta on isError result");
        assert_eq!(err_meta.0.get("com.example/tenant"), Some(&json!("acme")));
        assert!(err_meta.0.get("x-internal").is_none());
    }

    #[tokio::test]
    async fn test_tool_error_passes_through_as_json_rpc_error() {
        let obj = r#"{"type":"object"}"#;
        let host = Arc::new(
            MockHost::default()
                .add_component("down", &[TOOL_IFACE], &[])
                .returns("down", TOOL_METADATA, tool_metadata("down", obj, None))
                .on("down", TOOL_CALL, |_| {
                    Err(ComponentError {
                        value: Some(Val::Json(json!({
                            "code": -32042,
                            "message": "upstream unavailable",
                            "data": "{\"retry\":true}"
                        }))),
                    }
                    .into())
                }),
        );
        let server = build_test_server(host).await;
        let client = setup_test_client(server).await;

        let error = match client
            .call_tool(CallToolRequestParams::new("down").with_arguments(args!({})))
            .await
        {
            Err(rmcp::service::ServiceError::McpError(error)) => error,
            other => panic!("expected a JSON-RPC error, got {other:?}"),
        };
        assert_eq!(error.code, rmcp::model::ErrorCode(-32042));
        assert_eq!(error.message, "upstream unavailable");
        assert_eq!(error.data, Some(json!({ "retry": true })));
    }

    #[tokio::test]
    async fn test_trap_is_a_server_error() {
        let obj = r#"{"type":"object"}"#;
        let host = Arc::new(
            MockHost::default()
                .add_component("trap", &[TOOL_IFACE], &[])
                .returns("trap", TOOL_METADATA, tool_metadata("trap", obj, None))
                .on("trap", TOOL_CALL, |_| {
                    anyhow::bail!("wasm trap: unreachable")
                }),
        );
        let server = build_test_server(host).await;
        let client = setup_test_client(server).await;

        let error = match client
            .call_tool(CallToolRequestParams::new("trap").with_arguments(args!({})))
            .await
        {
            Err(rmcp::service::ServiceError::McpError(error)) => error,
            other => panic!("expected a JSON-RPC error, got {other:?}"),
        };
        assert_eq!(error.code, rmcp::model::ErrorCode::INTERNAL_ERROR);
    }

    #[tokio::test]
    async fn test_invalid_tool_result_and_non_conforming_output_are_server_errors() {
        let obj = r#"{"type":"object"}"#;
        let out = r#"{"type":"object","properties":{"id":{"type":"string"}},"required":["id"]}"#;
        let host = Arc::new(
            MockHost::default()
                .add_component("broken", &[TOOL_IFACE], &[])
                .add_component("mismatch", &[TOOL_IFACE], &[])
                .returns("broken", TOOL_METADATA, tool_metadata("broken", obj, None))
                .returns("broken", TOOL_CALL, json!({ "not": "a-result" }))
                .returns(
                    "mismatch",
                    TOOL_METADATA,
                    tool_metadata("mismatch", obj, Some(out)),
                )
                .returns(
                    "mismatch",
                    TOOL_CALL,
                    text_result("{}", Some("{\"wrong\":1}"), false, json!([])),
                ),
        );
        let server = build_test_server(host).await;
        let client = setup_test_client(server).await;

        for name in ["broken", "mismatch"] {
            let error = match client
                .call_tool(CallToolRequestParams::new(name).with_arguments(args!({})))
                .await
            {
                Err(rmcp::service::ServiceError::McpError(error)) => error,
                other => panic!("{name}: expected a JSON-RPC error, got {other:?}"),
            };
            assert_eq!(error.code, rmcp::model::ErrorCode::INTERNAL_ERROR, "{name}");
        }
    }

    #[tokio::test]
    async fn test_legacy_session_omits_non_object_output() {
        // Before 2026-07-28, an output schema and structured content must be
        // objects, so a number result is listed without its output schema and
        // returned as text only.
        let server = build_test_server(add_two_host(Some(r#"{"type":"number"}"#))).await;
        let client = setup_test_client_as(
            server,
            TestClientHandler {
                protocol_version: Some(ProtocolVersion::V_2025_11_25),
            },
            rmcp::ClientLifecycleMode::Initialize,
        )
        .await;

        let tool = client.list_tools(None).await.unwrap().tools[0].clone();
        assert!(tool.output_schema.is_none());

        let result = client
            .call_tool(CallToolRequestParams::new(tool.name).with_arguments(args!({ "x": 5 })))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
        assert!(result.structured_content.is_none());
        assert_eq!(result.content[0].as_text().unwrap().text, "7");
    }

    #[tokio::test]
    async fn test_modern_session_keeps_non_object_output() {
        // From 2026-07-28, any output schema and any structured content are
        // allowed, so the number result keeps both.
        let server = build_test_server(add_two_host(Some(r#"{"type":"number"}"#))).await;
        let client = setup_test_client_as(
            server,
            TestClientHandler::default(),
            rmcp::ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        )
        .await;

        let tool = client.list_tools(None).await.unwrap().tools[0].clone();
        assert_eq!(
            tool.output_schema
                .map(|schema| Value::Object((*schema).clone())),
            Some(json!({ "type": "number" }))
        );

        let result = client
            .call_tool(CallToolRequestParams::new(tool.name).with_arguments(args!({ "x": 5 })))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
        assert_eq!(result.structured_content, Some(json!(7)));
    }

    #[tokio::test]
    async fn test_trace_context_propagates_to_tool_call_meta() {
        let obj = r#"{"type":"object"}"#;
        let host = Arc::new(
            MockHost::default()
                .add_component("echo", &[TOOL_IFACE], &[])
                .returns("echo", TOOL_METADATA, tool_metadata("echo", obj, None))
                .returns("echo", TOOL_CALL, text_result("ok", None, false, json!([]))),
        );
        let exporter = opentelemetry_sdk::trace::InMemorySpanExporter::default();
        let server = with_span_exporter(build_test_server(host.clone()).await, &exporter);
        let client = setup_test_client(server).await;

        let trace_id = "0af7651916cd43dd8448eb211c80319c";
        let parent_span = "b7ad6b7169203331";
        client
            .call_tool(request_with_meta(
                "echo".into(),
                args!({}),
                json!({
                    "traceparent": format!("00-{trace_id}-{parent_span}-01"),
                    "baggage": "env=test"
                }),
            ))
            .await
            .unwrap();

        let invocations = host.invocations.lock().unwrap();
        let (_, _, call_args) = invocations
            .iter()
            .find(|(comp, func, _)| comp == "echo" && func == TOOL_CALL)
            .expect("expected echo tool.call");
        let passed_meta: HashMap<&str, &str> = call_args[1]
            .as_array()
            .unwrap()
            .iter()
            .map(|pair| (pair[0].as_str().unwrap(), pair[1].as_str().unwrap()))
            .collect();
        let propagated_traceparent = passed_meta
            .get("traceparent")
            .expect("traceparent should propagate without propagate-request-meta");
        assert!(
            propagated_traceparent.starts_with(&format!("00-{trace_id}-")),
            "expected same trace ID, got {propagated_traceparent}"
        );
        assert_ne!(
            *propagated_traceparent,
            format!("00-{trace_id}-{parent_span}-01"),
            "expected child span ID in derived traceparent"
        );
        assert_eq!(passed_meta.get("baggage"), Some(&"env=test"));
    }

    #[tokio::test]
    async fn test_initialize_agrees_to_a_supported_version() {
        let host = add_two_host(None);
        for transport in TEST_TRANSPORTS {
            for version in [ProtocolVersion::V_2025_06_18, ProtocolVersion::V_2025_11_25] {
                let client = try_setup_test_client(
                    build_test_server(host.clone()).await,
                    TestClientHandler {
                        protocol_version: Some(version.clone()),
                    },
                    rmcp::ClientLifecycleMode::Initialize,
                    transport,
                )
                .await
                .unwrap();
                assert_eq!(
                    client.peer_info().unwrap().protocol_version,
                    version,
                    "{transport:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn test_initialize_falls_back_from_an_unsupported_version() {
        // A legacy client requesting an unsupported version is offered the
        // newest supported version that has `initialize`.
        let host = add_two_host(None);
        for transport in TEST_TRANSPORTS {
            for version in [ProtocolVersion::V_2024_11_05, ProtocolVersion::V_2025_03_26] {
                let client = try_setup_test_client(
                    build_test_server(host.clone()).await,
                    TestClientHandler {
                        protocol_version: Some(version.clone()),
                    },
                    rmcp::ClientLifecycleMode::Initialize,
                    transport,
                )
                .await
                .unwrap();
                assert_eq!(
                    client.peer_info().unwrap().protocol_version,
                    ProtocolVersion::V_2025_11_25,
                    "{transport:?} requesting {version}"
                );
            }
        }
    }

    #[tokio::test]
    async fn test_discover_lists_the_supported_versions() {
        let host = add_two_host(None);
        for transport in TEST_TRANSPORTS {
            let client = try_setup_test_client(
                build_test_server(host.clone()).await,
                TestClientHandler::default(),
                rmcp::ClientLifecycleMode::Discover {
                    preferred_versions: vec![ProtocolVersion::V_2026_07_28],
                },
                transport,
            )
            .await
            .unwrap();
            let result = client
                .discover(rmcp::model::RequestMetaObject::with_client_context(
                    ProtocolVersion::V_2026_07_28,
                    rmcp::model::Implementation::default(),
                    rmcp::model::ClientCapabilities::default(),
                ))
                .await
                .unwrap();
            assert_eq!(
                result.supported_versions, SUPPORTED_PROTOCOL_VERSIONS,
                "{transport:?}"
            );
        }
    }

    #[tokio::test]
    async fn test_request_at_an_unsupported_version_is_rejected() {
        // A request naming an unsupported version in its `_meta` is rejected
        // with the supported versions, so a client preferring only that
        // version finds none in common.
        let host = add_two_host(None);
        for transport in TEST_TRANSPORTS {
            let Err(error) = try_setup_test_client(
                build_test_server(host.clone()).await,
                TestClientHandler::default(),
                rmcp::ClientLifecycleMode::Discover {
                    preferred_versions: vec![ProtocolVersion::V_2025_03_26],
                },
                transport,
            )
            .await
            else {
                panic!("{transport:?}: a session opened at an unsupported version");
            };
            match *error {
                rmcp::service::ClientInitializeError::NoCompatibleProtocolVersion {
                    server_supported,
                    ..
                } => assert_eq!(
                    server_supported, SUPPORTED_PROTOCOL_VERSIONS,
                    "{transport:?}"
                ),
                other => panic!("{transport:?}: {other}"),
            }
        }
    }

    // A server recording its spans in `exporter`.
    fn with_span_exporter(
        mut server: McpServer,
        exporter: &opentelemetry_sdk::trace::InMemorySpanExporter,
    ) -> McpServer {
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        server.tracer_provider = Some(Arc::new(provider));
        server
    }

    #[tokio::test]
    async fn test_spans_carry_the_request_protocol_version() {
        let host = add_two_host(None);
        for transport in TEST_TRANSPORTS {
            for version in [ProtocolVersion::V_2025_11_25, ProtocolVersion::V_2026_07_28] {
                let (client_handler, lifecycle) = if version.has_initialize() {
                    (
                        TestClientHandler {
                            protocol_version: Some(version.clone()),
                        },
                        rmcp::ClientLifecycleMode::Initialize,
                    )
                } else {
                    (
                        TestClientHandler::default(),
                        rmcp::ClientLifecycleMode::Discover {
                            preferred_versions: vec![version.clone()],
                        },
                    )
                };
                let exporter = opentelemetry_sdk::trace::InMemorySpanExporter::default();
                let client = try_setup_test_client(
                    with_span_exporter(build_test_server(host.clone()).await, &exporter),
                    client_handler,
                    lifecycle,
                    transport,
                )
                .await
                .unwrap();

                let tool = client.list_tools(None).await.unwrap().tools[0].clone();
                client
                    .call_tool(
                        CallToolRequestParams::new(tool.name.clone())
                            .with_arguments(args!({ "x": 5 })),
                    )
                    .await
                    .unwrap();

                let spans = exporter.get_finished_spans().unwrap();
                for name in [
                    "tools/list".to_string(),
                    format!("tools/call {}", tool.name),
                ] {
                    let span = spans
                        .iter()
                        .find(|span| span.name == name)
                        .unwrap_or_else(|| panic!("{transport:?} {version}: no span {name}"));
                    let recorded = span
                        .attributes
                        .iter()
                        .find(|kv| kv.key.as_str() == "mcp.protocol.version")
                        .map(|kv| kv.value.as_str().to_string());
                    assert_eq!(
                        recorded.as_deref(),
                        Some(version.as_str()),
                        "{transport:?} {version}: {name}"
                    );
                }
            }
        }
    }
}
