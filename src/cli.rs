//! Command-line surface: clap definitions, environment resolution and dispatch.
//!
//! Syntax is idiomatic clap (see `docs/compat.md`); environment variables, command names,
//! flag names/defaults, exit codes (0 ok, 1 error, 2 usage) and file formats match bskyban.

use std::io::{BufRead, IsTerminal, Write};
use std::path::PathBuf;
use std::time::Duration;

use chrono::{DateTime, Utc};
use clap::{Args, Parser, Subcommand};
use serde::Serialize;
use tracing::Instrument;

use crate::app::App;
use crate::bsky::{self, Client, Post};
use crate::commands;
use crate::store::{self, Config, State, credentials};
use crate::telemetry::Telemetry;
use crate::termtext::{collapse_ws, human_age, sanitize, truncate_width};
use crate::tui::{self, theme};

/// Shortest allowed interval between background checks.
pub const MIN_REFRESH: Duration = Duration::from_secs(10);

const AFTER_HELP: &str = "\
Configuration:
  Run `rsbsky config set` to save defaults in config.json and (on Windows) store
  your app password encrypted in Windows Credential Manager.
  Precedence: CLI flags > environment variables > config / Credential Manager > defaults.

Environment:
  BSKY_HANDLE, BSKY_APP_PASSWORD   required (or `rsbsky config set`)
  BSKY_PDS                         optional, default https://bsky.social
  BSKYBAN_CONFIG                   optional config file (default <state dir>/config.json)
  BSKYBAN_STATE                    optional state file (default <state dir>/state.json)
  BSKYBAN_AUDIT                    optional audit log (default <state dir>/audit.jsonl)
  XDG_STATE_HOME                   moves the default state directory (must be absolute)
  BSKYBAN_BORING                   1 = same as --boring (disable fancy highlights and animations)
  BSKYBAN_MOTION                   0 = disable animations
  BSKYBAN_THEME                    auto (default), dark, light, ansi, dracula, catppuccin
  BROWSER                          opener for links (default open / rundll32 / xdg-open)
  NO_COLOR                         disable colour";

#[derive(Parser, Debug)]
#[command(
    name = "rsbsky",
    version = env!("RSBSKY_VERSION"),
    about = "rsbsky - review and block Bluesky followers (Rust port of bskyban)",
    after_help = AFTER_HELP,
    args_conflicts_with_subcommands = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Cmd>,
    /// With no command, `feed` runs: these are its options.
    #[command(flatten)]
    pub feed: FeedArgs,
}

#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// Your timeline, plus review of repost authors (the default)
    Feed(FeedArgs),
    /// Review new followers one at a time
    Review(ReviewArgs),
    /// Browse your own posts (TUI), or print them
    Posts(PostsArgs),
    /// Print posts from your home timeline (Following)
    Timeline(TimelineArgs),
    /// List followers needing a decision
    List(ListArgs),
    /// Show the audit log (no login needed)
    Log(LogArgs),
    /// Preview colour themes (no login needed)
    Themes,
    /// Manage saved configuration and credentials (no login needed)
    Config(ConfigArgs),
    /// Run a read-only MCP server on stdio
    #[cfg(feature = "mcp")]
    Mcp,
    /// Mark all current non-followed followers as old
    Baseline,
    /// Show a profile and its recent posts
    Show {
        /// Handle or DID
        who: String,
    },
    /// Block accounts
    Block(ActArgs),
    /// Unblock accounts
    Unblock(ActArgs),
    /// Follow accounts
    Follow(ActArgs),
    /// Unfollow accounts
    Unfollow(ActArgs),
    /// Mark accounts as kept
    Keep(ActArgs),
    /// Publish a post (use - to read the text from stdin)
    Post(PostArgs),
    /// Delete your own posts (at:// URI, bsky.app link or rkey)
    #[command(name = "delete-post")]
    DeletePost(PostRefsArgs),
    /// Like posts (at:// URI or bsky.app link)
    Like(PostRefsArgs),
    /// Remove likes
    Unlike(PostRefsArgs),
}

