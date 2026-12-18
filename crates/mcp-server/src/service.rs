use std::collections::HashSet;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use composable_runtime::{ComponentHost, ConfigHandler, Service};
use composable_tools::HostToolset;
use rmcp::model::Tool;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::config::{self, McpServerConfig, McpServerConfigHandler, SharedConfig};
use crate::origin::OriginPolicy;
use crate::server::McpServer;
use crate::tools;

pub struct McpService {
    config: SharedConfig,
    component_host: Mutex<Option<Arc<dyn ComponentHost>>>,
    shutdown_tx: watch::Sender<bool>,
    shutdown_rx: watch::Receiver<bool>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl Default for McpService {
    fn default() -> Self {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        Self {
            config: config::shared_config(),
            component_host: Mutex::new(None),
            shutdown_tx,
            shutdown_rx,
            tasks: Mutex::new(Vec::new()),
        }
    }
}

/// A resolved tool: MCP schema plus input and optional output validators.
#[derive(Clone)]
pub struct ResolvedTool {
    pub tool: Tool,
    pub input_validator: jsonschema::Validator,
    pub output_validator: Option<jsonschema::Validator>,
}

/// Build the `HostToolset` for `server_config` and resolve its tools' schemas
/// and validators in deterministic listing order.
pub(crate) async fn resolve_tools(
    server_config: &McpServerConfig,
    component_host: Arc<dyn ComponentHost>,
) -> Result<(Arc<HostToolset>, Vec<ResolvedTool>)> {
    let toolset = Arc::new(HostToolset::new(
        component_host,
        server_config.tool_selector.as_ref(),
    ));
    let listed = toolset
        .list()
        .await
        .map_err(|e| anyhow::anyhow!("Server '{}': {e}", server_config.name))?;

    let mut seen = HashSet::with_capacity(listed.len());
    let mut resolved = Vec::with_capacity(listed.len());
    for metadata in listed {
        let name = metadata
            .get("name")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Server '{}': tool-metadata requires a string 'name'",
                    server_config.name
                )
            })?;
        if !seen.insert(name.to_string()) {
            return Err(anyhow::anyhow!(
                "Server '{}': duplicate tool name '{name}'",
                server_config.name
            ));
        }

        let tool = tools::tool_from_metadata(&metadata, name)
            .map_err(|e| anyhow::anyhow!("Server '{}': tool '{name}': {e}", server_config.name))?;
        let input_schema = serde_json::Value::Object((*tool.input_schema).clone());
        let input_validator =
            build_validator(&server_config.name, name, "input-schema", &input_schema)?;
        let output_validator = tool
            .output_schema
            .as_ref()
            .map(|schema| {
                let schema = serde_json::Value::Object((**schema).clone());
                build_validator(&server_config.name, name, "output-schema", &schema)
            })
            .transpose()?;

        resolved.push(ResolvedTool {
            tool,
            input_validator,
            output_validator,
        });
    }

    Ok((toolset, resolved))
}

fn build_validator(
    server_name: &str,
    tool_name: &str,
    schema_name: &str,
    schema: &serde_json::Value,
) -> Result<jsonschema::Validator> {
    jsonschema::validator_for(schema).map_err(|e| {
        anyhow::anyhow!("Server '{server_name}': tool '{tool_name}' has invalid {schema_name}: {e}")
    })
}

impl Service for McpService {
    fn config_handler(&self) -> Option<Box<dyn ConfigHandler>> {
        Some(Box::new(McpServerConfigHandler::new(Arc::clone(
            &self.config,
        ))))
    }

    fn set_component_host(&self, component_host: Arc<dyn ComponentHost>) {
        *self.component_host.lock().unwrap() = Some(component_host);
    }

