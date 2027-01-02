# rsbsky

A Rust/Ratatui port of [bskyban](../bskyban): review Bluesky followers, browse your timeline and moderate.
Built incrementally (see `plan.md`); same environment variables and state/audit files as the Go tool.

Working today (Phases 0-6):
- `rsbsky` / `rsbsky feed [--pages N] [--backlog] [--refresh 30s] [--boring] [--theme T]` opens the multi-tab TUI (`Following` + `Reposts`, switch with `Tab`): timeline browsing (`↑ ↓ PgUp PgDn Home End`, `→` post detail with profile stats and 25 recent posts, `← →` prev/next, `↑ ↓`/`PgUp PgDn` scroll, `Enter`/`o` link picker, `i` images, `R` refresh), composing and post interactions (`n` new post, `r` reply, `t` share/quote/repost, `h` like/unlike, `d` delete own post), moderation (`b f k` block/follow/keep, `s` skip on Reposts, `u` unfollow, `U` undo), two-panel `F` follows browser (`← → h l` move, `↑ ↓` scroll, `Enter`/`o` open profile, `R` retry, `q`/`Esc` close), `?` help overlay, and `q` quit.
- `rsbsky review [--since N] [--backlog] [--boring] [--theme T]` walks through new followers one at a time (`h`/`l`/`←`/`→`, `b f k s u U`, `F`, `?`, `q`).
- `rsbsky posts [--refresh 30s] [--boring] [--theme T]` opens the single-tab TUI for your own posts and replies (with `n`/`r`/`t`/`h`/`d`, `R` refresh, and `?` help); `rsbsky posts --list|--json [-n N]` prints them without opening the TUI.
- `rsbsky themes` previews themes, and `rsbsky feed --list [--json] [--pages N] [--backlog]` prints repost authors without opening the TUI.
- Headless: `timeline [--author ACTOR]... [--since DUR|RFC3339] [-n N] [--json] [--no-reposts] [--no-replies] [--has-links] [--links]`, `log`, `list`, `baseline`, `show`, `block|unblock|follow|unfollow|keep [--dry-run]`, `posts --list|--json [-n N]`, `post|delete-post|like|unlike [--dry-run]`.
The TUI title row and `--version` show the short commit (`+` marks uncommitted changes).
The mouse wheel scrolls in the TUI on terminals that support alternate scroll mode; text selection and link clicks are unaffected.
Transient status messages dim and clear automatically, and newly inserted posts fade over 1 second by default. The footer fits one row at 80 columns (`?` opens the full keybinding overlay), and overflowing post panels show a thin scrollbar beside the panel. Pass `--boring` (or set `BSKYBAN_BORING=1`) to disable fancy highlights and animations, or set `BSKYBAN_MOTION=0` to disable animations.
All CLI commands and TUI views from Phases 0-6 are implemented (no temporary command stubs remain); see `docs/compat.md` for details.

```
export BSKY_HANDLE=you.bsky.social BSKY_APP_PASSWORD=xxxx-xxxx-xxxx-xxxx
cargo run -- feed --list --backlog
```
Checks: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`.

## Configuration & Windows Credential Manager

Instead of environment variables, you can save non-secret defaults in `config.json` (in your state directory, or `BSKYBAN_CONFIG`) and on Windows store your app password encrypted in **Windows Credential Manager**:

```powershell
rsbsky config set          # interactive prompts (hidden password input)
rsbsky config show         # shows settings and password status (never prints the secret)
rsbsky config path         # prints config.json location
rsbsky config clear        # deletes config.json and any stored password
```

You can also pass flags to `rsbsky config set` (`--handle`, `--pds`, `--theme`, `--boring`, `--motion`, `--state`, `--audit`, `--browser`, `--password`, `--password-stdin`, `--unset <key>`).
Precedence is always: **CLI flags > environment variables > `config.json` / Windows Credential Manager > defaults**.

## Optional observability (Logfire)

Set `LOGFIRE_TOKEN` (a [Logfire write token](https://logfire.pydantic.dev/docs/how-to-guides/create-write-tokens/))
and rsbsky exports OpenTelemetry traces to [Pydantic Logfire](https://logfire.pydantic.dev). Without the variable
(or with it empty) nothing is configured, no connection is made and behaviour is identical.

```
LOGFIRE_TOKEN=... LOGFIRE_ENVIRONMENT=dev rsbsky feed
```

* **Sent:** the command name, one span per API call (operation such as `app.bsky.feed.getTimeline`, HTTP status,
  outcome, XRPC error *code*), TUI background work (timeline pages, refresh checks with the number of new posts,
  moderation actions by kind and outcome), exit code, durations, `service.name=rsbsky`, `service.version`.
* **Never sent:** the app password, access tokens, URLs, hostnames or IP addresses, request bodies, handles, DIDs, post
  text or error messages. Dependencies' own debug events (HTTP connection pooling, TLS) are filtered out by
  capping the level at `INFO`; `RUST_LOG` overrides that when you want to debug.
  The tests inspect the exact exported bytes for this (`make telemetry-check`).
* **Never on screen:** console output is disabled, so the TUI is not drawn over; an unreachable collector does not
  change output or exit status, and exit waits at most 3 seconds for the final flush.
* The usual Logfire variables work: `LOGFIRE_SERVICE_NAME`, `LOGFIRE_ENVIRONMENT`, `LOGFIRE_BASE_URL`,
  `LOGFIRE_SEND_TO_LOGFIRE=no` (turns it off even with a token), `RUST_LOG`.
* Build without it with `cargo build --no-default-features` (about 3 MB smaller, 42 fewer crates).
