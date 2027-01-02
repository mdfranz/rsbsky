# Compatibility with bskyban (Go)

**Baseline:** `../bskyban` commit `c2f2881` (`origin/main`), built from `git archive` of that commit.

## Contract
Preserved: environment variables (`BSKY_HANDLE`, `BSKY_APP_PASSWORD`, `BSKY_PDS`, `BSKYBAN_STATE`,
`BSKYBAN_AUDIT`, `XDG_STATE_HOME` if absolute, `BSKYBAN_THEME`, `BROWSER`, `NO_COLOR`),
(with `BSKYBAN_BORING` replacing Go's `BSKYBAN_FANCY`; see below),
command names, flag names/defaults/bounds, exit codes (0/1/2), `state.json` / `audit.jsonl` formats,
stdout of `feed --list [--json]`, and the request sequence sent to the PDS.

Deliberate differences (idiomatic clap instead of Go's `flag`):

| Area | Go | rsbsky |
|---|---|---|
| Help / usage text | `UsageText` | clap-generated `--help`; usage errors print `error: ...` plus a `--help` hint (exit 2) |
| Flag syntax | `-list`, `--list=false`, `-pages=0x10` | `--list`, plain switches, decimal numbers; negative `--pages` rejected |
| Durations | Go `ParseDuration` (`1.5m`) | `humantime` (`90s`, `1m30s`); fractions unsupported; bare `0` means off |
| Unknown command | logs in, then usage error (2) | usage error (2) without logging in; without credentials Go exits 1, rsbsky 2 |
| Empty first argument | Go panics (exit 2) | clap usage error (2) |
| JSON/network error wording | Go `encoding/json` / `net/http` text | serde / reqwest text (status and `error:` prefix match) |
| Duplicate-key / case-insensitive JSON keys | `Entries` matches `entries` | exact keys |

## Executable matrix
`scripts/compat.py` runs cases from `scripts/compat_cases.py` (isolated HOME/state/audit, scripted fake PDS,
pipe and PTY runs) and compares stdout, stderr, exit status, request trace and files left on disk.

```
python3 scripts/compat.py capture --go-bin ./bskyban   # refresh tests/compat/golden/ from the Go baseline
python3 scripts/compat.py check   --bin target/debug/rsbsky
python3 scripts/compat.py diff    --go-bin ./bskyban --bin target/debug/rsbsky   # live, no golden files
```
`cargo test` runs `check` (needs `python3`, not Go). Ages use `{AGO:...}` placeholders so output is stable;
`cmp: "status"` cases compare only the exit status because wording differs by design.

## Status by phase
| Phase | State |
|---|---|
| 0 Scaffold, CLI/env, paths, theme-name validation | done; every dispatch/validation path in the matrix passes |
| 1 Client, state reading, `feed --list [--json]` | done; matrix + wiremock tests pass, no mutations or state writes |
| 2 Feed TUI (Following), `themes`, refresh, audit writer | done; see "Phase 2 notes" |
| 3 Post detail view, link picker, image/link openers | done; see "Phase 3 notes" |
| 4 State writing, audit reading, moderation actions | done; see "Phase 4 notes" |
| 5 Reposts tab, review TUI, locked state saves, caching & parity | done; see "Phase 5 notes" |

## Phase 2 notes
Implemented: `rsbsky` / `rsbsky feed` Following view (list with up to 3 text lines, quote, repost/reply tags,
age as an OSC 8 link, key-hint bar, load-more near the end), keys `↑ ↓ PgUp PgDn Home End R q Ctrl+C`,
background refresh (`--refresh`, up to 4 pages, overlap/gap logic, hold with `(+N new)`), `--boring` /
`BSKYBAN_BORING` (replacing Go's `--fancy` / `BSKYBAN_FANCY`), `--theme` / `BSKYBAN_THEME` / `NO_COLOR`, `themes`, and the audit writer for refresh failures.

- **Hyperlinks:** link targets stay out of ratatui's cell buffer; a post-draw pass (`src/tui/links.rs`) re-prints
  the link cells wrapped in OSC 8 every frame and re-prints cells that stopped being links as plain text.
  Off when `TERM` is `dumb` or `linux`.
- **No terminal queries:** startup never sends `ESC[6n`; a terminal that does not answer cannot stall it.
- **Differences from Go:** the hint bar lists only keys that work today; adaptive colours guess the background from `COLORFGBG`
  (default dark) instead of asking the terminal; unselected list-view post bodies render in normal foreground rather than dim
  so prose stands out from metadata; a failed manual `R` clears the "checking…" status;
  without a terminal `feed` exits 1 after login with its own wording (Go: "could not open a new TTY").
- **Checks:** unit tests (state machine, layout snapshots, link bytes), wiremock tests for the check loop,
  `scripts/tui_check.py` (tmux + raw pty: restore after quit/Ctrl+C/SIGTERM/panic/slow HTTP, resize,
  NO_COLOR, refresh insert/hold/`R`, audit lines read back by Go's `log`). Run the slow suite with
  `cargo test -- --ignored`.

## Phase 3 notes
`→` opens the detail view for the selected post (profile panel left, post panel right; stacked below 96 columns),
`← →` step through posts, `↑ ↓` / `PgUp PgDn` scroll the post panel, `Esc`/`Backspace` return. The profile panel
shows account age, joined date, avatar, posts, followers, following, posts/day, follower ratio and "follows you"; the
post panel shows reply context, text, attachments, link card, quote, image links, engagement counts and up to 25 of the author's
most recent posts (`getAuthorFeed`, `posts_with_replies`). `Enter`/`o` opens the link picker (post, card, URLs in
the text, quoted post, mentions, author profile) and `i` opens every image; both launch `$BROWSER` (first of its
colon-separated commands, `%s` = URL) or `open` / `xdg-open`, with the launcher's stdio detached from the TUI.

- **Hyperlinks inside wrapped text:** `termtext::wrap_linked` returns link spans per fragment (a URL split over
  several lines links every fragment to the full URL); the same post-draw pass lays them over the frame.
  `wrap`, `find_urls` and the mention finder are differentially tested against Go on 396 cases
  (`tests/compat/wrap_cases.json`, generated by running Go's `termtext`).
- **While a post is open, new posts are held** (`Following (+N new)`); `R` closes the post, inserts them and jumps
  to the top. Profile and recent posts are prefetched for the current and next author and retried after an error.
- **Differences from Go:** the engagement line moves "open post ↗" to its own row instead of running off a narrow
  panel; a link clipped by the panel edge stays a link over the visible cells; the hint bar lists only implemented
  keys; account age is computed from an injected clock (testable) rather than the wall clock at render time.

## Phase 4 notes
**Headless:** `log` (credential-free), `list`, `baseline`, `show`, and `block | unblock | follow | unfollow | keep`
with `--dry-run` and `-` (identifiers from stdin) are byte-for-byte compatible with Go on stdout, exit status, the
request sequence *including bodies*, and the resulting `state.json` / `audit.jsonl` (parsed equality; timestamps
written "just now" are normalised) and file modes (0700 directories, 0600 files). `state.json` is written atomically
(tmp + rename) and rolled back in memory when the save fails; unknown fields and `null` entries survive a rewrite.

**Feed keys:** `b` block (asks again when you follow them), `f` follow, `k` keep, `u` unfollow (asks again), `U` undo,
`F` browse who the author follows (upgraded to a two-panel layout in Phase 5; `Enter`/`o` opens a profile, `q`/`Esc` closes, `R` retries). Decisions are audited as
`source: tui:following` with `via` (who reposted the author) and a profile snapshot (counts only if the full profile
had loaded); overriding a block/follow audits the lifting `unblock`/`unfollow` first.

**Remote result and local save are separate.** If the API call succeeds but the state file cannot be written, the
result is kept as *pending*: the footer says so, the failure is audited (`action completed; local persistence failed`),
every other key and `q` are refused, and `r` retries *only* the save (no second mutation) until it succeeds. Quitting
while an action is running waits for it, saves and audits, then exits; a failed action cancels the quit and shows the
error. Undo restores the previous decision *and* its remote relationship; restoring a lifted block/follow creates a
new record, and the earlier history entry is updated so a later undo deletes the replacement.

**Verification:** `scripts/compat.py` (180+ cases against Go), unit tests for every key path including failure
injection, wiremock tests of the remote half (`tests/actions.rs`), tmux checks (decisions, confirmation, failure,
read-only state directory with `r` recovery, quit during a slow action), and `scripts/roundtrip.py --go-bin G --bin R`
(sequential Go->Rust->Go writes over shared files; needs the Go binary, so it is not part of `cargo test`).

**Differences from Go:** usage errors (`block` with no identifiers, bad flags) are reported before logging in;
OS error wording in save failures differs ("Is a directory (os error 21)"); `log --since` takes `humantime`
durations plus the `Nd` day form (no fractional hours).

## Phase 5 notes
- **Multi-tab `feed` (`Following` + `Reposts`):** `rsbsky` / `rsbsky feed [--pages N] [--backlog] [--refresh D] [--boring] [--theme T]` opens with a shared page-1 startup fetch (`limit=100`, matching Go `4e32a71`), displays `bskyban   Following (+N new)   Reposts (N)` with the active tab underlined and inactive tab dim, switches tabs with `Tab`, and merges newly reposted authors during background refreshes without moving the Reposts cursor. Decisions on the Reposts tab support `b`/`f`/`k`/`s`/`u`/`U`, auto-advance to the next candidate, audit as `source: tui:reposts` with `via` listing every reposter, and keep undo history scoped to the active tab.
- **`review` TUI:** `rsbsky review [--since N] [--backlog] [--theme T]` opens the single-tab `bskyban review` view walking through new followers (`h`/`l`/`←`/`→`/`Home`/`End` navigate, `↑`/`↓`/`PgUp`/`PgDn` scroll, `b`/`f`/`k`/`s`/`u`/`U` decide with `source: tui:review`, `F` browses who they follow, `q`/`Ctrl+C` quit, and read-only state directories keep pending saves retryable with `r`).
- **Two-panel `F` follows browser:** shows `bskyban   Accounts followed by @handle` (with panel scrollbar on overflow), profile panel left (`N of M[+]`), recent posts right, `←`/`→`/`h`/`l`/`Home`/`End` navigation (auto-loading the next page when near the end), `↑`/`↓`/`PgUp`/`PgDn` scrolling, `R` retry (follows pages, prefetched profiles/posts, and failed TTL refreshes), `Enter`/`o` open profile, and `q`/`Esc`/`Backspace` close.
- **Locked state writes (`src/store/state.rs`):** `set`, `put`, `delete`, and `put_missing` acquire an exclusive OS lock on `<state_path>.lock` (`0600`), reload `state.json`, write a unique temp file (`.<name>-<pid>-<seq>`, `0600`), and rename into place; `delete` skips writing when the DID is absent, `baseline` uses `put_missing` (does not overwrite concurrent decisions; stdout/audit count reports newly inserted entries), and a malformed `state.json` fails mutations without overwriting the file (matching Go `2b32f1e` and `d7198d8`).
- **Request IDs, 5-minute TTL cache & wrap cache:** per-DID `profile_req_ids`/`posts_req_ids` drop stale responses; `profile_at`/`posts_at` refresh loaded entries after 5 minutes without clearing what is on screen; `post_clips` caches wrapped post lines per rendered field and width and clears on width change.
- **Selected-row contrast:** `dark`, `light`, and `auto` use paired ANSI-256 `sel_fg`/`sel_bg` colors; `dracula` and `catppuccin` apply heading foreground on handles and `· written` tags for readability.
- **Intentional differences/improvements vs Go `c2f2881`:** `render_post_cached` refreshes relative post age headers on cache hits so ages never freeze in long sessions; `apply_act` invalidates in-flight profile TTL refreshes so pre-action viewer state cannot overwrite a completed action; follows-browser `R` retries failed background TTL refreshes immediately instead of waiting 5 minutes.
- **Verification:** `scripts/compat.py` (`182 passed, 0 failed, 1 deferred`, including the Phase 6 CLI cases merged in #29; live `diff` vs `bskyban` `c2f2881` passed `176/176` prior to #29), `scripts/roundtrip.py` (including `state.json.lock` mode `0600`), and `scripts/tui_check.py` (multi-tab Reposts + refresh merge, `review` `b`/`f`/`k`/`s`/`u`/`U`, read-only `r` recovery, and Go `log` read-back of `tui:reposts` and `tui:review`).

## Rust-only additions (no Go equivalent)
- **`rsbsky mcp`:** read-only stdio MCP server (`rmcp`), enabled by default via the `mcp` Cargo feature (independent of `logfire`). Dispatched before regular CLI login/TTY setup; resolves credentials lazily on the first PDS call. Uses a strict Logfire tracing-layer allowlist (`command`, `mcp.session`, `mcp.tool`, `xrpc`) even under verbose `RUST_LOG`.

## Phase 6 notes
- **Headless commands (`src/commands.rs`, `src/bsky/records.rs`):** `posts --list/--json [-n N]` paginates `getAuthorFeed` (`posts_with_replies`, skipping reposts, including past repost-only pages), `post [--dry-run] <text>|-` validates the 300-grapheme limit and builds UTF-8 byte-offset link facets, `delete-post [--dry-run] <post>...` validates ownership before deleting, and `like`/`unlike [--dry-run] <post>...` inspect viewer state via `getPosts` before creating/deleting like records.
- **Interactive `posts` TUI (`rsbsky posts [--refresh 30s] [--boring] [--theme T]`):** single-tab `rsbsky posts` view with `(+N new)` refresh indicator, `⚠ refresh failed` header warning, `loading timeline…` / `Your timeline is empty.` states, and TTY check + theme validation matching `feed`/`review`.
- **Compose, reply, share, like/unlike, and delete (`src/tui/compose.rs`, `src/tui/render.rs`):**
  - `ComposeInput`: extended-grapheme-safe editor (`Left`/`Right`/`Home`/`End`/`Backspace`/`Delete`, `Ctrl+A`/`E`/`U`/`K`/`W`), horizontal cursor windowing, live `N/300` grapheme counter, and bracketed paste (`EnableBracketedPaste`/`DisableBracketedPaste`, `Event::Paste` -> `Msg::Paste`, flattening `\r\n`/`\r`/`\n`/`\t` to spaces and stripping ANSI/control chars).
  - `n` new post, `r` reply (root/parent threading), `t` share (quote post when non-empty, plain repost on blank Enter with duplicate-repost guard), `h` like/unlike (updates all cached copies), and `d` delete own post (two-press confirmation; rejects other authors' posts).
  - Draft text is retained on failure and deferred quits are cancelled; `refresh` holds new posts while composing; every write/interaction appends a Go-compatible audit event (`source: tui:following`, `via` for reply/quote targets).
- **Verification:** `scripts/compat.py check` (`185 passed, 0 failed, 1 deferred`, including `posts_without_terminal` and `posts_theme_*`), `scripts/roundtrip.py` (extended with Phase 6 `post`, `like`/`unlike`, `delete-post`, `posts --json`, and shared `audit.jsonl` checks; self-roundtrip passed locally — live Go-binary `compat-diff`/`roundtrip` requires `../bskyban/bskyban`), `tests/compat.rs` (11 tests), and `scripts/tui_check.py` (tmux checks for `n`/`r`/`t` repost+duplicate+quote/`h` like+unlike/`d` delete/failed draft retention/`rsbsky posts` TUI refresh+delete, plus raw PTY bracketed paste enable/disable assertions).

## Mouse wheel
Unlike Go, the TUI asks for alternate scroll mode (`ESC[?1007h`), so the wheel sends `↑`/`↓` where the terminal supports it. The mouse is not captured.

## Title row
The TUI shows `🦀 rsbsky 🦋` where Go shows `bskyban`, and shows the short build commit at the right edge (`+` for uncommitted changes). State paths and `BSKYBAN_*` variables keep their names.

## Status messages & motion
Unlike Go, transient status messages (such as `liked`, `no new posts`, and completed decisions) dim after 3 seconds and clear after 4 seconds. Errors, confirmation prompts, pending-save warnings, and in-progress messages never time out. Newly inserted posts highlight and fade over 1 second by default (Go kept this behind `--fancy` at 2 seconds). `--fancy` / `BSKYBAN_FANCY` have been removed and replaced by `--boring` / `BSKYBAN_BORING=1` (and `config.json`'s `boring` key), which disables fancy highlights and animations. Setting `BSKYBAN_MOTION=0` also turns off UI animations: status messages clear after 3 seconds without dimming, and the new-post fade and loading spinner ticks are disabled. A freshly liked post's `♥` also pulses bright for about 300 ms before settling to its normal colour (disabled by `--boring`, `BSKYBAN_MOTION=0`, and `NO_COLOR`).

## Errors and `--since`
Unlike Go, an unrecognised XRPC error code is recorded in telemetry as `other` rather than as the server sent it (the message printed to you is unchanged), and a `--since` too large to subtract from the current time is a usage error.

## Footer hints & `?` help overlay
Unlike Go, each main view shows a short footer that fits one row at 80 columns and ends with `? help`. Pressing `?` opens a plain centered overlay listing every key grouped by function; any key closes it without acting (`Ctrl+C` closes and quits), and `?` types normally in the composer. Save-retry, link-picker, and composer hints remain visible in full.

## Panel scrollbar
Unlike Go, overflowing right-hand/posts panels draw a one-column scrollbar (`┃` bold thumb, `│` dim track) instead of `[pct%]` in the title row. Side by side, it sits in the 4-column gap between panels (column `lw + 2`); when stacked on narrow terminals, it sits in the rightmost column beside the posts section only (leaving a blank gap column so text and links never overlap).

## List post line breaks
Unlike Go, which flattens a list preview into one paragraph, rsbsky keeps the post's line breaks (dropping blank lines) within the 3-line text preview. Attachments and the link card follow on one extra line, or take up to 3 lines when the post has no text. In both the list and detail views they are dim and italic, so they stand apart from the prose even under `NO_COLOR`.

## List post wrap width
Unlike Go, wrapped post prose and quoted text in the list views are capped at 90 columns on wide terminals for readability. Narrow terminals (`<= 90` columns) are unaffected, and the wrap cache still clears on width changes.

## List headers & Recent posts separators
Unlike Go, long repost/reply headers in the list view split their `↻ reposted by … · written … ↳ replying to …` metadata onto a second indented line whenever keeping it inline would truncate the author name/handle (keeping `♥`, `new`, and decision tags on the author line). In the detail view's `Recent posts` section, consecutive posts are separated by a dim horizontal rule (`─`) so multi-paragraph posts remain visually distinct.

## `rsbsky`-specific additions
- **`rsbsky timeline [--author ACTOR]... [--since DUR|RFC3339] [-n N] [--json] [--no-reposts] [--no-replies] [--has-links] [--links]`:** a read-only headless command that exports posts from your home (`Following`) timeline—or from one or more specific accounts via `app.bsky.feed.getAuthorFeed` when `--author` is passed—as plain text or compact JSON Lines for scripting and summarization (ignores `BSKYBAN_THEME` and never writes `state.json` or `audit.jsonl`). JSONL entries include a deduplicated `links` array of external article URLs (from link cards, inline text, and quoted posts); `--has-links` filters to posts with external URLs, and `--links` prints only deduplicated external URLs. `rsbsky feed --list [--json]` remains strictly Go-compatible (repost candidates only).

## Temporary stubs
No temporary command stubs remain; all CLI commands and TUI views from Phases 0-6 are implemented. One compatibility-matrix case remains deferred: `themes_preview_tty` (colour escapes differ between lipgloss and raw SGR; covered by unit tests).
