use std::collections::HashMap;
use std::env;
use std::ffi::OsString;
use std::io;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use anyhow::anyhow;
use futures::future::BoxFuture;
use futures::FutureExt;
use code_protocol::approvals::ElicitationAction as ProtocolElicitationAction;
use code_protocol::approvals::ElicitationRequest;
use code_protocol::mcp::RequestId as ProtocolRequestId;
use mcp_types::CallToolRequestParams;
use mcp_types::CallToolResult;
use mcp_types::InitializeRequestParams;
use mcp_types::InitializeResult;
use mcp_types::ListResourceTemplatesRequestParams;
use mcp_types::ListResourceTemplatesResult;
use mcp_types::ListResourcesRequestParams;
use mcp_types::ListResourcesResult;
use mcp_types::ListToolsRequestParams;
use mcp_types::ListToolsResult;
use mcp_types::MCP_SCHEMA_VERSION;
use mcp_types::ReadResourceRequestParams;
use mcp_types::ReadResourceResult;
use rmcp::model::CallToolRequestParam;
use rmcp::model::CreateElicitationResult;
use rmcp::model::InitializeRequestParam;
use rmcp::model::PaginatedRequestParam;
use rmcp::model::ReadResourceRequestParam;
use rmcp::service::RoleClient;
use rmcp::service::RunningService;
use rmcp::service::{self};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::child_process::TokioChildProcess;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
#[cfg(unix)]
use process_wrap::tokio::ProcessGroup;
#[cfg(unix)]
use process_wrap::tokio::TokioCommandWrap;
use serde_json::Value;
use tokio::io::AsyncBufReadExt;
use tokio::io::BufReader;
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio::time;
use tracing::info;
use tracing::warn;

use crate::logging_client_handler::LoggingClientHandler;
use crate::utils::apply_default_headers;
use crate::utils::build_default_headers;
use crate::utils::convert_call_tool_result;
use crate::utils::convert_to_mcp;
use crate::utils::convert_to_rmcp;
use crate::utils::create_env_for_mcp_server;
use crate::utils::run_with_timeout;

pub type StreamableHttpClientConfig = StreamableHttpClientTransportConfig;

#[cfg(unix)]
fn configure_stdio_child_lifecycle(mut command: Command) -> TokioCommandWrap {
    // Keep each MCP server tree separate from the TUI's foreground process
    // group. Linux also asks the kernel to terminate the direct server process
    // if Code disappears before normal async cleanup can run.
    unsafe {
        command.pre_exec(|| {
            #[cfg(target_os = "linux")]
            {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) == -1 {
                    return Err(io::Error::last_os_error());
                }
                if libc::getppid() == 1 {
                    libc::raise(libc::SIGTERM);
                }
            }
            Ok(())
        });
    }
    let mut command = TokioCommandWrap::from(command);
    command.wrap(ProcessGroup::leader());
    command
}

#[cfg(not(unix))]
fn configure_stdio_child_lifecycle(command: Command) -> Command {
    command
}

enum PendingTransport {
    ChildProcess(TokioChildProcess),
    StreamableHttp(StreamableHttpClientTransport<reqwest::Client>),
}

enum ClientState {
    Connecting {
        transport: Option<PendingTransport>,
    },
    Ready {
        service: Arc<RunningService<RoleClient, LoggingClientHandler>>,
    },
}