#[derive(Args, Debug, Default)]
pub struct FeedArgs {
    /// Timeline pages (100 posts each) to scan for repost authors
    #[arg(long, default_value_t = 3)]
    pub pages: u32,
    /// Include authors you skipped earlier
    #[arg(long)]
    pub backlog: bool,
    /// Background check interval (0 = off, otherwise at least 10s)
    #[arg(long, default_value = "30s", value_parser = parse_refresh)]
    pub refresh: Duration,
    /// Disable fancy highlights and animations
    #[arg(long)]
    pub boring: bool,
    /// Colour theme (default BSKYBAN_THEME or auto)
    #[arg(long)]
    pub theme: Option<String>,
    /// Print repost authors instead of starting the TUI
    #[arg(long)]
    pub list: bool,
    /// JSON Lines output (with --list)
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct ReviewArgs {
    /// Only the newest N followers
    #[arg(long, default_value_t = 0)]
    pub since: i64,
    /// Include followers you skipped earlier
    #[arg(long)]
    pub backlog: bool,
    #[arg(long)]
    pub theme: Option<String>,
    /// Disable fancy highlights and animations
    #[arg(long)]
    pub boring: bool,
}

#[derive(Args, Debug)]
pub struct PostsArgs {
    #[arg(long, default_value = "30s", value_parser = parse_refresh)]
    pub refresh: Duration,
    /// Disable fancy highlights and animations
    #[arg(long)]
    pub boring: bool,
    #[arg(long)]
    pub theme: Option<String>,
    /// Print instead of starting the TUI
    #[arg(long)]
    pub list: bool,
    #[arg(long)]
    pub json: bool,
    /// How many posts to print
    #[arg(short = 'n', long = "count", default_value_t = 20)]
    pub n: i64,
}

#[derive(Args, Debug, Default)]
pub struct TimelineArgs {
    /// Fetch posts from specific account(s) (handle or DID; repeatable)
    #[arg(long)]
    pub author: Vec<String>,
    /// Only items newer than this (e.g. 12h, 24h, 7d, or RFC 3339 timestamp)
    #[arg(long)]
    pub since: Option<String>,
    /// Max posts to print (default 50, or all matching items when --since is set)
    #[arg(short = 'n', long = "count")]
    pub n: Option<usize>,
    /// JSON Lines output
    #[arg(long)]
    pub json: bool,
    /// Exclude reposts
    #[arg(long)]
    pub no_reposts: bool,
    /// Exclude replies
    #[arg(long)]
    pub no_replies: bool,
    /// Only include posts that contain external links
    #[arg(long)]
    pub has_links: bool,
    /// Print only deduplicated external URLs from matching posts
    #[arg(long)]
    pub links: bool,
}

#[derive(Args, Debug)]
pub struct ListArgs {
    #[arg(long, default_value_t = 0)]
    pub since: i64,
    #[arg(long)]
    pub all: bool,
    #[arg(long)]
    pub backlog: bool,
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct LogArgs {
    /// Only events newer than this (48h, 7d)
    #[arg(long)]
    pub since: Option<String>,
    #[arg(long)]
    pub action: Option<String>,
    /// Handle (substring) or DID
    #[arg(long)]
    pub who: Option<String>,
    #[arg(long)]
    pub json: bool,
    #[arg(short = 'n', long = "count", default_value_t = 50)]
    pub n: i64,
}

#[derive(Args, Debug)]
pub struct ActArgs {
    /// Show what would happen without doing it
    #[arg(long)]
    pub dry_run: bool,
    /// Handles or DIDs (use - to read from stdin)
    #[arg(required = true)]
    pub ids: Vec<String>,
}

#[derive(Args, Debug)]
pub struct PostArgs {
    #[arg(long)]
    pub dry_run: bool,
    /// Post text (use - to read it from stdin)
    #[arg(required = true, allow_hyphen_values = true)]
    pub text: Vec<String>,
}

#[derive(Args, Debug)]
pub struct PostRefsArgs {
    #[arg(long)]
    pub dry_run: bool,
    #[arg(required = true)]
    pub posts: Vec<String>,
}

#[derive(Args, Debug)]
pub struct ConfigArgs {
    #[command(subcommand)]
    pub command: ConfigCmd,
}

#[derive(Subcommand, Debug)]
pub enum ConfigCmd {
    /// Save configuration defaults and (on Windows) store your app password securely
    Set(ConfigSetArgs),
    /// Show current configuration and whether a password is stored
    Show,
    /// Remove config.json and any stored app password
    Clear(ConfigClearArgs),
    /// Print the path to config.json
    Path,
}

#[derive(Args, Debug, Default)]
pub struct ConfigSetArgs {
    /// Default Bluesky handle
    #[arg(long)]
    pub handle: Option<String>,
    /// Default PDS URL (e.g. https://bsky.social)
    #[arg(long)]
    pub pds: Option<String>,
    /// Default colour theme
    #[arg(long)]
    pub theme: Option<String>,
    /// Default --boring setting (true/false)
    #[arg(long)]
    pub boring: Option<bool>,
    /// Default animation setting (true/false)
    #[arg(long)]
    pub motion: Option<bool>,
    /// Default state file path
    #[arg(long)]
    pub state: Option<String>,
    /// Default audit log path
    #[arg(long)]
    pub audit: Option<String>,
    /// Default browser opener command
    #[arg(long)]
    pub browser: Option<String>,
    /// Prompt interactively for the app password (hidden input)
    #[arg(long, conflicts_with = "password_stdin")]
    pub password: bool,
    /// Read the app password from stdin (useful for scripting)
    #[arg(long, conflicts_with = "password")]
    pub password_stdin: bool,
    /// Remove a saved key (handle, pds, theme, boring, motion, state, audit, browser, password)
    #[arg(long)]
    pub unset: Vec<String>,
}

impl ConfigSetArgs {
    fn has_any(&self) -> bool {
        self.handle.is_some()
            || self.pds.is_some()
            || self.theme.is_some()
            || self.boring.is_some()
            || self.motion.is_some()
            || self.state.is_some()
            || self.audit.is_some()
            || self.browser.is_some()
            || self.password
            || self.password_stdin
            || !self.unset.is_empty()
    }
}

#[derive(Args, Debug, Default)]
pub struct ConfigClearArgs {
    /// Only delete the stored app password, keeping config.json
    #[arg(long)]
    pub password_only: bool,
}

/// `0` turns refresh off; anything else needs a unit (`30s`, `1m`) and at least 10 seconds.
fn parse_refresh(s: &str) -> Result<Duration, String> {
    if s == "0" {
        return Ok(Duration::ZERO);
    }
    let d = humantime::parse_duration(s).map_err(|e| e.to_string())?;
    if !d.is_zero() && d < MIN_REFRESH {
        return Err("must be 0 (off) or at least 10s".into());
    }
    Ok(d)
}

/// How a command ends unsuccessfully.
#[derive(Debug)]
pub enum CliError {
    /// Bad invocation: exit 2 and a hint.
    Usage(String),
    /// Runtime failure: `error: ...` and exit 1.
    Failure(String),
    /// Printed verbatim to stderr, exit 1.
    Plain(String),
}

impl From<bsky::Error> for CliError {
    fn from(e: bsky::Error) -> Self {
        CliError::Failure(e.to_string())
    }
}

fn env(name: &str) -> String {
    std::env::var_os(name)
        .map(|v| v.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Whether the variable is set to 1, true or yes.
pub fn env_on(name: &str) -> bool {
    matches!(
        env(name).trim().to_lowercase().as_str(),
        "1" | "true" | "yes"
    )
}

fn is_env_off(val: &str) -> bool {
    matches!(
        val.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    )
}

/// Whether the variable is set to 0, false, no or off.
pub fn env_off(name: &str) -> bool {
    is_env_off(&env(name))
}

impl Cli {
    /// The command being run, for telemetry (never includes arguments or identifiers).
    pub fn command_name(&self) -> &'static str {
        match &self.command {
            None | Some(Cmd::Feed(_)) => "feed",
            Some(Cmd::Review(_)) => "review",
            Some(Cmd::Posts(_)) => "posts",
            Some(Cmd::Timeline(_)) => "timeline",
            Some(Cmd::List(_)) => "list",
            Some(Cmd::Log(_)) => "log",
            Some(Cmd::Themes) => "themes",
            Some(Cmd::Config(_)) => "config",
            #[cfg(feature = "mcp")]
            Some(Cmd::Mcp) => "mcp",
            Some(Cmd::Baseline) => "baseline",
            Some(Cmd::Show { .. }) => "show",
            Some(Cmd::Block(_)) => "block",
            Some(Cmd::Unblock(_)) => "unblock",
            Some(Cmd::Follow(_)) => "follow",
            Some(Cmd::Unfollow(_)) => "unfollow",
            Some(Cmd::Keep(_)) => "keep",
            Some(Cmd::Post(_)) => "post",
            Some(Cmd::DeletePost(_)) => "delete-post",
            Some(Cmd::Like(_)) => "like",
            Some(Cmd::Unlike(_)) => "unlike",
        }
    }
}

/// Entry point: returns the process exit status.
///
/// Telemetry (if `LOGFIRE_TOKEN` is set) is initialized before the `command` span so that
/// panics close the span first during stack unwind and flush via [`Telemetry`]'s bounded
/// `Drop` guard. On normal return, [`Telemetry::shutdown`] flushes explicitly because `main`
/// ends the process with `std::process::exit`, which skips destructors.
pub async fn real_main() -> i32 {
    let cli = Cli::parse();
    let name = cli.command_name();
    let telemetry = Telemetry::init_for_command(name);
    let span = tracing::info_span!(
        "command",
        logfire.msg = %format_args!("rsbsky {name}"),
        command = name,
        exit_code = tracing::field::Empty,
    );
    let code = {
        let mut stdout = std::io::stdout();
        run_reporting(cli, &mut stdout)
            .instrument(span.clone())
            .await
    };
    span.record("exit_code", code);
    drop(span);
    telemetry.shutdown();
    code
}

/// Runs the command and prints its failure, returning the exit status.
async fn run_reporting(cli: Cli, out: &mut dyn Write) -> i32 {
    match run(cli, out).await {
        Ok(()) => 0,
        Err(CliError::Plain(m)) => {
            eprintln!("{m}");
            1
        }
        Err(CliError::Failure(m)) => {
            eprintln!("error: {}", sanitize(&m));
            1
        }
        Err(CliError::Usage(m)) => {
            eprintln!(
                "error: {}\n\nFor more information, try '--help'.",
                sanitize(&m)
            );
            2
        }
    }
}

fn config_path() -> Result<PathBuf, String> {
    match env("BSKYBAN_CONFIG") {
        p if !p.is_empty() => Ok(PathBuf::from(p)),
        _ => store::default_config_path(),
    }
}

fn load_config() -> Result<Config, CliError> {
    let Ok(path) = config_path() else {
        return Ok(Config::default());
    };
    Config::load(&path).map_err(CliError::Failure)
}

/// Validates `--theme` and the fallback theme (`BSKYBAN_THEME` or `config.json`) before any
/// credential check. Printed lists ignore defaults (`posts --json` is headless; `feed --json`
/// alone is not).
fn check_theme(flag: Option<&str>, theme_default: &str, headless: bool) -> Result<(), CliError> {
    let r = if headless {
        match flag.filter(|f| !f.is_empty()) {
            Some(f) => theme::by_name(f).map(|_| ()),
            None => Ok(()),
        }
    } else {
        theme::resolve(flag, theme_default).map(|_| ())
    };
    r.map_err(|e| CliError::Usage(e.to_string()))
}

struct RawModeGuard;

impl RawModeGuard {
    fn enter() -> std::io::Result<Self> {
        crossterm::terminal::enable_raw_mode()?;
        Ok(Self)
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

fn prompt_line(label: &str) -> Result<String, CliError> {
    let mut stderr = std::io::stderr();
    write!(stderr, "{label}").map_err(|e| CliError::Failure(e.to_string()))?;
    stderr
        .flush()
        .map_err(|e| CliError::Failure(e.to_string()))?;
    let mut line = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut line)
        .map_err(|e| CliError::Failure(e.to_string()))?;
    Ok(line.trim_end_matches(&['\r', '\n'][..]).to_string())
}

fn prompt_password(label: &str) -> Result<String, CliError> {
    use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers, read};

    let mut stderr = std::io::stderr();
    write!(stderr, "{label}").map_err(|e| CliError::Failure(e.to_string()))?;
    stderr
        .flush()
        .map_err(|e| CliError::Failure(e.to_string()))?;

    let _guard = RawModeGuard::enter().map_err(|e| CliError::Failure(e.to_string()))?;
    let mut buf = String::new();
    loop {
        match read().map_err(|e| CliError::Failure(e.to_string()))? {
            Event::Key(k) if k.kind != KeyEventKind::Release => match k.code {
                KeyCode::Enter => break,
                KeyCode::Esc => {
                    drop(_guard);
                    let _ = writeln!(stderr);
                    return Err(CliError::Plain("cancelled".into()));
                }
                KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                    drop(_guard);
                    let _ = writeln!(stderr);
                    return Err(CliError::Plain("cancelled".into()));
                }
                KeyCode::Backspace => {
                    buf.pop();
                }
                KeyCode::Char(c)
                    if !k.modifiers.contains(KeyModifiers::CONTROL)
                        && !k.modifiers.contains(KeyModifiers::ALT) =>
                {
                    buf.push(c);
                }
                _ => {}
            },
            Event::Paste(s) => {
                for ch in s.chars() {
                    if ch != '\r' && ch != '\n' {
                        buf.push(ch);
                    }
                }
            }
            _ => {}
        }
    }
    drop(_guard);
    let _ = writeln!(stderr);
    Ok(buf)
}

fn read_password_from_stdin() -> Result<String, CliError> {
    let mut line = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut line)
        .map_err(|e| CliError::Failure(e.to_string()))?;
    Ok(line.trim().to_string())
}

fn config_pds(cfg: &Config) -> &str {
    cfg.pds
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(credentials::DEFAULT_PDS)
}

fn effective_pds(cfg: &Config) -> String {
    match env("BSKY_PDS") {
        p if !p.is_empty() => p,
        _ => config_pds(cfg).to_string(),
    }
}

#[cfg(feature = "mcp")]
fn resolve_state_path(cfg: &Config) -> Result<PathBuf, String> {
    match env("BSKYBAN_STATE") {
        p if !p.is_empty() => Ok(PathBuf::from(p)),
        _ => match cfg.state.as_deref().filter(|s| !s.is_empty()) {
            Some(p) => Ok(PathBuf::from(p)),
            None => store::default_state_path(),
        },
    }
}

#[cfg(feature = "mcp")]
fn resolve_audit_path(cfg: &Config) -> Result<PathBuf, String> {
    match env("BSKYBAN_AUDIT") {
        p if !p.is_empty() => Ok(PathBuf::from(p)),
        _ => match cfg.audit.as_deref().filter(|s| !s.is_empty()) {
            Some(p) => Ok(PathBuf::from(p)),
            None => store::default_audit_path(),
        },
    }
}

#[cfg(feature = "mcp")]
fn build_mcp_config(cfg: &Config) -> crate::mcp::McpConfig {
    let pds = effective_pds(cfg);
    let state_path = resolve_state_path(cfg);
    let audit_path = resolve_audit_path(cfg);
    let fallback_cfg = cfg.clone();
    let creds_pds = pds.clone();
    let credentials = std::sync::Arc::new(move || {
        let current_cfg = load_config().unwrap_or_else(|_| fallback_cfg.clone());
        let handle = match env("BSKY_HANDLE") {
            h if !h.is_empty() => h,
            _ => current_cfg.handle.clone().unwrap_or_default(),
        };
        if handle.is_empty() {
            return None;
        }
        let password = match env("BSKY_APP_PASSWORD") {
            p if !p.is_empty() => p,
            _ => credentials::get_password(&handle, &creds_pds)
                .ok()
                .flatten()
                .unwrap_or_default(),
        };
        if password.is_empty() {
            return None;
        }
        Some(bsky::Credentials {
            identifier: handle,
            password,
        })
    });
    crate::mcp::McpConfig::with_defaults(pds, state_path, audit_path, credentials)
}

fn restore_config(path: &std::path::Path, prev_cfg: &Config, existed_before: bool) {
    let _ = if existed_before {
        prev_cfg.save(path)
    } else {
        Config::remove(path).map(|_| ())
    };
}

fn run_config(args: &ConfigArgs, out: &mut dyn Write) -> Result<(), CliError> {
    match &args.command {
        ConfigCmd::Path => {
            let path = config_path().map_err(CliError::Failure)?;
            writeln!(out, "{}", path.display()).map_err(|e| CliError::Failure(e.to_string()))?;
            Ok(())
        }
        ConfigCmd::Show => {
            let path = config_path().map_err(CliError::Failure)?;
            let cfg = Config::load(&path).map_err(CliError::Failure)?;
            let cfg_pds = config_pds(&cfg);
            fn show(v: Option<&str>) -> &str {
                v.unwrap_or("(not set)")
            }
            let show_bool = |v: Option<bool>| match v {
                Some(true) => "true",
                Some(false) => "false",
                None => "(not set)",
            };
            let pw_status = match cfg.handle.as_deref() {
                Some(h) if !h.is_empty() => match credentials::get_password(h, cfg_pds) {
                    Ok(Some(_)) => format!("stored ({})", credentials::backend_name()),
                    Ok(None) => "not stored".into(),
                    Err(e) => format!("error ({})", sanitize(&e)),
                },
                _ => "not stored".into(),
            };
            let lines = [
                format!("config:   {}", path.display()),
                format!("secrets:  {}", credentials::backend_name()),
                format!("handle:   {}", show(cfg.handle.as_deref())),
                format!("password: {pw_status}"),
                format!("pds:      {}", show(cfg.pds.as_deref())),
                format!("theme:    {}", show(cfg.theme.as_deref())),
                format!("boring:   {}", show_bool(cfg.boring)),
                format!("motion:   {}", show_bool(cfg.motion)),
                format!("state:    {}", show(cfg.state.as_deref())),
                format!("audit:    {}", show(cfg.audit.as_deref())),
                format!("browser:  {}", show(cfg.browser.as_deref())),
            ];
            for line in lines {
                writeln!(out, "{line}").map_err(|e| CliError::Failure(e.to_string()))?;
            }
            Ok(())
        }
        ConfigCmd::Set(set) => {
            let path = config_path().map_err(CliError::Failure)?;
            let existed_before = path.exists();
            let prev_cfg = Config::load(&path).map_err(CliError::Failure)?;
            let prev_handle = prev_cfg.handle.clone();
            let prev_pds = config_pds(&prev_cfg).to_string();
            let mut cfg = prev_cfg.clone();

            if !set.has_any() {
                if !std::io::stdin().is_terminal() {
                    return Err(CliError::Usage(
                        "pass options to `rsbsky config set` or run interactively in a terminal"
                            .into(),
                    ));
                }
                let current_handle = cfg.handle.as_deref().unwrap_or("");
                let handle_prompt = if current_handle.is_empty() {
                    "Bluesky handle: ".to_string()
                } else {
                    format!("Bluesky handle [{current_handle}]: ")
                };
                let entered_handle = prompt_line(&handle_prompt)?;
                if !entered_handle.trim().is_empty() {
                    cfg.handle = Some(credentials::normalize_handle(&entered_handle));
                }
                if cfg.handle.as_deref().unwrap_or("").is_empty() {
                    return Err(CliError::Usage("handle must not be empty".into()));
                }
                let pending_pw = if credentials::is_supported() {
                    let pw = prompt_password("App password (leave blank to keep unchanged): ")?;
                    (!pw.is_empty()).then_some(pw)
                } else {
                    None
                };
                let current_pds = config_pds(&cfg);
                let entered_pds = prompt_line(&format!("PDS URL [{current_pds}]: "))?;
                if !entered_pds.trim().is_empty() {
                    let trimmed = entered_pds.trim();
                    credentials::normalize_pds_origin(trimmed).map_err(CliError::Usage)?;
                    cfg.pds = Some(trimmed.to_string());
                } else if let Some(existing_pds) = cfg.pds.as_deref() {
                    credentials::normalize_pds_origin(existing_pds).map_err(CliError::Usage)?;
                }
                let current_theme = cfg.theme.as_deref().unwrap_or("auto");
                let entered_theme = prompt_line(&format!("Theme [{current_theme}]: "))?;
                if !entered_theme.trim().is_empty() {
                    let t = entered_theme.trim();
                    let canonical =
                        theme::by_name(t).map_err(|e| CliError::Usage(e.to_string()))?;
                    cfg.theme = Some(canonical.to_string());
                }

                // Persist config.json before mutating Credential Manager, and roll back if the
                // credential write fails so config and stored secrets stay consistent.
                cfg.save(&path)
                    .map_err(|e| CliError::Failure(e.to_string()))?;
                if let Some(pw) = pending_pw {
                    if let Err(e) = credentials::set_password(
                        cfg.handle.as_deref().unwrap(),
                        config_pds(&cfg),
                        &pw,
                    ) {
                        restore_config(&path, &prev_cfg, existed_before);
                        return Err(CliError::Failure(e));
                    }
                    writeln!(out, "saved password in {}", credentials::backend_name())
                        .map_err(|e| CliError::Failure(e.to_string()))?;
                }
                writeln!(out, "saved {}", path.display())
                    .map_err(|e| CliError::Failure(e.to_string()))?;
                return Ok(());
            }

            let mut unset_password = false;
            for key in &set.unset {
                match key.trim().to_ascii_lowercase().as_str() {
                    "handle" => cfg.handle = None,
                    "pds" => cfg.pds = None,
                    "theme" => cfg.theme = None,
                    "boring" => cfg.boring = None,
                    "motion" => cfg.motion = None,
                    "state" => cfg.state = None,
                    "audit" => cfg.audit = None,
                    "browser" => cfg.browser = None,
                    "password" => unset_password = true,
                    other => {
                        return Err(CliError::Usage(format!(
                            "unknown config key {other:?} (expected handle, pds, theme, boring, motion, state, audit, browser, or password)"
                        )));
                    }
                }
            }

            if let Some(h) = &set.handle {
                let norm = credentials::normalize_handle(h);
                if norm.is_empty() {
                    return Err(CliError::Usage("handle must not be empty".into()));
                }
                cfg.handle = Some(norm);
            }
            if let Some(p) = &set.pds {
                let trimmed = p.trim();
                credentials::normalize_pds_origin(trimmed).map_err(CliError::Usage)?;
                cfg.pds = Some(trimmed.to_string());
            }
            if let Some(t) = &set.theme {
                let canonical =
                    theme::by_name(t.trim()).map_err(|e| CliError::Usage(e.to_string()))?;
                cfg.theme = Some(canonical.to_string());
            }
            if let Some(v) = set.boring {
                cfg.boring = Some(v);
            }
            if let Some(v) = set.motion {
                cfg.motion = Some(v);
            }
            if let Some(v) = &set.state {
                cfg.state = Some(v.clone());
            }
            if let Some(v) = &set.audit {
                cfg.audit = Some(v.clone());
            }
            if let Some(v) = &set.browser {
                cfg.browser = Some(v.clone());
            }

            let pending_pw = if set.password || set.password_stdin {
                let handle = cfg.handle.as_deref().unwrap_or("");
                if handle.is_empty() {
                    return Err(CliError::Usage(
                        "set --handle first (or pass --handle alongside --password)".into(),
                    ));
                }
                credentials::normalize_pds_origin(config_pds(&cfg)).map_err(CliError::Usage)?;
                let pw = if set.password {
                    if !std::io::stdin().is_terminal() {
                        return Err(CliError::Usage(
                            "--password requires a terminal (use --password-stdin when piping)"
                                .into(),
                        ));
                    }
                    prompt_password("App password: ")?
                } else {
                    read_password_from_stdin()?
                };
                if pw.is_empty() {
                    return Err(CliError::Usage("password must not be empty".into()));
                }
                Some(pw)
            } else {
                None
            };

            // Save config.json before modifying Credential Manager so validation or save errors
            // never leave behind a changed or orphaned credential.
            cfg.save(&path)
                .map_err(|e| CliError::Failure(e.to_string()))?;

            if unset_password {
                if let Some(h) = prev_handle.as_deref().or(cfg.handle.as_deref())
                    && let Err(e) = credentials::delete_password(h, &prev_pds)
                {
                    restore_config(&path, &prev_cfg, existed_before);
                    return Err(CliError::Failure(e));
                }
                writeln!(out, "removed stored password")
                    .map_err(|e| CliError::Failure(e.to_string()))?;
            }

            if let Some(pw) = pending_pw {
                if let Err(e) =
                    credentials::set_password(cfg.handle.as_deref().unwrap(), config_pds(&cfg), &pw)
                {
                    restore_config(&path, &prev_cfg, existed_before);
                    return Err(CliError::Failure(e));
                }
                writeln!(out, "saved password in {}", credentials::backend_name())
                    .map_err(|e| CliError::Failure(e.to_string()))?;
            }

            writeln!(out, "saved {}", path.display())
                .map_err(|e| CliError::Failure(e.to_string()))?;
            Ok(())
        }
        ConfigCmd::Clear(clear) => {
            let path = config_path().map_err(CliError::Failure)?;
            let cfg = Config::load(&path).unwrap_or_default();
            let cfg_pds = config_pds(&cfg);
            let removed_pw = match cfg.handle.as_deref() {
                Some(h) if !h.is_empty() => {
                    credentials::delete_password(h, cfg_pds).map_err(CliError::Failure)?
                }
                _ => false,
            };
            if clear.password_only {
                let msg = if removed_pw {
                    "removed stored password"
                } else {
                    "no stored password found"
                };
                writeln!(out, "{msg}").map_err(|e| CliError::Failure(e.to_string()))?;
                return Ok(());
            }
            let removed_cfg =
                Config::remove(&path).map_err(|e| CliError::Failure(e.to_string()))?;
            let msg = match (removed_cfg, removed_pw) {
                (true, true) => "removed config.json and stored password",
                (true, false) => "removed config.json",
                (false, true) => "removed stored password",
                (false, false) => "nothing to remove",
            };
            writeln!(out, "{msg}").map_err(|e| CliError::Failure(e.to_string()))?;
            Ok(())
        }
    }
}

pub async fn run(cli: Cli, out: &mut dyn Write) -> Result<(), CliError> {
    let default_feed;
    let cmd = match cli.command {
        Some(c) => c,
        None => {
            default_feed = cli.feed;
            Cmd::Feed(default_feed)
        }
    };

    // Commands that never log in.
    match &cmd {
        Cmd::Themes => {
            let ansi = std::io::stdout().is_terminal();
            return theme::print_themes(out, ansi).map_err(|e| CliError::Failure(e.to_string()));
        }
        Cmd::Config(a) => return run_config(a, out),
        Cmd::Log(a) => {
            let cfg = load_config()?;
            return commands::run_log(a, cfg.audit.as_deref(), out);
        }
        #[cfg(feature = "mcp")]
        Cmd::Mcp => {
            let cfg = load_config()?;
            let mcp_cfg = build_mcp_config(&cfg);
            return crate::mcp::run_stdio(mcp_cfg)
                .await
                .map_err(CliError::Failure);
        }
        _ => {}
    }

    let cfg = load_config()?;
    let env_theme = env("BSKYBAN_THEME");
    let theme_default = if !env_theme.is_empty() {
        env_theme.as_str()
    } else {
        cfg.theme.as_deref().unwrap_or("")
    };

    // TUI-style commands validate their options before credentials are looked at.
    let now = Utc::now();
    let mut timeline_cutoff = None;
    let mut timeline_authors = Vec::new();
    match &cmd {
        Cmd::Feed(a) => check_theme(a.theme.as_deref(), theme_default, a.list)?,
        Cmd::Posts(a) => check_theme(a.theme.as_deref(), theme_default, a.list || a.json)?,
        Cmd::Review(a) => check_theme(a.theme.as_deref(), theme_default, false)?,
        Cmd::Timeline(a) => {
            timeline_authors =
                commands::normalize_timeline_authors(&a.author).map_err(CliError::Usage)?;
            if let Some(s) = a.since.as_deref().filter(|s| !s.is_empty()) {
                timeline_cutoff =
                    Some(commands::parse_since_cutoff(s, now).map_err(CliError::Usage)?);
            }
        }
        Cmd::Post(a)
            if a.text.first().map(String::as_str) != Some("-")
                && a.text.join(" ").trim().is_empty() =>
        {
            return Err(CliError::Usage("post needs some text".into()));
        }
        _ => {}
    }

    let pds = effective_pds(&cfg);
    let handle = match env("BSKY_HANDLE") {
        h if !h.is_empty() => h,
        _ => cfg.handle.clone().unwrap_or_default(),
    };
    let password = match env("BSKY_APP_PASSWORD") {
        p if !p.is_empty() => p,
        _ if !handle.is_empty() => credentials::get_password(&handle, &pds)
            .map_err(CliError::Failure)?
            .unwrap_or_default(),
        _ => String::new(),
    };
    if handle.is_empty() || password.is_empty() {
        return Err(CliError::Plain(
            "BSKY_HANDLE and BSKY_APP_PASSWORD must be set".into(),
        ));
    }
    let state_path = match env("BSKYBAN_STATE") {
        p if !p.is_empty() => PathBuf::from(p),
        _ => match cfg.state.as_deref().filter(|s| !s.is_empty()) {
            Some(p) => PathBuf::from(p),
            None => store::default_state_path().map_err(CliError::Failure)?,
        },
    };
    let audit_path = match env("BSKYBAN_AUDIT") {
        p if !p.is_empty() => PathBuf::from(p),
        _ => match cfg.audit.as_deref().filter(|s| !s.is_empty()) {
            Some(p) => PathBuf::from(p),
            None => store::default_audit_path().map_err(CliError::Failure)?,
        },
    };
    let boring_default = if !env("BSKYBAN_BORING").is_empty() {
        env_on("BSKYBAN_BORING")
    } else {
        cfg.boring.unwrap_or(false)
    };
    let motion_enabled = if !env("BSKYBAN_MOTION").is_empty() {
        !env_off("BSKYBAN_MOTION")
    } else {
        cfg.motion.unwrap_or(true)
    };
    let state = State::load(state_path).map_err(|e| CliError::Failure(e.to_string()))?;
    let mut client = Client::new(&pds);
    client
        .login(&handle, &password)
        .await
        .map_err(|e| CliError::Failure(format!("login: {e}")))?;
    let app = App {
        client,
        state,
        audit: store::Audit::new(audit_path),
    };

    match &cmd {
        Cmd::Feed(a) if a.list => {
            let tw = terminal_width();
            feed_list(&app, a.pages as usize, a.backlog, a.json, out, tw).await?;
            Ok(())
        }
        Cmd::Feed(a) => {
            if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
                return Err(CliError::Failure(
                    "the feed view needs a terminal (use --list for plain output)".into(),
                ));
            }
            let name = theme::resolve(a.theme.as_deref(), theme_default)
                .map_err(|e| CliError::Usage(e.to_string()))?;
            let boring = a.boring || boring_default;
            let opts = tui::FeedOptions {
                theme: name,
                refresh: a.refresh,
                motion: motion_enabled && !boring,
                pages: a.pages as usize,
                backlog: a.backlog,
                browser: cfg.browser.clone(),
            };
            tui::run_feed(app, opts)
                .await
                .map_err(|e| CliError::Failure(e.to_string()))
        }
        Cmd::Posts(a) if a.list || a.json => {
            commands::posts_list(&app, a.n, a.json, out, terminal_width()).await?;
            Ok(())
        }
        Cmd::Timeline(a) => {
            let opts = commands::TimelineOpts {
                authors: timeline_authors,
                since: timeline_cutoff,
                max_items: a.n.or_else(|| timeline_cutoff.is_none().then_some(50)),
                json: a.json,
                no_reposts: a.no_reposts,
                no_replies: a.no_replies,
                has_links: a.has_links,
                links_only: a.links,
            };
            commands::timeline_list(&app, &opts, now, out, terminal_width()).await?;
            Ok(())
        }
        Cmd::Posts(a) => {
            if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
                return Err(CliError::Failure(
                    "the posts view needs a terminal (use --list for plain output)".into(),
                ));
            }
            let name = theme::resolve(a.theme.as_deref(), theme_default)
                .map_err(|e| CliError::Usage(e.to_string()))?;
            let boring = a.boring || boring_default;
            let opts = tui::PostsOptions {
                theme: name,
                refresh: a.refresh,
                motion: motion_enabled && !boring,
                browser: cfg.browser.clone(),
            };
            tui::run_posts(app, opts)
                .await
                .map_err(|e| CliError::Failure(e.to_string()))
        }
        Cmd::Review(a) => {
            if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
                return Err(CliError::Failure(
                    "the review view needs a terminal (use list for plain output)".into(),
                ));
            }
            let name = theme::resolve(a.theme.as_deref(), theme_default)
                .map_err(|e| CliError::Usage(e.to_string()))?;
            let boring = a.boring || boring_default;
            let opts = tui::ReviewOptions {
                theme: name,
                backlog: a.backlog,
                motion: motion_enabled && !boring,
                browser: cfg.browser.clone(),
            };
            tui::run_review(app, a.since, opts)
                .await
                .map_err(|e| CliError::Failure(e.to_string()))
        }
        headless => {
            let stdin = std::io::stdin();
            let mut lock = stdin.lock();
            let mut ctx = commands::Ctx {
                app,
                stdin: &mut lock,
                out,
                stdout_is_tty: std::io::stdout().is_terminal(),
            };
            match headless {
                Cmd::List(a) => ctx.cmd_list(a.since, a.all, a.backlog, a.json).await,
                Cmd::Baseline => ctx.cmd_baseline().await,
                Cmd::Show { who } => ctx.cmd_show(who).await,
                Cmd::Block(a) => ctx.cmd_act("block", &a.ids, a.dry_run).await,
                Cmd::Unblock(a) => ctx.cmd_act("unblock", &a.ids, a.dry_run).await,
                Cmd::Follow(a) => ctx.cmd_act("follow", &a.ids, a.dry_run).await,
                Cmd::Unfollow(a) => ctx.cmd_act("unfollow", &a.ids, a.dry_run).await,
                Cmd::Keep(a) => ctx.cmd_act("keep", &a.ids, a.dry_run).await,
                Cmd::Post(a) => ctx.cmd_post(&a.text, a.dry_run).await,
                Cmd::DeletePost(a) => ctx.cmd_delete_post(&a.posts, a.dry_run).await,
                Cmd::Like(a) => ctx.cmd_like("like", &a.posts, a.dry_run).await,
                Cmd::Unlike(a) => ctx.cmd_like("unlike", &a.posts, a.dry_run).await,
                _ => unreachable!("handled above"),
            }
        }
    }
}