    fn start(&self) -> Result<()> {
        let mut server_configs = {
            let mut config = self.config.lock().unwrap();
            std::mem::take(&mut *config)
        };

        let component_host = self
            .component_host
            .lock()
            .unwrap()
            .clone()
            .expect("set_component_host must be called before start");

        if server_configs.is_empty() {
            tracing::info!(
                "No MCP server configured. Starting default on 127.0.0.1:3001 \
                 with all discovered tools and toolsets."
            );
            server_configs.push(config::default_server());
        }

        // Bind every address before resolving tools or building any server, so
        // an address that is taken fails startup with nothing left running.
        let mut listeners = Vec::with_capacity(server_configs.len());
        for server_config in &server_configs {
            let addr: SocketAddr = format!("{}:{}", server_config.host, server_config.port)
                .parse()
                .map_err(|e| {
                    anyhow::anyhow!(
                        "Server '{}': invalid address '{}:{}': {e}",
                        server_config.name,
                        server_config.host,
                        server_config.port,
                    )
                })?;
            let listener = std::net::TcpListener::bind(addr).map_err(|e| {
                anyhow::anyhow!("Server '{}': cannot bind {addr}: {e}", server_config.name)
            })?;
            listener.set_nonblocking(true)?;
            listeners.push((addr, listener));
        }

        // Resolving `tool` and `toolset` components means invoking their async
        // metadata/list functions. It runs on a thread of its own with its own
        // executor since sync `start` is itself called from within a runtime.
        let resolved = {
            let component_host = Arc::clone(&component_host);
            let server_configs = server_configs.clone();
            std::thread::Builder::new()
                .name("mcp-resolve-tools".to_string())
                .spawn(move || {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()?
                        .block_on(async {
                            let mut resolved = Vec::new();
                            for server_config in &server_configs {
                                resolved.push(
                                    resolve_tools(server_config, Arc::clone(&component_host))
                                        .await?,
                                );
                            }
                            Ok::<_, anyhow::Error>(resolved)
                        })
                })
                .map_err(|e| anyhow::anyhow!("could not start a thread to resolve tools: {e}"))?
                .join()
                .map_err(|_| anyhow::anyhow!("resolving tools panicked"))??
        };

        let mut handles = Vec::new();

        for ((server_config, (toolset, tools)), (addr, listener)) in
            server_configs.into_iter().zip(resolved).zip(listeners)
        {
            let tool_count = tools.len();
            let origin_policy = OriginPolicy::from_config(
                server_config.allowed_origins.as_deref(),
                &server_config.host,
            );

            let tracer_provider = server_config
                .otlp_endpoint
                .as_deref()
                .map(|ep| {
                    crate::server::build_tracer_provider(
                        ep,
                        &server_config.otlp_protocol,
                        &server_config.name,
                    )
                })
                .transpose()?;

            let server = McpServer::new(
                toolset,
                tools,
                server_config.propagate_request_meta,
                server_config.propagate_result_meta,
                addr,
                origin_policy,
                tracer_provider,
            );

            tracing::info!(
                server_name = server_config.name,
                "Starting MCP server with {tool_count} {}",
                if tool_count == 1 { "tool" } else { "tools" },
            );

            let shutdown_rx = self.shutdown_rx.clone();
            handles.push(tokio::spawn(async move {
                if let Err(err) = server.run(listener, shutdown_rx).await {
                    tracing::error!(server_name = server_config.name, "MCP server error: {err}");
                }
            }));
        }

        *self.tasks.lock().unwrap() = handles;
        Ok(())
    }

    fn shutdown(&self) -> Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async {
            let _ = self.shutdown_tx.send(true);
            let handles: Vec<_> = {
                let mut tasks = self.tasks.lock().unwrap();
                std::mem::take(&mut *tasks)
            };
            for handle in handles {
                let _ = handle.await;
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::future::Future;

    use composable_runtime::{Component, ComponentInstance, ComponentInvoker, Selector, Val};

    use super::*;

    // A host with no components, for servers with no tools.
    struct EmptyHost;

    impl ComponentInvoker for EmptyHost {
        fn invoke<'a>(
            &'a self,
            _component_name: &'a str,
            _function_name: &'a str,
            _args: Vec<Val>,
            _env: Option<HashMap<String, String>>,
        ) -> Pin<Box<dyn Future<Output = Result<Option<Val>>> + Send + 'a>> {
            Box::pin(async { anyhow::bail!("no components") })
        }
    }

    impl ComponentHost for EmptyHost {
        fn get_component(&self, _name: &str) -> Option<&Component> {
            None
        }

        fn list_components(&self, _selector: Option<&Selector>) -> Vec<&Component> {
            Vec::new()
        }

