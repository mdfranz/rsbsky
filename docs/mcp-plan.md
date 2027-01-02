# Implementation plan for the rsbsky stdio MCP server

Add `rsbsky mcp` to the existing binary using the official Rust SDK
[`rmcp`](https://crates.io/crates/rmcp). The first release exposes read-only Bluesky tools and the local
audit log. The first runnable server must export its telemetry through the existing Pydantic Logfire
Rust SDK integration when configured. Write tools are a follow-up.

## Feature and dependency policy

- Enable `mcp` and `logfire` by default with `default = ["logfire", "mcp"]`. Keep the features
  independent so `--no-default-features --features mcp` builds a usable server without export.
- Add optional `rmcp` and `schemars` dependencies. Select an exact SDK release to verify and record it
  in `Cargo.lock`. Use `rmcp` with `default-features = false` and enable `server`, `macros`, and
  `transport-io`. Check that the selected release enables Tokio's `io-std` through `transport-io`, and
  use the same `schemars` version as the SDK.
- Run `cargo +1.91.0 build --locked --all-targets` and `cargo audit` against the locked dependency graph.
  Rust 1.91 is the supported minimum for the complete build, including transitive dependencies. Keep
  the dependency PR focused on the feature and its required packages.

## Startup and session lifecycle

The module layout is `main -> cli -> tui, commands, mcp -> app -> store, bsky -> termtext`. Put shared
application logic in `app` and file operations in `store`. Only `bsky` sends HTTP requests to the PDS.

- Declare the feature-gated `mcp` module in `src/lib.rs` and `Cmd::Mcp` in [`src/cli.rs`](../src/cli.rs).
  Route it to `mcp::run_stdio` before the regular CLI login and terminal setup. Reuse config,
  credential precedence, and the `BSKYBAN_STATE` and `BSKYBAN_AUDIT` path rules. Resolve credentials on
  the first PDS tool call. `initialize`, `tools/list`, and `read_audit_log` work without credentials or
  a reachable PDS.
- Build the router and handler in `src/mcp/server.rs` and serve it with `rmcp::transport::stdio()`.
  Advertise the tools capability, the name `rsbsky`, and `RSBSKY_VERSION`. Reserve stdout for
  newline-delimited JSON-RPC. Send diagnostics to stderr, reserve stdin for protocol input, and skip
  terminal formatting, TTY checks, and prompts. Treat stdin EOF as normal shutdown.
- Give the long-lived MCP server a shared session manager in `bsky`. Keep the access and refresh tokens
  in memory. Share one in-flight login or refresh across concurrent calls, and atomically replace the
  token pair returned by refresh. Refresh when the PDS reports an expired access token and retry a read
  once. Return a stable tool error if refresh fails and let a later call retry authentication. A tool
  deadline covers the complete operation, including login, refresh, and pagination.
- Reload a snapshot of `state.json` for each tool that depends on saved decisions. This makes changes
  from other CLI or TUI processes visible on the next call. Release file locks before network waits and
  keep blocking file operations off async worker threads.

## Logfire SDK in the first runnable server

- Start the existing Rust SDK through [`src/telemetry.rs`](../src/telemetry.rs) before serving the MCP
  handshake. Reuse service name and version, `LOGFIRE_TOKEN` opt-in, endpoint and environment settings,
  the disabled console exporter, and bounded shutdown flushing. Close the command span before flushing
  on EOF. Logfire configuration errors and an unreachable collector must leave the tools usable and
  stdout clean.
- Export the `command` and `mcp.session` spans, an `mcp.tool` span for each recognized tool call, and
  child `xrpc` spans for PDS operations. Record static command, tool, and operation names, HTTP status,
  outcome, timing, and counts where useful. Use fixed outcomes for validation and service failures.
  Track disconnect and shutdown using fixed labels. In the write phase, `dry_run` can be recorded as a
  boolean.
- Apply an allowlist to the Logfire SDK's tracing layer for the MCP command, even with verbose
  `RUST_LOG`. Include only reviewed application spans and events. SDK and HTTP trace events can contain
  full requests, responses, or URLs. Map PDS error codes to known categories before recording `xrpc`
  spans and use a fixed fallback for unknown codes. Keep raw arguments, result bodies, account
  identifiers, post text, cursors, file paths, error messages, passwords, and tokens out of export.
- Map errors at the MCP boundary to stable tool errors with safe messages, including SDK diagnostics,
  rejected requests, login and refresh failures, and audit read failures. Audit log results use an
  explicit field list and omit free-form `detail` and `error` fields from existing rows, since they can
  contain PDS-supplied content. Document that the remaining audit data is sent to the MCP host when it
  invokes the tool.
- Add a test of the compiled binary against a fake PDS and fake OTLP collector in the same PR that
  introduces `rsbsky mcp`. Assert that the SDK actually exports the expected spans and that both span
  and log payloads exclude sentinel secrets and user content. Exercise verbose tracing, rejected
  arguments, a PDS failure with sensitive data in both error fields, EOF flush, and an unreachable
  collector. Assert zero export without a token and for a build without `logfire`. Compare protocol
  results with export on and off. Reuse the collector harness in
  [`scripts/telemetry_check.py`](../scripts/telemetry_check.py) where practical.

## Read-only tool contract

Use `serde::Deserialize` and `schemars::JsonSchema` for arguments. Define typed result objects in
`src/mcp/types.rs` and return them as MCP `structuredContent` with an output schema. Include the
serialized JSON text representation for clients that use the `content` field. Annotate read tools with
`readOnlyHint`. Treat post text, bios, and audit content as data from their sources. Apply
control-character sanitization to display text and keep cursors opaque.

| Tool | Parameters and limits | Existing behavior to reuse |
|---|---|---|
| `list_followers` | `limit` defaults to 50, max 100. Accept `cursor`, `all`, and `backlog`. The limit is the number examined on one PDS page. | Extract a follower page primitive and reuse `app::is_new_entry` and batched `get_profiles` for decision filtering and enrichment. |
| `list_repost_candidates` | `pages` defaults to 3, max 5, with 100 timeline items per page. Accept `cursor` and `backlog`. | Reuse `app::merge_repost_candidates_with`. Match the CLI's first-seen ordering and deduplicate within a call. |
| `get_timeline` | `limit` defaults to 50, max 100. Accept `cursor`. | Use `Client::get_timeline` and return the next cursor. |
| `get_profile` | `actor` is a handle or DID. `recent_posts` defaults to 5, max 20, with 0 to skip. | Use `Client::get_profile` and `get_recent_posts`. Return the profile with a safe warning if the optional recent-post request fails. |
| `list_own_posts` | `limit` defaults to 20, max 100. Accept `cursor`. | Use `Client::get_own_posts`. A page containing only reposts can return no items and still have a next cursor. |
| `read_audit_log` | `limit` defaults to 50, max 100. Accept optional `cursor`, `since`, `action`, and `who`. | Reuse the CLI's action and actor filters. Read complete lines backward from a fixed file position, newest first, with at most 2 MiB scanned per call. Enforce the existing 1 MiB line limit. Return a continuation even when a scan window has no matches. |

- Return `next_cursor` for paged tools when there is more data, including pages that are empty after
  filtering. The audit cursor identifies a position in the current file, so later appends do not shift
  it. Reject invalid or stale cursors with a stable tool error. Stop or return a bounded error if the
  PDS repeats a cursor.
- Validate sizes and bounds before I/O. Enforce per-call deadlines, a cap on concurrent work, and a
  response-size budget across tools. Report when the byte budget limits a result and preserve a
  continuation where the tool supports one. Use checked timestamp arithmetic for `since`. Preserve the
  CLI's existing argument and output contracts when extracting shared logic.

## Write tools after the read-only release

Expose write routes only when the user launches `rsbsky mcp --allow-writes`. Register a read-only router
by default and test direct `tools/call` rejection for every write name. The launch flag enables the
tools for that process. Execution requires both `dry_run: false` and user approval through a trusted
host interaction that presents the exact action and target or the exact post text. Omitted `dry_run`
defaults to `true`. Choose and test the host approval mechanism before shipping writes. Hosts without
that capability can use previews. MCP tool annotations communicate behavior to the host.

| Tool | Shared operation |
|---|---|
| `decide_account` | Resolve the actor and apply the existing block, unblock, follow, unfollow, or keep semantics, including no-op behavior and the corresponding state change. |
| `baseline_followers` | Identify eligible followers and use `State::put_missing` to preserve concurrent decisions. Show the scope in the preview and report the count actually inserted. |
| `create_post` | Use existing post text validation and publishing logic. Include the exact text in the approval prompt. Reply and quote support can follow. |
| `delete_post` | Reuse the ownership check currently in `commands::Ctx::post_uri` before calling `Client::delete_post`. |
| `like_post` and `unlike_post` | Resolve the post and check current viewer state before creating or deleting a like. |

- Extract the operation logic into `app` with typed outcomes. Keep CLI input and formatting in
  `commands`. Preserve post validation, ownership checks, and existing no-op semantics. Reuse
  `store::State` atomic updates for local decisions. Append events through `Audit` with `source: "mcp"`.
  A dry-run can perform reads and append a `dryRun: true` audit event. It creates no PDS records and
  changes no decisions.
- Serialize each in-process check and mutation by target through the state and audit steps. Retain the
  `State` file lock for atomic local updates across processes. Account for concurrent CLI or TUI
  operations through fresh state, conditional local updates where needed, and explicit handling of stale
  preconditions.
- Honor cancellation before dispatching a mutation. After dispatch, let in-flight work finish recording
  the outcome during a bounded shutdown window. Report known PDS success with a local state or audit
  failure as partial success. Report a timeout or disconnect with an unknown remote outcome as
  indeterminate. An automatic retry must require proof that the original request did not commit or an
  operation-level idempotency guarantee. Test a committed write with a lost response, cancellation
  around dispatch, local persistence failures, and parallel calls to the same target.
- Audit previews and attempted operations after validation with the action, source, outcome, and safe
  error detail. Surface audit failures to the caller separately from the action outcome. Keep the audit
  format compatible with existing readers and append-only.

## Issue breakdown

1. **Issue A — Add the MCP feature and verify its dependencies.** Update `Cargo.toml` and `Cargo.lock`
   with the selected SDK and schema versions. Verify the locked Rust 1.91 build, feature combinations,
   and RustSec audit.
2. **Issue B — Prepare shared session and read operations.** Implement lazy authentication and renewal
   support in `bsky`, bounded follower and audit reads, and the shared filtering changes in `app` or
   `store`. Verify that existing CLI and TUI behavior still passes compatibility checks.
3. **Issue C — Ship the read-only stdio server with Logfire.** Wire the CLI, tool schemas, session
   lifecycle, and Logfire SDK export in the first runnable revision. Include real subprocess tests with
   piped stdio, a fake PDS, and a fake OTLP collector. Update [`README.md`](../README.md),
   [`ARCHITECTURE.md`](../ARCHITECTURE.md), and [`docs/compat.md`](compat.md) with client setup,
   credential and telemetry behavior, tool limits, and the Rust-only command.
4. **Issue D — Add approved write tools.** Specify the supported host approval path, extract shared
   mutation logic, and add the opt-in routes, audit outcomes, and failure coverage. Update the client
   setup instructions in the same PR.

Follow the one-issue-per-branch workflow in [`AGENTS.md`](../AGENTS.md). Issue C depends on A and B.
Issue D depends on C and a tested host approval design.

## Verification

Run the repository's CI checks for each implementation PR.

```bash
cargo metadata --locked --format-version 1 > /dev/null
cargo fmt --check
cargo build --locked --all-targets
cargo clippy --locked --all-targets -- -D warnings
cargo clippy --locked --all-targets --no-default-features -- -D warnings
cargo test --locked
cargo audit
```

From Issue C onward, run the subprocess tests with and without the Logfire feature.

```bash
cargo test --locked --test mcp_stdio
cargo test --locked --no-default-features --features mcp --test mcp_stdio
make telemetry-check
```

- Start the read-only binary without credentials and verify the handshake, tool list, and local audit
  tool. Check that PDS tools return a safe credential error. With a fake PDS, verify lazy login, a
  shared refresh across parallel calls, successful reads after expiry, and bounded errors on refresh
  failure.
- Verify all six read schemas, argument bounds, forward pagination through empty or filtered pages,
  bounded audit reads, and decision changes made by a separate process. Assert valid JSON-RPC frames and
  bounded exit after stdin closes, including with telemetry enabled.
- In Issue D, exercise direct write calls against the read-only server, missing and rejected approvals,
  previews with no PDS writes or decision changes, ownership checks, successful writes, and the failure
  and cancellation cases above. Check state for tools that change decisions and the audit outcomes for
  every attempted operation.
- Smoke-test the documented client setup with a fake PDS in an MCP host such as Claude Code or MCP
  Inspector.