/// Width of stdout if it is a terminal, else `None` (piped: never truncate).
fn terminal_width() -> Option<usize> {
    if !std::io::stdout().is_terminal() {
        return None;
    }
    crossterm::terminal::size()
        .ok()
        .map(|(w, _)| w as usize)
        .filter(|w| *w > 0)
}

#[derive(Serialize)]
struct JsonLine<'a> {
    did: &'a str,
    #[serde(rename = "displayName")]
    display_name: &'a str,
    handle: &'a str,
    #[serde(rename = "repostedBy")]
    reposted_by: &'a [String],
    text: &'a str,
}

/// Prints the repost authors the Reposts tab would offer (`feed --list`).
pub async fn feed_list(
    app: &App,
    pages: usize,
    backlog: bool,
    as_json: bool,
    out: &mut dyn Write,
    term_width: Option<usize>,
) -> Result<(), bsky::Error> {
    let (list, rc) = app.feed_candidates(pages, backlog).await?;
    for p in list {
        let r = &rc[&p.did];
        if as_json {
            let line = JsonLine {
                did: &p.did,
                display_name: &p.display_name,
                handle: &p.handle,
                reposted_by: &r.by,
                text: &r.post.text,
            };
            if let Ok(s) = serde_json::to_string(&line) {
                let _ = writeln!(out, "{}", store::audit::go_json(s));
            }
            continue;
        }
        let mut line = format!(
            "{:<32} via {:<40} {}",
            p.handle,
            format!("@{}", r.by.join(", @")),
            format_post(&r.post, Utc::now())
        );
        if let Some(tw) = term_width {
            line = truncate_width(&line, tw.saturating_sub(1)); // fit exactly; piped output is never cut
        }
        let _ = writeln!(out, "{line}");
    }
    Ok(())
}