        fn instantiate<'a>(
            &'a self,
            _component_name: &'a str,
            _env: Option<HashMap<String, String>>,
        ) -> Pin<Box<dyn Future<Output = Result<ComponentInstance>> + Send + 'a>> {
            Box::pin(async { anyhow::bail!("no components") })
        }
    }

    fn server(name: &str, port: u16) -> McpServerConfig {
        McpServerConfig {
            name: name.to_string(),
            host: "127.0.0.1".to_string(),
            port,
            allowed_origins: None,
            tool_selector: None,
            propagate_request_meta: Vec::new(),
            propagate_result_meta: Vec::new(),
            otlp_endpoint: None,
            otlp_protocol: "grpc".to_string(),
        }
    }

    fn service(servers: Vec<McpServerConfig>) -> McpService {
        let service = McpService::default();
        service.set_component_host(Arc::new(EmptyHost));
        service.config.lock().unwrap().extend(servers);
        service
    }

    #[tokio::test]
    async fn a_taken_address_fails_start_of_any_servers() {
        // A free port, released so that both servers ask for it.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let service = service(vec![server("first", port), server("second", port)]);

        let error = service
            .start()
            .expect_err("the second server's address is taken");

        assert!(
            error.to_string().contains("'second': cannot bind"),
            "{error}"
        );
        assert!(service.tasks.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_started_server_serves_until_shutdown() {
        // Port 0 binds any free port.
        let service = service(vec![server("only", 0)]);

        service.start().expect("start");
        assert_eq!(service.tasks.lock().unwrap().len(), 1);

        service.shutdown().await;
        assert!(service.tasks.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn resolve_tools_rejects_duplicate_tool_names() {
        use composable_runtime::{ComponentMetadata, Export, Interface, InterfaceName};
        use composable_tools::{TOOL_METADATA, TOOLSET_LIST};
        use serde_json::json;

        struct CollisionHost(HashMap<String, Component>);

        impl ComponentInvoker for CollisionHost {
            fn invoke<'a>(
                &'a self,
                component_name: &'a str,
                function_name: &'a str,
                _args: Vec<Val>,
                _env: Option<HashMap<String, String>>,
            ) -> Pin<Box<dyn Future<Output = Result<Option<Val>>> + Send + 'a>> {
                let value = match (component_name, function_name) {
                    ("calc_add", TOOL_METADATA) => json!({
                        "name": "calc_add",
                        "title": null,
                        "description": null,
                        "input-schema": "{\"type\":\"object\"}",
                        "output-schema": null,
                        "annotations": null,
                        "meta": []
                    }),
                    ("calc", TOOLSET_LIST) => json!([{
                        "name": "add",
                        "title": null,
                        "description": null,
                        "input-schema": "{\"type\":\"object\"}",
                        "output-schema": null,
                        "annotations": null,
                        "meta": []
                    }]),
                    _ => panic!("unexpected invoke {component_name}:{function_name}"),
                };
                Box::pin(async move { Ok(Some(Val::Json(value))) })
            }
        }

        impl ComponentHost for CollisionHost {
            fn get_component(&self, name: &str) -> Option<&Component> {
                self.0.get(name)
            }

            fn list_components(&self, _selector: Option<&Selector>) -> Vec<&Component> {
                self.0.values().collect()
            }

            fn instantiate<'a>(
                &'a self,
                _component_name: &'a str,
                _env: Option<HashMap<String, String>>,
            ) -> Pin<Box<dyn Future<Output = Result<ComponentInstance>> + Send + 'a>> {
                Box::pin(async { anyhow::bail!("no bytes") })
            }
        }

        let make = |name: &str, iface: &str| Component {
            metadata: ComponentMetadata {
                name: name.to_string(),
                namespace: None,
                package: None,
                labels: HashMap::new(),
                dependents: None,
                exports: vec![Export {
                    name: iface.to_string(),
                    interface: Some(Interface {
                        name: Some(InterfaceName::parse(iface).unwrap()),
                    }),
                }],
            },
            functions: HashMap::new(),
        };

        let host = Arc::new(CollisionHost(HashMap::from([
            (
                "calc_add".to_string(),
                make("calc_add", "composable:tools/tool@0.2.0"),
            ),
            (
                "calc".to_string(),
                make("calc", "composable:tools/toolset@0.2.0"),
            ),
        ])));

        let err = resolve_tools(&server("mcp", 0), host)
            .await
            .err()
            .expect("expected duplicate tool name error")
            .to_string();
        assert!(
            err.contains("duplicate tool name 'calc_add'"),
            "unexpected error: {err}"
        );
    }
}
