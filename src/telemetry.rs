//! Optional observability through [Pydantic Logfire](https://logfire.pydantic.dev).
//!
//! rsbsky is instrumented with the `tracing` crate (spans for commands, requests and TUI
//! background work), which costs nothing while no subscriber is installed. Exporting is
//! switched on **only** when `LOGFIRE_TOKEN` is set and non-empty, and only if the crate was
//! built with the `logfire` feature (the default).
//!
//! What is sent: the command, operation names, HTTP method/status, XRPC error *codes*,
//! counts, outcomes and timings. What is never sent: the app password, access tokens,
//! request URLs or bodies, handles, DIDs, post text, or error messages that could contain
//! them. The console exporter is disabled, so the terminal UI is never drawn over.
//!
//! Standard Logfire environment variables apply (`LOGFIRE_SERVICE_NAME`,
//! `LOGFIRE_ENVIRONMENT`, `LOGFIRE_BASE_URL`, `LOGFIRE_SEND_TO_LOGFIRE`, `RUST_LOG`).

/// A token counts only if it is non-empty after trimming.
pub fn token_present(value: Option<&str>) -> bool {
    value.is_some_and(|v| !v.trim().is_empty())
}

/// Whether telemetry would be exported in this process.
pub fn requested() -> bool {
    cfg!(feature = "logfire") && token_present(std::env::var("LOGFIRE_TOKEN").ok().as_deref())
}

/// Holds the exporter for the life of the process. Call [`Telemetry::shutdown`] before
/// exiting: `std::process::exit` skips destructors, so dropping is not enough to flush.
pub struct Telemetry {
    #[cfg(feature = "logfire")]
    inner: Option<logfire::Logfire>,
}

/// How long exit may wait for pending spans. Exporting happens on a background thread; an
/// unreachable collector must not make the CLI hang.
#[cfg(feature = "logfire")]
const FLUSH_BUDGET: std::time::Duration = std::time::Duration::from_secs(3);

impl Telemetry {
    /// Telemetry that does nothing.
    pub fn off() -> Self {
        Telemetry {
            #[cfg(feature = "logfire")]
            inner: None,
        }
    }

    /// Whether spans are being exported.
    pub fn active(&self) -> bool {
        #[cfg(feature = "logfire")]
        {
            self.inner.is_some()
        }
        #[cfg(not(feature = "logfire"))]
        {
            false
        }
    }

    /// Starts exporting if `LOGFIRE_TOKEN` is set. A configuration problem is reported once on
    /// stderr and never stops the program.
    pub fn init() -> Self {
        #[cfg(feature = "logfire")]
        {
            if !requested() {
                return Telemetry::off();
            }
            match configure() {
                Ok(l) => return Telemetry { inner: Some(l) },
                Err(e) => eprintln!("warning: logfire disabled: {e}"),
            }
        }
        Telemetry::off()
    }

    /// Starts exporting for the given command. For `"mcp"`, installs a strict allowlist filter
    /// on the Logfire tracing layer so only reviewed application spans can be exported, even
    /// under verbose `RUST_LOG`.
    pub fn init_for_command(command: &str) -> Self {
        if command != "mcp" {
            return Self::init();
        }
        #[cfg(feature = "logfire")]
        {
            if !requested() {
                return Telemetry::off();
            }
            match configure_mcp() {
                Ok(l) => return Telemetry { inner: Some(l) },
                Err(e) => eprintln!("warning: logfire disabled: {e}"),
            }
        }
        Telemetry::off()
    }

    /// Flushes pending spans, waiting at most a few seconds.
    pub fn shutdown(self) {
        #[cfg(feature = "logfire")]
        if let Some(l) = self.inner {
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(l.shutdown());
            });
            if rx.recv_timeout(FLUSH_BUDGET).is_err() {
                // collector unreachable or slow: give up rather than delay exit
            }
        }
    }
}

/// Strict allowlist for MCP telemetry export: only the four reviewed application spans from
/// `rsbsky` may pass through to Logfire, regardless of `RUST_LOG`.
#[cfg(any(feature = "logfire", test))]
fn mcp_span_allowed(meta: &tracing::Metadata<'_>) -> bool {
    meta.is_span()
        && (meta.target() == "rsbsky" || meta.target().starts_with("rsbsky::"))
        && matches!(meta.name(), "command" | "mcp.session" | "mcp.tool" | "xrpc")
}

#[cfg(feature = "logfire")]
struct McpAllowlistFilter;

#[cfg(feature = "logfire")]
impl<S: tracing::Subscriber> tracing_subscriber::layer::Filter<S> for McpAllowlistFilter {
    fn enabled(
        &self,
        meta: &tracing::Metadata<'_>,
        _ctx: &tracing_subscriber::layer::Context<'_, S>,
    ) -> bool {
        mcp_span_allowed(meta)
    }

    fn callsite_enabled(
        &self,
        meta: &'static tracing::Metadata<'static>,
    ) -> tracing::subscriber::Interest {
        if mcp_span_allowed(meta) {
            tracing::subscriber::Interest::always()
        } else {
            tracing::subscriber::Interest::never()
        }
    }
}