/// MCP client implemented on top of the official `rmcp` SDK.
/// <https://github.com/modelcontextprotocol/rust-sdk>
pub struct RmcpClient {
    state: Mutex<ClientState>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElicitationResponse {
    pub action: ProtocolElicitationAction,
    pub content: Option<Value>,
    #[allow(dead_code)]
    pub meta: Option<Value>,
}

impl From<CreateElicitationResult> for ElicitationResponse {
    fn from(value: CreateElicitationResult) -> Self {
        let action = match value.action {
            rmcp::model::ElicitationAction::Accept => ProtocolElicitationAction::Accept,
            rmcp::model::ElicitationAction::Decline => ProtocolElicitationAction::Decline,
            rmcp::model::ElicitationAction::Cancel => ProtocolElicitationAction::Cancel,
        };
        Self {
            action,
            content: value.content,
            meta: None,
        }
    }
}

impl From<ElicitationResponse> for CreateElicitationResult {
    fn from(value: ElicitationResponse) -> Self {
        let action = match value.action {
            ProtocolElicitationAction::Accept => rmcp::model::ElicitationAction::Accept,
            ProtocolElicitationAction::Decline => rmcp::model::ElicitationAction::Decline,
            ProtocolElicitationAction::Cancel => rmcp::model::ElicitationAction::Cancel,
        };
        let content = match action {
            rmcp::model::ElicitationAction::Accept => {
                Some(value.content.unwrap_or_else(|| serde_json::json!({})))
            }
            rmcp::model::ElicitationAction::Decline | rmcp::model::ElicitationAction::Cancel => None,
        };
        Self {
            action,
            content,
        }
    }
}

/// Interface for sending elicitation requests to the UI and awaiting a response.
pub type SendElicitation = Box<
    dyn Fn(ProtocolRequestId, ElicitationRequest) -> BoxFuture<'static, Result<ElicitationResponse>>
        + Send
        + Sync,
>;

fn resolve_streamable_http_bearer_token(
    bearer_token: Option<String>,
    bearer_token_env_var: Option<String>,
) -> Option<String> {
    bearer_token.or_else(|| bearer_token_env_var.and_then(|env_var| env::var(env_var).ok()))
}

impl RmcpClient {
    pub async fn new_stdio_client(
        program: OsString,
        args: Vec<OsString>,
        env: Option<HashMap<String, String>>,
    ) -> io::Result<Self> {
        let program_name = program.to_string_lossy().into_owned();
        let mcp_env = create_env_for_mcp_server(env.clone());
        let program = crate::program_resolver::resolve(program, &mcp_env)?;
        let mut last_err: Option<io::Error> = None;
        let mut spawned: Option<(TokioChildProcess, Option<tokio::process::ChildStderr>)> = None;

        for delay_ms in [0u64, 10, 50] {
            let mut command = Command::new(&program);
            command
                .kill_on_drop(true)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .env_clear()
                .envs(mcp_env.iter())
                .args(&args);
            let command = configure_stdio_child_lifecycle(command);

            match TokioChildProcess::builder(command)
                .stderr(Stdio::piped())
                .spawn()
            {
                Ok(child) => {
                    spawned = Some(child);
                    break;
                }
                Err(err)
                    if err.kind() == io::ErrorKind::WouldBlock
                        || matches!(err.raw_os_error(), Some(35 | 12)) =>
                {
                    last_err = Some(err);
                    if delay_ms > 0 {
                        time::sleep(Duration::from_millis(delay_ms)).await;
                    }
                }
                Err(err) => return Err(err),
            }
        }

        let (transport, stderr) = spawned
            .ok_or_else(|| last_err.unwrap_or_else(|| io::Error::other("failed to spawn rmcp server")))?;

        if let Some(stderr) = stderr {
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr).lines();
                loop {
                    match reader.next_line().await {
                        Ok(Some(line)) => {
                            info!("MCP server stderr ({program_name}): {line}");
                        }
                        Ok(None) => break,
                        Err(error) => {
                            warn!("Failed to read MCP server stderr ({program_name}): {error}");
                            break;
                        }
                    }
                }
            });
        }

        Ok(Self {
            state: Mutex::new(ClientState::Connecting {
                transport: Some(PendingTransport::ChildProcess(transport)),
            }),
        })
    }

    pub fn new_streamable_http_client(
        url: String,
        bearer_token: Option<String>,
        bearer_token_env_var: Option<String>,
        http_headers: Option<HashMap<String, String>>,
        env_http_headers: Option<HashMap<String, String>>,
    ) -> Result<Self> {
        let default_headers = build_default_headers(http_headers, env_http_headers)?;
        let bearer_token =
            resolve_streamable_http_bearer_token(bearer_token, bearer_token_env_var);

        let mut config = StreamableHttpClientTransportConfig::with_uri(url);
        if let Some(token) = bearer_token {
            config = config.auth_header(token);
        }

        let http_client = apply_default_headers(reqwest::Client::builder(), &default_headers).build()?;
        let transport = StreamableHttpClientTransport::with_client(http_client, config);

        Ok(Self {
            state: Mutex::new(ClientState::Connecting {
                transport: Some(PendingTransport::StreamableHttp(transport)),
            }),
        })
    }

    /// Perform the initialization handshake with the MCP server.
    /// <https://modelcontextprotocol.io/specification/2025-06-18/basic/lifecycle#initialization>
    pub async fn initialize(
        &self,
        params: InitializeRequestParams,
        timeout: Option<Duration>,
        send_elicitation: SendElicitation,
    ) -> Result<InitializeResult> {
        let transport = {
            let mut guard = self.state.lock().await;
            match &mut *guard {
                ClientState::Connecting { transport } => transport
                    .take()
                    .ok_or_else(|| anyhow!("client already initializing"))?,
                ClientState::Ready { .. } => {
                    return Err(anyhow!("client already initialized"));
                }
            }
        };

        let client_info = convert_to_rmcp::<_, InitializeRequestParam>(params.clone())?;
        let client_handler = LoggingClientHandler::new(client_info, send_elicitation);
        let is_stdio = matches!(&transport, PendingTransport::ChildProcess(_));
        let service_future = match transport {
            PendingTransport::ChildProcess(transport) => {
                service::serve_client(client_handler.clone(), transport).boxed()
            }
            PendingTransport::StreamableHttp(transport) => {
                service::serve_client(client_handler, transport).boxed()
            }
        };

        let service = match timeout {
            Some(duration) => match time::timeout(duration, service_future).await {
                Ok(Ok(service)) => service,
                Ok(Err(err)) => return Err(handshake_failed_error(err)),
                Err(_) => return Err(handshake_timeout_error(duration)),
            },
            None => match service_future.await {
                Ok(service) => service,
                Err(err) => return Err(handshake_failed_error(err)),
            },
        };

        let initialize_result_rmcp = service
            .peer()
            .peer_info()
            .ok_or_else(|| anyhow!("handshake succeeded but server info was missing"))?;
        let initialize_result: InitializeResult = convert_to_mcp(initialize_result_rmcp)?;

        validate_server_protocol(&initialize_result.protocol_version, is_stdio)?;
        if initialize_result.protocol_version != MCP_SCHEMA_VERSION {
            info!(
                protocol_version = %initialize_result.protocol_version,
                "negotiated an older supported MCP stdio protocol"
            );
        }

        {
            let mut guard = self.state.lock().await;
            *guard = ClientState::Ready {
                service: Arc::new(service),
            };
        }

        Ok(initialize_result)
    }

    pub async fn list_tools(
        &self,
        params: Option<ListToolsRequestParams>,
        timeout: Option<Duration>,
    ) -> Result<ListToolsResult> {
        let service = self.service().await?;
        let rmcp_params = params
            .map(convert_to_rmcp::<_, PaginatedRequestParam>)
            .transpose()?;

        let fut = service.list_tools(rmcp_params);
        let result = run_with_timeout(fut, timeout, "tools/list").await?;
        convert_to_mcp(result)
    }

    pub async fn list_resources(
        &self,
        params: Option<ListResourcesRequestParams>,
        timeout: Option<Duration>,
    ) -> Result<ListResourcesResult> {
        let service = self.service().await?;
        let rmcp_params = params
            .map(convert_to_rmcp::<_, PaginatedRequestParam>)
            .transpose()?;

        let fut = service.list_resources(rmcp_params);
        let result = run_with_timeout(fut, timeout, "resources/list").await?;
        convert_to_mcp(result)
    }

    pub async fn list_resource_templates(
        &self,
        params: Option<ListResourceTemplatesRequestParams>,
        timeout: Option<Duration>,
    ) -> Result<ListResourceTemplatesResult> {
        let service = self.service().await?;
        let rmcp_params = params
            .map(convert_to_rmcp::<_, PaginatedRequestParam>)
            .transpose()?;

        let fut = service.list_resource_templates(rmcp_params);
        let result = run_with_timeout(fut, timeout, "resources/templates/list").await?;
        convert_to_mcp(result)
    }

    pub async fn read_resource(
        &self,
        params: ReadResourceRequestParams,
        timeout: Option<Duration>,
    ) -> Result<ReadResourceResult> {
        let service = self.service().await?;
        let rmcp_params: ReadResourceRequestParam = convert_to_rmcp(params)?;

        let fut = service.read_resource(rmcp_params);
        let result = run_with_timeout(fut, timeout, "resources/read").await?;
        convert_to_mcp(result)
    }

    pub async fn call_tool(
        &self,
        name: String,
        arguments: Option<serde_json::Value>,
        timeout: Option<Duration>,
    ) -> Result<CallToolResult> {
        let service = self.service().await?;
        let params = CallToolRequestParams { arguments, name };
        let rmcp_params: CallToolRequestParam = convert_to_rmcp(params)?;
        let fut = service.call_tool(rmcp_params);
        let rmcp_result = run_with_timeout(fut, timeout, "tools/call").await?;
        convert_call_tool_result(rmcp_result)
    }

    async fn service(&self) -> Result<Arc<RunningService<RoleClient, LoggingClientHandler>>> {
        let guard = self.state.lock().await;
        match &*guard {
            ClientState::Ready { service } => Ok(Arc::clone(service)),
            ClientState::Connecting { .. } => Err(anyhow!("MCP client not initialized")),
        }
    }

    pub async fn shutdown(&self) {
        if let Ok(service) = self.service().await {
            service.cancellation_token().cancel();
        }
    }
}