/// Renders a post as a single line: `<age> [tag] text`.
pub fn format_post(p: &Post, now: DateTime<Utc>) -> String {
    let tag = if p.repost {
        "[repost] "
    } else if p.reply {
        "[reply] "
    } else {
        ""
    };
    let age = DateTime::parse_from_rfc3339(&p.created_at)
        .map(|t| human_age(now.signed_duration_since(t)))
        .unwrap_or_else(|_| "?".into());
    let mut text = collapse_ws(&sanitize(&p.text));
    if !p.attach.is_empty() {
        text = format!("{text} {}", sanitize(&p.attach.join(" ")))
            .trim()
            .to_string();
    }
    if let Some(c) = &p.link {
        // full URL here: CLI output is copied and piped
        let card = if !c.title.is_empty() && !p.text.contains(&c.uri) {
            format!("↗ {} {}", c.title, c.uri)
        } else if !c.title.is_empty() {
            format!("↗ {}", c.title)
        } else {
            format!("↗ {}", c.uri)
        };
        text = format!("{text} {}", sanitize(&card)).trim().to_string();
    }
    if text.is_empty() {
        text = "(no text)".into();
    }
    format!("{age:<5} {tag}{text}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bsky::LinkCard;
    use clap::CommandFactory;

    #[test]
    fn clap_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn refresh_bounds() {
        assert_eq!(parse_refresh("0").unwrap(), Duration::ZERO);
        assert_eq!(parse_refresh("0s").unwrap(), Duration::ZERO);
        assert_eq!(parse_refresh("10s").unwrap(), Duration::from_secs(10));
        assert_eq!(parse_refresh("1m30s").unwrap(), Duration::from_secs(90));
        assert!(parse_refresh("9s").is_err());
        assert!(parse_refresh("5").is_err());
        assert!(parse_refresh("fast").is_err());
    }

    #[test]
    fn default_command_is_feed() {
        let c = Cli::try_parse_from(["rsbsky", "--list", "--json", "--pages", "2"]).unwrap();
        assert!(c.command.is_none());
        assert!(c.feed.list && c.feed.json && c.feed.pages == 2);
        assert_eq!(c.feed.refresh, Duration::from_secs(30));
        assert!(Cli::try_parse_from(["rsbsky", "feed", "--refresh", "3s"]).is_err());
        assert!(Cli::try_parse_from(["rsbsky", "bogus"]).is_err());
    }

    #[test]
    fn post_lines() {
        let now = Utc::now();
        let mut p = Post {
            text: " hello\n\x1b[31mworld ".into(),
            created_at: (now - chrono::Duration::minutes(7)).to_rfc3339(),
            reply: true,
            attach: vec!["▣ cat".into()],
            link: Some(LinkCard {
                uri: "https://e.com".into(),
                title: "Title".into(),
            }),
            ..Default::default()
        };
        assert_eq!(
            format_post(&p, now),
            "7m    [reply] hello world ▣ cat ↗ Title https://e.com"
        );
        p = Post::default();
        assert_eq!(format_post(&p, now), "?     (no text)");
    }

    #[test]
    fn json_escapes_like_go() {
        assert_eq!(
            store::audit::go_json("[\"<&>\"]".into()),
            "[\"\\u003c\\u0026\\u003e\"]"
        );
    }

    #[test]
    fn review_cli_flags() {
        let c = Cli::try_parse_from(["rsbsky", "review"]).unwrap();
        let Some(Cmd::Review(a)) = c.command else {
            panic!("expected review command");
        };
        assert_eq!(a.since, 0);
        assert!(!a.backlog);
        assert!(a.theme.is_none());

        let c = Cli::try_parse_from([
            "rsbsky",
            "review",
            "--since",
            "25",
            "--backlog",
            "--theme",
            "dracula",
        ])
        .unwrap();
        let Some(Cmd::Review(a)) = c.command else {
            panic!("expected review command");
        };
        assert_eq!(a.since, 25);
        assert!(a.backlog);
        assert_eq!(a.theme.as_deref(), Some("dracula"));

        assert!(Cli::try_parse_from(["rsbsky", "review", "--pages", "2"]).is_err());
        assert!(Cli::try_parse_from(["rsbsky", "review", "--since", "nope"]).is_err());
    }

    #[test]
    fn feed_pages_and_backlog_flags() {
        let c = Cli::try_parse_from(["rsbsky", "feed"]).unwrap();
        let Some(Cmd::Feed(a)) = c.command else {
            panic!("expected feed command");
        };
        assert_eq!(a.pages, 3);
        assert!(!a.backlog);

        let c = Cli::try_parse_from(["rsbsky", "feed", "--pages", "5", "--backlog"]).unwrap();
        let Some(Cmd::Feed(a)) = c.command else {
            panic!("expected feed command");
        };
        assert_eq!(a.pages, 5);
        assert!(a.backlog);
    }

    #[test]
    fn phase6_cli_flags() {
        let c = Cli::try_parse_from(["rsbsky", "posts", "--list", "--json", "-n", "12"]).unwrap();
        let Some(Cmd::Posts(a)) = c.command else {
            panic!("expected posts command");
        };
        assert!(a.list && a.json && a.n == 12);

        let c = Cli::try_parse_from(["rsbsky", "post", "--dry-run", "hello", "world"]).unwrap();
        let Some(Cmd::Post(a)) = c.command else {
            panic!("expected post command");
        };
        assert!(a.dry_run && a.text == ["hello", "world"]);

        let c = Cli::try_parse_from(["rsbsky", "post", "-"]).unwrap();
        let Some(Cmd::Post(a)) = c.command else {
            panic!("expected post command");
        };
        assert!(!a.dry_run && a.text == ["-"]);

        let c = Cli::try_parse_from(["rsbsky", "delete-post", "--dry-run", "rk1", "rk2"]).unwrap();
        let Some(Cmd::DeletePost(a)) = c.command else {
            panic!("expected delete-post command");
        };
        assert!(a.dry_run && a.posts == ["rk1", "rk2"]);

        let c = Cli::try_parse_from(["rsbsky", "like", "at://did:x/app.bsky.feed.post/1"]).unwrap();
        assert!(matches!(c.command, Some(Cmd::Like(a)) if !a.dry_run && a.posts.len() == 1));
        let c = Cli::try_parse_from([
            "rsbsky",
            "unlike",
            "--dry-run",
            "at://did:x/app.bsky.feed.post/1",
        ])
        .unwrap();
        assert!(matches!(c.command, Some(Cmd::Unlike(a)) if a.dry_run && a.posts.len() == 1));
    }

    #[test]
    fn env_off_parsing() {
        assert!(!is_env_off(""));
        assert!(!is_env_off("1"));
        assert!(!is_env_off("true"));
        assert!(is_env_off("0"));
        assert!(is_env_off("false"));
        assert!(is_env_off("no"));
        assert!(is_env_off("off"));
        assert!(is_env_off(" OFF "));
    }

    #[test]
    fn config_cli_flags() {
        assert!(matches!(
            Cli::try_parse_from(["rsbsky", "config", "path"])
                .unwrap()
                .command,
            Some(Cmd::Config(ConfigArgs {
                command: ConfigCmd::Path
            }))
        ));
        assert!(matches!(
            Cli::try_parse_from(["rsbsky", "config", "show"])
                .unwrap()
                .command,
            Some(Cmd::Config(ConfigArgs {
                command: ConfigCmd::Show
            }))
        ));
        let c = Cli::try_parse_from([
            "rsbsky",
            "config",
            "set",
            "--handle",
            "me.test",
            "--pds",
            "https://pds.example",
            "--theme",
            "dracula",
            "--boring",
            "true",
            "--motion",
            "false",
            "--password-stdin",
            "--unset",
            "browser",
        ])
        .unwrap();
        let Some(Cmd::Config(ConfigArgs {
            command: ConfigCmd::Set(set),
        })) = c.command
        else {
            panic!("expected config set");
        };
        assert_eq!(set.handle.as_deref(), Some("me.test"));
        assert_eq!(set.pds.as_deref(), Some("https://pds.example"));
        assert_eq!(set.theme.as_deref(), Some("dracula"));
        assert_eq!(set.boring, Some(true));
        assert_eq!(set.motion, Some(false));
        assert!(set.password_stdin && !set.password);
        assert_eq!(set.unset, ["browser"]);

        assert!(
            Cli::try_parse_from(["rsbsky", "config", "set", "--password", "--password-stdin"])
                .is_err()
        );
        assert!(matches!(
            Cli::try_parse_from(["rsbsky", "config", "clear", "--password-only"])
                .unwrap()
                .command,
            Some(Cmd::Config(ConfigArgs {
                command: ConfigCmd::Clear(ConfigClearArgs {
                    password_only: true
                })
            }))
        ));
    }

    #[test]
    fn timeline_cli_flags() {
        let c = Cli::try_parse_from(["rsbsky", "timeline"]).unwrap();
        assert_eq!(c.command_name(), "timeline");
        let Some(Cmd::Timeline(a)) = c.command else {
            panic!("expected timeline command");
        };
        assert!(a.author.is_empty());
        assert!(a.since.is_none());
        assert!(a.n.is_none());
        assert!(!a.json && !a.no_reposts && !a.no_replies && !a.has_links && !a.links);

        let c = Cli::try_parse_from([
            "rsbsky",
            "timeline",
            "--author",
            "@alice.test",
            "--author",
            "did:plc:bob",
            "--since",
            "24h",
            "-n",
            "15",
            "--json",
            "--no-reposts",
            "--no-replies",
            "--has-links",
            "--links",
        ])
        .unwrap();
        let Some(Cmd::Timeline(a)) = c.command else {
            panic!("expected timeline command");
        };
        assert_eq!(a.author, ["@alice.test", "did:plc:bob"]);
        assert_eq!(a.since.as_deref(), Some("24h"));
        assert_eq!(a.n, Some(15));
        assert!(a.json && a.no_reposts && a.no_replies && a.has_links && a.links);

        let c = Cli::try_parse_from(["rsbsky", "timeline", "--count", "0"]).unwrap();
        let Some(Cmd::Timeline(a)) = c.command else {
            panic!("expected timeline command");
        };
        assert_eq!(a.n, Some(0));

        assert!(Cli::try_parse_from(["rsbsky", "timeline", "--pages", "2"]).is_err());
        assert!(Cli::try_parse_from(["rsbsky", "timeline", "--count", "-1"]).is_err());
    }

    #[test]
    fn boring_flag_replaces_fancy() {
        assert!(matches!(
            Cli::try_parse_from(["rsbsky", "feed", "--boring"])
                .unwrap()
                .command,
            Some(Cmd::Feed(a)) if a.boring
        ));
        assert!(
            Cli::try_parse_from(["rsbsky", "--boring"])
                .unwrap()
                .feed
                .boring
        );
        assert!(matches!(
            Cli::try_parse_from(["rsbsky", "posts", "--boring"])
                .unwrap()
                .command,
            Some(Cmd::Posts(a)) if a.boring
        ));
        assert!(matches!(
            Cli::try_parse_from(["rsbsky", "review", "--boring"])
                .unwrap()
                .command,
            Some(Cmd::Review(a)) if a.boring
        ));
        assert!(Cli::try_parse_from(["rsbsky", "feed", "--fancy"]).is_err());
        assert!(Cli::try_parse_from(["rsbsky", "posts", "--fancy"]).is_err());
        assert!(Cli::try_parse_from(["rsbsky", "config", "set", "--fancy", "true"]).is_err());
    }

    #[cfg(feature = "mcp")]
    #[test]
    fn mcp_cli_subcommand_parses() {
        let c = Cli::try_parse_from(["rsbsky", "mcp"]).unwrap();
        assert!(matches!(c.command, Some(Cmd::Mcp)));
        assert_eq!(c.command_name(), "mcp");
        assert!(Cli::try_parse_from(["rsbsky", "mcp", "--allow-writes"]).is_err());
    }
}
