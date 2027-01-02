# Implementation Plan: stdio MCP Server (`rmcp`) for `rsbsky`

## Goal Description

Add a **stdio Model Context Protocol (MCP) server** to `rsbsky` using the official Rust SDK [`rmcp`](https://crates.io/crates/rmcp), exposed as a `rsbsky mcp` subcommand. This lets MCP clients (Claude Code, Claude Desktop, OpenCode, etc.) inspect Bluesky timelines, followers, profiles, own posts, and the local audit log, and—when explicitly enabled—execute moderation and posting actions through the same `app` / `store` / `bsky` layers and append-only `audit.jsonl` trail used by the CLI and TUI.

This document is structured so another agent can review it for architecture, safety, and scope before breaking it into GitHub issues following [AGENTS.md](../AGENTS.md).

---

## User Review Required

> [!IMPORTANT]
> **Feature flag & dependency policy (Decided: Option A)**
> `mcp` will be a Cargo feature **enabled by default** (`default = ["logfire", "mcp"]`), mirroring `logfire`, so `rsbsky mcp` works out of the box and `--no-default-features` remains lean.
>
> Per `AGENTS.md`, dependency additions should be isolated cleanly and keep `Cargo.lock` synced (`cargo metadata --locked --format-version 1`). Verify the exact `rmcp` version, MSRV (`>= 1.91`), and `cargo audit` status during Issue A before merging.

> [!WARNING]
> **Mutation safety for LLM-driven clients (Decided: read-only by default)**
> Bluesky actions (`block`, `unblock`, `follow`, `unfollow`, `post`, `delete_post`, `like`, `unlike`) are externally visible writes:
> - `rsbsky mcp` runs **read-only by default** — write tools are omitted unless `--allow-writes` (or `BSKYBAN_MCP_ALLOW_WRITES=1`) is explicitly passed.
> - Write tools support `dry_run: bool` (default to confirm in Open Questions below).
> - Never expose credentials, bearer JWTs, or raw un-sanitized API error bodies in tool responses or telemetry spans.

> [!NOTE]
> **Layering rule from [ARCHITECTURE.md](../ARCHITECTURE.md)**
> Current layering:
> ```text
> main -> cli -> tui, commands -> app -> store, bsky -> termtext
> ```
> With MCP added:
> ```text
> main -> cli -> tui, commands, mcp -> app -> store, bsky -> termtext
> ```
> `src/mcp/` must depend only downward. Only `src/bsky/` makes HTTP requests to the PDS, and `audit.jsonl` remains strictly append-only with `source: "mcp"`.

---

## Decided & Open Questions

**Decided:**
- **Feature default:** `mcp` enabled by default (`default = ["logfire", "mcp"]`, Option A).
- **Read-only by default:** `rsbsky mcp` exposes only read-only tools unless `--allow-writes` is passed.

**Still open (before creating issues):**
1. **Startup login behavior:**
   - **Eager login (recommended for MVP):** `rsbsky mcp` resolves credentials and calls `Client::login` before serving, matching every other authenticated subcommand (fail fast if credentials are bad).
   - **Lazy login:** Start stdio immediately so `initialize` / `tools/list` / `audit_log` work without credentials, logging in on the first PDS tool call.
2. **Dry-run default on write tools (when `--allow-writes` is set):** Should write tools default to `dry_run: false` (explicit LLM call = execute) or `dry_run: true` (must pass `dry_run: false` to mutate)?
3. **Binary shape:** Subcommand `rsbsky mcp` inside the existing binary (recommended — shares config, keyring, `build.rs` version, telemetry, and single install artifact), rather than a separate `rsbsky-mcp` binary.

---

## Architecture Overview

```mermaid
graph TD
    Client["MCP Client (Claude Code, etc.)"] <-->|"JSON-RPC 2.0 over stdin/stdout"| Transport["rmcp::transport::stdio"]
    Transport <--> Server["src/mcp/server.rs\nRsbskyMcp (ToolRouter)"]
    Server --> ReadTools["Read-only tools\nlist_followers, list_repost_candidates,\nget_profile, get_timeline,\nlist_own_posts, read_audit_log"]
    Server --> WriteTools["Write tools (only with --allow-writes)\nset_decision, post, delete_post,\nlike, unlike, baseline"]
    ReadTools --> App["Shared state\nArc&lt;Client&gt; + Arc&lt;Mutex&lt;State&gt;&gt; + Audit"]
    WriteTools --> App
    App --> PDS[("Bluesky PDS (XRPC)")]
    App --> StateFile[("state.json (locked atomic writes)")]
    App --> AuditFile[("audit.jsonl (append-only, source='mcp')")]
    Server -.->|"tracing / errors only"| Stderr["stderr (never stdout)"]
```

### Critical Stdio Constraints

- **Stdout belongs exclusively to JSON-RPC.** Any accidental `println!`, `eprintln!` mix-up, or console tracing output corrupts the MCP stream.
- Existing `Telemetry::init()` already disables the Logfire console exporter; verify `rsbsky mcp` never invokes `termtext` OSC 8 links, ratatui, or `crossterm` raw mode.
- **No stdin prompts.** Unlike `config set`, `rsbsky mcp` must never prompt for passwords or read user IDs from stdin (`-`).
- **Concurrency safety.** MCP clients can issue parallel tool calls.
  - `bsky::Client` wraps `reqwest::Client` (already `Clone + Send + Sync`) and immutable post-login fields (`base`, `jwt`, `did`, `handle`). Put it behind `Arc<Client>`.
  - `store::State` is mutated on disk under `<state_path>.lock` with reload-before-mutate and atomic rename. Wrap in `Arc<tokio::sync::Mutex<State>>` (or `std::sync::Mutex`) so concurrent calls serialize cleanly in-process as well as cross-process.
  - `store::Audit` is append-only (`O_APPEND`); serialize writes or keep it in the shared server struct.

---

## Proposed Tool Surface (MVP)

Each tool maps directly onto existing `bsky::Client`, `app`, `store`, and `commands` logic. Input structs derive `serde::Deserialize` + `schemars::JsonSchema`. Outputs return structured JSON (`CallToolResult` with JSON content or `Json<T>`) so LLM clients can parse fields reliably without scraping terminal formatting.

### Read-Only Tools (`read_only_hint = true`)

| Tool | Underlying call | Key parameters | Notes |
|---|---|---|---|
| `list_followers` | `App::followers` + `Client::get_profiles` | `since?: i64`, `all?: bool`, `backlog?: bool` | Mirrors `rsbsky list --json` shape plus decision status |
| `list_repost_candidates` | `App::feed_candidates` | `pages?: u32` (default 3), `backlog?: bool` | Mirrors `rsbsky feed --list --json` |
| `get_timeline` | `Client::get_timeline` | `limit?: u32` (capped), `cursor?: String` | Returns posts + `next_cursor` |
| `get_profile` | `Client::get_profile` + optional `get_recent_posts` | `actor: String`, `recent_posts?: u32` (default 5) | Mirrors `rsbsky show` |
| `list_own_posts` | `Client::get_own_posts` | `limit?: u32` (default 20), `cursor?: String` | Mirrors `rsbsky posts --json` |
| `read_audit_log` | `store::read_audit` | `since?: String`, `action?: String`, `who?: String`, `limit?: usize` | Local-only; reuses `commands` filtering helpers |

### Write / Decision Tools (`destructive_hint` / enabled only with `--allow-writes`)

| Tool | Underlying call | Key parameters | Audit `source` |
|---|---|---|---|
| `decide_account` | `Client::get_profile` + `create_for`/`delete_for` + `State::set`/`delete` | `action: block\|unblock\|follow\|unfollow\|keep`, `actor: String`, `dry_run?: bool` | `"mcp"` |
| `baseline_followers` | `App::followers` + `State::put_missing` | `dry_run?: bool` | `"mcp"` |
| `create_post` | `validate_post_text` + `Client::post_with` | `text: String`, `dry_run?: bool` (reply/quote optional follow-up) | `"mcp"` |
| `delete_post` | `resolve_post` (own-post check) + `Client::delete_post` | `post: String`, `dry_run?: bool` | `"mcp"` |
| `like_post` / `unlike_post` | `Client::get_post` + `Client::like` / `unlike` | `post: String`, `dry_run?: bool` | `"mcp"` |

> [!TIP]
> **Avoid duplicating decision logic**
> As noted in [ARCHITECTURE.md](../ARCHITECTURE.md), `commands::Ctx::act` and `tui::actions` already duplicate decision handling. Rather than creating a third copy in `src/mcp/`, extract minimal shared helpers (e.g., `resolve_post_uri`, `parse_since`, `filter_audit`) into `src/app.rs` or `src/commands.rs` so CLI and MCP stay behaviorally identical.

---

## Proposed Changes (Ordered by Dependency)

### Component 1: Cargo Dependencies & Feature Flag

#### [MODIFY] [Cargo.toml](../Cargo.toml)
- Add optional dependencies `rmcp` (with features `["server", "macros", "transport-io"]`) and `schemars`.
- Confirm `tokio` features include `io-std` (required by `rmcp::transport::stdio`).
  ```toml
  tokio = { version = "1.55.1", features = ["rt-multi-thread", "macros", "time", "signal", "sync", "io-std"] }
  ```
- Define `[features]`:
  ```toml
  default = ["logfire", "mcp"]
  logfire = ["dep:logfire"]
  mcp = ["dep:rmcp", "dep:schemars"]
  ```
- Run `cargo metadata --locked --format-version 1` and `cargo audit` to verify compatibility with Rust 1.91 / edition 2024 and zero RustSec advisories.

#### [MODIFY] [Cargo.lock](../Cargo.lock)
- Updated strictly for the new `rmcp` / `schemars` / `io-std` dependencies.

---

### Component 2: Shared Helpers & Thread-Safety Prep

#### [MODIFY] [src/app.rs](../src/app.rs)
- Add small, pure helpers usable by both `commands` and `mcp` (without changing any CLI output or compat behavior):
  - Post reference resolution helper (currently private `resolve_post` / `post_uri` in `src/commands.rs`) or keep in `commands` and call downward from `mcp` if preferred.
  - Note: if `mcp` calls `commands` helpers, update the layering diagram accordingly; putting shared non-UI logic in `app` keeps `tui`, `commands`, and `mcp` as pure siblings.

#### [MODIFY] [src/store/audit.rs](../src/store/audit.rs)
- Update doc comment on `AuditEvent::source` to include `mcp`.

#### [MODIFY] [src/bsky/client.rs](../src/bsky/client.rs)
- Add `#[derive(Clone)]` if needed, or share via `Arc<Client>` (no field changes required).

---

### Component 3: MCP Module

#### [NEW] `src/mcp/mod.rs`
- Module entrypoint: `pub struct McpOptions { pub allow_writes: bool }` and `pub async fn run_stdio(app: App, opts: McpOptions) -> Result<(), String>`.
- Builds `RsbskyMcp`, calls `.serve(rmcp::transport::stdio()).await`, waits for shutdown (`waiting().await`), maps errors cleanly to strings without writing to `stdout`.

#### [NEW] `src/mcp/server.rs`
- Defines `RsbskyMcp` holding:
  - `client: Arc<Client>`
  - `state: Arc<tokio::sync::Mutex<State>>`
  - `audit: Audit`
  - `allow_writes: bool` (defaults to `false`)
  - `tool_router: ToolRouter<Self>`
- Implements `#[tool_router]` with the read-only and (optionally gated) write tools.
- Implements `#[tool_handler] impl ServerHandler for RsbskyMcp` providing `get_info()` with `server_info.name = "rsbsky"`, `version = env!("RSBSKY_VERSION")`, and concise server instructions.
- Records a `tracing` span (`mcp.tool`) per tool call containing only `tool` name, `allow_writes`, `outcome`, and `duration` — **never** handles, DIDs, post text, tokens, or error messages (matching [src/telemetry.rs](../src/telemetry.rs) privacy rules).

#### [NEW] `src/mcp/types.rs`
- `#[derive(Deserialize, JsonSchema)]` parameter structs with field doc comments (which become JSON Schema descriptions for the LLM).
- `#[derive(Serialize)]` structured output DTOs reusing sanitized text and existing `store::Entry` / `bsky::Profile` / `bsky::Post` fields.

#### [MODIFY] [src/lib.rs](../src/lib.rs)
- Expose `#[cfg(feature = "mcp")] pub mod mcp;`.

---

### Component 4: CLI Wiring

#### [MODIFY] [src/cli.rs](../src/cli.rs)
- Add `#[cfg(feature = "mcp")] Mcp(McpArgs)` to `Cmd` and `command_name() -> "mcp"`.
- Add `McpArgs`:
  ```rust
  #[derive(Args, Debug, Default)]
  pub struct McpArgs {
      /// Enable write/moderation/posting tools (server is read-only by default)
      #[arg(long)]
      pub allow_writes: bool,
  }
  ```
- In `run()`, reuse existing config, credential, `BSKYBAN_STATE`, `BSKYBAN_AUDIT`, `State::load`, and `Client::login` resolution (no stdin/TTY check — stdio MCP runs without a TTY).
- Dispatch `Cmd::Mcp(a)` to `mcp::run_stdio(app, McpOptions { allow_writes: a.allow_writes }).await`.
- Ensure existing CLI commands, help compatibility for non-MCP commands, and `scripts/compat.py` golden tests remain unaffected.

---

### Component 5: Tests & Docs

#### [NEW] `tests/mcp_stdio.rs`
- Hermetic end-to-end tests using `wiremock` as a fake PDS and spawning the compiled `rsbsky mcp` binary with piped `stdin`/`stdout`/`stderr` (or driving `RsbskyMcp` over `tokio::io::duplex`):
  - `initialize` handshake returns `serverInfo.name == "rsbsky"`.
  - `tools/list` returns only read-only tools by default, and includes write tools only when `--allow-writes` is passed.
  - `list_followers`, `get_profile`, `get_timeline`, `list_repost_candidates`, `read_audit_log` return valid JSON with sanitized text.
  - Write tool calls respect `dry_run: true` (zero mutating PDS requests, audit event written with `source: "mcp"`, `dryRun: true`).
  - Write tool calls with `dry_run: false` execute PDS request, update `state.json`, and append to `audit.jsonl` with `source: "mcp"`.
  - `stdout` contains strictly valid newline-delimited JSON-RPC frames (no stray text or ANSI escapes).
  - Clean exit when `stdin` closes (EOF).

#### [MODIFY] [ARCHITECTURE.md](../ARCHITECTURE.md), [README.md](../README.md), [docs/compat.md](compat.md)
- Update module layering diagram and module table.
- Document `rsbsky mcp`, `--allow-writes`, and sample MCP client config snippet (`claude mcp add` / JSON config).
- Note `mcp` as a Rust-only extension in `docs/compat.md`.

---

## Suggested Issue Breakdown

Once reviewed, this plan splits cleanly into 4–5 small PRs (one issue = one branch per `AGENTS.md`):

1. **Issue A — Add `rmcp` & `schemars` deps + `mcp` feature flag**
   - Minimal `Cargo.toml` / `Cargo.lock` change (+ `tokio` `io-std`).
   - Verified with `cargo audit`, `--no-default-features`, and default CI checks.
2. **Issue B — Extract shared non-UI helpers for `commands` and `mcp`**
   - Move `resolve_post` / `post_uri`, `parse_since`, and audit filtering helpers to shared location with zero behavior change to CLI compat tests.
3. **Issue C — Implement read-only `rsbsky mcp` stdio server**
   - `src/mcp/{mod,server,types}.rs`, `Cmd::Mcp` wiring, `mcp.tool` telemetry spans (privacy-safe), stdio JSON-RPC integration tests.
4. **Issue D — Add write/moderation MCP tools behind `--allow-writes` with `dry_run` + audit (`source: "mcp"`)**
   - `decide_account`, `baseline_followers`, `create_post`, `delete_post`, `like_post`, `unlike_post`.
   - `wiremock` tests verifying request order, `state.json` locking, `audit.jsonl` events, and that write tools are omitted/rejected without `--allow-writes`.
5. **Issue E — Documentation & client setup guide**
   - `README.md`, `ARCHITECTURE.md`, `docs/compat.md`, example MCP host configuration.

*(Optional follow-up issues after MVP: reply/quote support in `create_post`, MCP `resources` for `rsbsky://audit` / `rsbsky://state`, or pagination/rate-limit helpers.)*

---

## Verification Plan

### Automated Tests
Mirror CI (`.github/workflows/ci.yml`) locally for each PR:

```bash
cargo metadata --locked --format-version 1 > /dev/null
cargo fmt --check
cargo build --locked --all-targets
cargo clippy --locked --all-targets -- -D warnings
cargo clippy --locked --all-targets --no-default-features -- -D warnings
cargo test --locked
cargo audit
```

Plus targeted MCP checks:
```bash
cargo test --locked --test mcp_stdio
```

And existing telemetry privacy check (ensures new `mcp.tool` spans never leak handles, DIDs, tokens, or post text):
```bash
make telemetry-check
```

### Manual Verification
1. Configure `rsbsky mcp` (read-only by default) in an MCP client (e.g. Claude Code or MCP Inspector) with a test account or fake PDS.
2. Confirm `initialize` and `tools/list` succeed cleanly with zero stdout corruption, and that no write tools are listed by default.
3. Exercise read tools (`get_profile`, `get_timeline`, `list_followers`, `read_audit_log`).
4. Re-run with `rsbsky mcp --allow-writes`, exercise a write tool with `dry_run: true`, and inspect `audit.jsonl` for `source: "mcp"` and `dryRun: true`.
5. Confirm closing stdin exits the process promptly with status `0`.