// These versions share the JSON-RPC stdio handshake and the request/result
// schemas supported by this client. Streamable HTTP has transport-specific
// negotiation rules; retain its existing version requirement.
const LEGACY_STDIO_SCHEMA_VERSIONS: &[&str] = &["2024-11-05", "2025-03-26"];

fn validate_server_protocol(reported_version: &str, is_stdio: bool) -> Result<()> {
    if reported_version == MCP_SCHEMA_VERSION
        || (is_stdio && LEGACY_STDIO_SCHEMA_VERSIONS.contains(&reported_version))
    {
        return Ok(());
    }

    let mut expected = MCP_SCHEMA_VERSION.to_owned();
    if is_stdio {
        for version in LEGACY_STDIO_SCHEMA_VERSIONS {
            expected.push_str(", ");
            expected.push_str(version);
        }
    }
    Err(anyhow!(
        "MCP server reported unsupported protocol version {reported_version}; supported versions for this transport: {expected}."
    ))
}

fn handshake_failed_error(err: impl Into<anyhow::Error>) -> anyhow::Error {
    let err = err.into();
    anyhow!(
        "handshaking with MCP server failed: {err} (this client requests MCP schema version {MCP_SCHEMA_VERSION})"
    )
}

fn handshake_timeout_error(duration: Duration) -> anyhow::Error {
    anyhow!(
        "timed out handshaking with MCP server after {duration:?} (expected MCP schema version {MCP_SCHEMA_VERSION})"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_schema_version_is_well_formed() {
        assert!(!MCP_SCHEMA_VERSION.is_empty());
        let parts: Vec<&str> = MCP_SCHEMA_VERSION.split('-').collect();
        assert_eq!(
            parts.len(),
            3,
            "MCP_SCHEMA_VERSION should be in YYYY-MM-DD format"
        );
        assert!(parts.iter().all(|segment| !segment.trim().is_empty()));
    }

    #[test]
    fn stdio_accepts_legacy_studio_and_current_protocols() {
        for version in ["2024-11-05", "2025-03-26", "2025-06-18"] {
            assert!(validate_server_protocol(version, true).is_ok(), "{version}");
        }
    }

    #[test]
    fn stdio_rejects_an_unknown_protocol() {
        let err = validate_server_protocol("9999-12-31", true).unwrap_err();
        assert!(err.to_string().contains("9999-12-31"));
    }

    #[test]
    fn streamable_http_keeps_its_existing_version_requirement() {
        assert!(validate_server_protocol(MCP_SCHEMA_VERSION, false).is_ok());
        assert!(validate_server_protocol("2024-11-05", false).is_err());
        assert!(validate_server_protocol("2025-03-26", false).is_err());
    }

    #[test]
    fn streamable_http_bearer_token_uses_explicit_value_without_prefixing() {
        let token = resolve_streamable_http_bearer_token(Some("Bearer token".to_string()), None)
            .expect("token should resolve");
        assert_eq!(token, "Bearer token");
    }

    #[test]
    fn streamable_http_bearer_token_reads_env_fallback() {
        let original = std::env::var_os("CODE_TEST_MCP_TOKEN");
        unsafe {
            std::env::set_var("CODE_TEST_MCP_TOKEN", "env-token");
        }

        let token = resolve_streamable_http_bearer_token(
            None,
            Some("CODE_TEST_MCP_TOKEN".to_string()),
        )
        .expect("token should resolve from env");
        assert_eq!(token, "env-token");

        match original {
            Some(value) => unsafe { std::env::set_var("CODE_TEST_MCP_TOKEN", value) },
            None => unsafe { std::env::remove_var("CODE_TEST_MCP_TOKEN") },
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn stdio_mcp_child_uses_its_own_process_group() {
        let tempdir = tempfile::tempdir().expect("create tempdir");
        let output_file = tempdir.path().join("process-group");
        let mut command = Command::new("sh");
        command
            .args([
                "-c",
                "printf '%s %s\\n' \"$$\" \"$(ps -o pgid= -p \"$$\")\" > \"$1\"; sleep 30",
                "sh",
            ])
            .arg(&output_file);
        let command = configure_stdio_child_lifecycle(command);
        let (transport, _) = TokioChildProcess::builder(command)
            .spawn()
            .expect("spawn lifecycle probe");
        let stdout = loop {
            if let Ok(contents) = std::fs::read_to_string(&output_file)
                && !contents.trim().is_empty()
            {
                break contents;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let mut values = stdout.split_whitespace();
        let pid = values.next().expect("child pid");
        let process_group = values.next().expect("child process group");

        assert_eq!(
            process_group, pid,
            "MCP child did not lead its process group"
        );
        drop(transport);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn dropping_stdio_mcp_transport_terminates_the_process_group() {
        let tempdir = tempfile::tempdir().expect("create tempdir");
        let pid_file = tempdir.path().join("pids");
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg("sleep 30 & child=$!; printf '%s %s\\n' \"$$\" \"$child\" > \"$1\"; wait")
            .arg("sh")
            .arg(&pid_file);
        let command = configure_stdio_child_lifecycle(command);

        let (transport, _) = TokioChildProcess::builder(command)
            .spawn()
            .expect("spawn process tree");

        let pids = loop {
            if let Ok(contents) = std::fs::read_to_string(&pid_file)
                && !contents.trim().is_empty()
            {
                break contents;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let mut pids = pids.split_whitespace();
        let process_group = pids
            .next()
            .expect("process group leader")
            .parse::<i32>()
            .expect("numeric process group leader");
        let grandchild = pids
            .next()
            .expect("grandchild pid")
            .parse::<i32>()
            .expect("numeric grandchild pid");

        drop(transport);
        tokio::time::sleep(Duration::from_millis(250)).await;
        let grandchild_survived = unsafe { libc::kill(grandchild, 0) == 0 };

        unsafe {
            libc::kill(-process_group, libc::SIGKILL);
            libc::kill(grandchild, libc::SIGKILL);
        }

        assert!(
            !grandchild_survived,
            "dropping the MCP transport left its grandchild running"
        );
    }
}