#[cfg(feature = "logfire")]
fn configure_builder() -> logfire::config::LogfireConfigBuilder {
    // `send_to_logfire` is left alone on purpose: setting it here would override the user's
    // LOGFIRE_SEND_TO_LOGFIRE (e.g. `no`). A token is already known to be present.
    let mut b = logfire::configure()
        .with_service_version(env!("CARGO_PKG_VERSION"))
        // The SDK defaults to TRACE when exporting, which would also ship hyper's and rustls's
        // connection-level events (hostnames, IP addresses, ports). Our spans are INFO; RUST_LOG
        // still overrides this for anyone who wants to debug.
        .with_default_level_filter(tracing::level_filters::LevelFilter::INFO)
        .with_console(None); // a full-screen TUI must never share the terminal with log output
    if std::env::var_os("LOGFIRE_SERVICE_NAME").is_none() {
        b = b.with_service_name("rsbsky");
    }
    b
}

#[cfg(feature = "logfire")]
fn configure() -> Result<logfire::Logfire, logfire::ConfigureError> {
    configure_builder().finish()
}

#[cfg(feature = "logfire")]
fn configure_mcp() -> Result<logfire::Logfire, Box<dyn std::error::Error + Send + Sync>> {
    use tracing_subscriber::Layer as _;
    use tracing_subscriber::layer::SubscriberExt as _;

    // Use `.local()` so the SDK does not install the global `log` bridge or an unfiltered
    // global tracing subscriber. Also disable the SDK panic hook because it emits raw panic
    // messages and backtraces directly to the exporter, bypassing the tracing layer filter.
    let lf = configure_builder()
        .local()
        .with_install_panic_handler(false)
        .finish()?;
    let subscriber =
        tracing_subscriber::registry().with(lf.tracing_layer().with_filter(McpAllowlistFilter));
    if let Err(e) = tracing::subscriber::set_global_default(subscriber) {
        let _ = lf.shutdown();
        return Err(Box::new(e));
    }
    Ok(lf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_non_empty_token_turns_telemetry_on() {
        assert!(!token_present(None));
        assert!(!token_present(Some("")));
        assert!(!token_present(Some("  \t")));
        assert!(token_present(Some("pylf_v1_abc")));
    }

    #[test]
    fn off_telemetry_is_inert() {
        let t = Telemetry::off();
        assert!(!t.active());
        t.shutdown();
    }

    #[test]
    fn mcp_allowlist_only_permits_reviewed_application_spans() {
        macro_rules! meta {
            ($target:expr, $name:expr, $kind:expr) => {{
                static META: tracing::Metadata<'static> = tracing::metadata::Metadata::new(
                    $name,
                    $target,
                    tracing::Level::INFO,
                    None,
                    None,
                    None,
                    tracing::field::FieldSet::new(&[], tracing::callsite::Identifier(&CALLSITE)),
                    $kind,
                );
                static CALLSITE: tracing::callsite::DefaultCallsite =
                    tracing::callsite::DefaultCallsite::new(&META);
                &META
            }};
        }

        // Allowed application spans.
        assert!(mcp_span_allowed(meta!(
            "rsbsky",
            "command",
            tracing::metadata::Kind::SPAN
        )));
        assert!(mcp_span_allowed(meta!(
            "rsbsky::cli",
            "command",
            tracing::metadata::Kind::SPAN
        )));
        assert!(mcp_span_allowed(meta!(
            "rsbsky::mcp",
            "mcp.session",
            tracing::metadata::Kind::SPAN
        )));
        assert!(mcp_span_allowed(meta!(
            "rsbsky::mcp::server",
            "mcp.tool",
            tracing::metadata::Kind::SPAN
        )));
        assert!(mcp_span_allowed(meta!(
            "rsbsky::bsky::client",
            "xrpc",
            tracing::metadata::Kind::SPAN
        )));

        // Non-allowlisted rsbsky spans are rejected.
        assert!(!mcp_span_allowed(meta!(
            "rsbsky::tui",
            "feed session",
            tracing::metadata::Kind::SPAN
        )));

        // Third-party targets are rejected even if they reuse an allowed span name or prefix.
        assert!(!mcp_span_allowed(meta!(
            "rsbsky_other",
            "command",
            tracing::metadata::Kind::SPAN
        )));
        assert!(!mcp_span_allowed(meta!(
            "rmcp::service",
            "command",
            tracing::metadata::Kind::SPAN
        )));
        assert!(!mcp_span_allowed(meta!(
            "hyper_util::client",
            "xrpc",
            tracing::metadata::Kind::SPAN
        )));
        assert!(!mcp_span_allowed(meta!(
            "reqwest::connect",
            "xrpc",
            tracing::metadata::Kind::SPAN
        )));
        assert!(!mcp_span_allowed(meta!(
            "rustls::client",
            "mcp.tool",
            tracing::metadata::Kind::SPAN
        )));
        assert!(!mcp_span_allowed(meta!(
            "tokio::task",
            "mcp.session",
            tracing::metadata::Kind::SPAN
        )));

        // Events are always rejected even when emitted from rsbsky with an allowed name.
        assert!(!mcp_span_allowed(meta!(
            "rsbsky::mcp",
            "command",
            tracing::metadata::Kind::EVENT
        )));
    }
}
