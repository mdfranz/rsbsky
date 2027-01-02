//! Read-only stdio MCP server exposing Bluesky reads and the local audit log.
//!
//! Uses `rmcp` over newline-delimited JSON-RPC on stdin/stdout. Diagnostics go only to
//! stderr; stdout is reserved exclusively for protocol frames.

pub mod server;
pub mod types;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use rmcp::ServiceExt;
use rmcp::service::{QuitReason, ServerInitializeError};
use tracing::Instrument;

use crate::bsky;

pub const DEFAULT_TOOL_DEADLINE: Duration = Duration::from_secs(30);
pub const DEFAULT_MAX_CONCURRENT: usize = 8;
pub const DEFAULT_RESPONSE_BUDGET: usize = 64 * 1024;

/// Configuration supplied by the CLI layer to start the stdio MCP server.
pub struct McpConfig {
    pub pds: String,
    pub state_path: Result<PathBuf, String>,
    pub audit_path: Result<PathBuf, String>,
    pub credentials: Arc<dyn Fn() -> Option<bsky::Credentials> + Send + Sync>,
    pub tool_deadline: Duration,
    pub max_concurrent: usize,
    pub response_budget: usize,
}

impl McpConfig {
    pub fn with_defaults(
        pds: String,
        state_path: Result<PathBuf, String>,
        audit_path: Result<PathBuf, String>,
        credentials: Arc<dyn Fn() -> Option<bsky::Credentials> + Send + Sync>,
    ) -> Self {
        Self {
            pds,
            state_path,
            audit_path,
            credentials,
            tool_deadline: DEFAULT_TOOL_DEADLINE,
            max_concurrent: DEFAULT_MAX_CONCURRENT,
            response_budget: DEFAULT_RESPONSE_BUDGET,
        }
    }
}

/// Serves the read-only MCP server over stdio until stdin reaches EOF or the session ends.
pub async fn run_stdio(config: McpConfig) -> Result<(), String> {
    let session_span = tracing::info_span!(
        "mcp.session",
        logfire.msg = "mcp.session",
        outcome = tracing::field::Empty,
        shutdown_reason = tracing::field::Empty,
    );

    async {
        let server = server::McpServer::new(config);
        match server.serve(rmcp::transport::stdio()).await {
            Err(ServerInitializeError::ConnectionClosed(_)) => {
                let span = tracing::Span::current();
                span.record("outcome", "ok");
                span.record("shutdown_reason", "eof_before_init");
                Ok(())
            }
            Err(ServerInitializeError::Cancelled) => {
                let span = tracing::Span::current();
                span.record("outcome", "ok");
                span.record("shutdown_reason", "cancelled");
                Ok(())
            }
            Err(_) => {
                let span = tracing::Span::current();
                span.record("outcome", "error");
                span.record("shutdown_reason", "init_error");
                Err("mcp session initialization failed".to_string())
            }
            Ok(service) => match service.waiting().await {
                Ok(QuitReason::Closed) => {
                    let span = tracing::Span::current();
                    span.record("outcome", "ok");
                    span.record("shutdown_reason", "eof");
                    Ok(())
                }
                Ok(QuitReason::Cancelled) => {
                    let span = tracing::Span::current();
                    span.record("outcome", "ok");
                    span.record("shutdown_reason", "cancelled");
                    Ok(())
                }
                Ok(QuitReason::JoinError(_)) | Ok(_) | Err(_) => {
                    let span = tracing::Span::current();
                    span.record("outcome", "error");
                    span.record("shutdown_reason", "join_error");
                    Err("mcp session ended abnormally".to_string())
                }
            },
        }
    }
    .instrument(session_span)
    .await
}
