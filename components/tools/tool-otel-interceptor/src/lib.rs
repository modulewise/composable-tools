//! Wraps a `composable:tools/tool` component and emits an `execute_tool` span
//! for each `call`, following the OpenTelemetry GenAI semantic conventions.
//! The span is open while the tool runs, so any downstream spans are its
//! children.

wit_bindgen::generate!({
    path: "wit",
    world: "tool-otel-interceptor",
    generate_all,
});

use composable::tools::types::{CallToolResult, ContentBlock, MetaEntry, ToolError, ToolMetadata};
use wasi::clocks::system_clock;
use wasi::otel::{tracing, types};

const SCOPE_NAME: &str = "modulewise.composable.tools.tool";
const SCOPE_VERSION: &str = env!("CARGO_PKG_VERSION");

struct Interceptor;

impl exports::composable::tools::tool::Guest for Interceptor {
    async fn metadata() -> Result<ToolMetadata, String> {
        composable::tools::tool::metadata().await
    }

    async fn call(
        arguments: String,
        mut meta: Vec<MetaEntry>,
    ) -> Result<CallToolResult, ToolError> {
        let metadata = composable::tools::tool::metadata().await.ok();
        let parent = tracing::current_span_context();
        let start = system_clock::now();

        let (trace_id, parent_span_id, trace_flags, trace_state) = if is_empty_context(&parent) {
            (
                new_trace_id(),
                String::new(),
                tracing::TraceFlags::SAMPLED,
                Vec::new(),
            )
        } else {
            (
                parent.trace_id,
                parent.span_id,
                parent.trace_flags,
                parent.trace_state,
            )
        };

        let span_context = tracing::SpanContext {
            trace_id,
            span_id: new_span_id(),
            trace_flags,
            is_remote: false,
            trace_state: trace_state.clone(),
        };
        tracing::on_start(&span_context);

        let (traceparent, tracestate) = format_trace_context(&span_context, &trace_state);
        inject_trace_context(&mut meta, traceparent, tracestate);

        let result = composable::tools::tool::call(arguments, meta).await;
        let end = system_clock::now();

        let mut span_name = "execute_tool".to_string();
        let mut attributes = vec![
            kv("gen_ai.operation.name", "execute_tool"),
            kv("gen_ai.tool.type", "function"),
        ];
        if let Some(metadata) = metadata {
            span_name = format!("execute_tool {}", metadata.name);
            attributes.push(kv("gen_ai.tool.name", metadata.name.as_str()));
            if let Some(description) = metadata.description {
                attributes.push(kv("gen_ai.tool.description", description.as_str()));
            }
        }

        let status = match &result {
            Ok(call_result) if call_result.is_error => {
                attributes.push(kv("error.type", "tool_error"));
                tracing::Status::Error(
                    first_text(call_result).unwrap_or_else(|| "tool returned error".to_string()),
                )
            }
            Ok(_) => tracing::Status::Unset,
            Err(error) => {
                attributes.push(kv("error.type", error.code.to_string()));
                tracing::Status::Error(error.message.clone())
            }
        };

        tracing::on_end(&tracing::SpanData {
            span_context,
            parent_span_id,
            span_kind: tracing::SpanKind::Internal,
            name: span_name,
            start_time: start,
            end_time: end,
            attributes,
            events: Vec::new(),
            links: Vec::new(),
            status,
            instrumentation_scope: scope(),
            dropped_attributes: 0,
            dropped_events: 0,
            dropped_links: 0,
        });

        result
    }
}

fn kv(key: &str, value: impl Into<serde_json::Value>) -> tracing::KeyValue {
    tracing::KeyValue {
        key: key.to_string(),
        value: value.into().to_string(),
    }
}

fn scope() -> types::InstrumentationScope {
    types::InstrumentationScope {
        name: SCOPE_NAME.to_string(),
        version: Some(SCOPE_VERSION.to_string()),
        schema_url: None,
        attributes: Vec::new(),
    }
}

fn new_span_id() -> String {
    format!("{:016x}", wasi::random::random::get_random_u64())
}

fn new_trace_id() -> String {
    format!(
        "{:016x}{:016x}",
        wasi::random::random::get_random_u64(),
        wasi::random::random::get_random_u64()
    )
}

fn is_empty_context(ctx: &tracing::SpanContext) -> bool {
    ctx.trace_id.chars().all(|c| c == '0') && ctx.span_id.chars().all(|c| c == '0')
}

fn format_trace_context(
    span_context: &tracing::SpanContext,
    trace_state: &[(String, String)],
) -> (String, Option<String>) {
    let flags_hex = if span_context
        .trace_flags
        .contains(tracing::TraceFlags::SAMPLED)
    {
        "01"
    } else {
        "00"
    };
    let traceparent = format!(
        "00-{}-{}-{}",
        span_context.trace_id, span_context.span_id, flags_hex
    );
    let tracestate = if trace_state.is_empty() {
        None
    } else {
        Some(
            trace_state
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(","),
        )
    };
    (traceparent, tracestate)
}

// Replace any incoming traceparent/tracestate so the wrapped tool sees this
// span's context rather than a stale parent.
fn inject_trace_context(
    meta: &mut Vec<MetaEntry>,
    traceparent: String,
    tracestate: Option<String>,
) {
    meta.retain(|(k, _)| k != "traceparent" && k != "tracestate");
    meta.push(("traceparent".to_string(), traceparent));
    if let Some(ts) = tracestate {
        meta.push(("tracestate".to_string(), ts));
    }
}

fn first_text(result: &CallToolResult) -> Option<String> {
    result.content.iter().find_map(|block| match block {
        ContentBlock::Text(text) => Some(text.text.clone()),
        _ => None,
    })
}

export!(Interceptor);
