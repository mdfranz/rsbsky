# rsbsky — agent working agreement

Minimal rules for every agent (human-run or autonomous) working in this repo. Iterate here as conventions settle. Design lives in [ARCHITECTURE.md](ARCHITECTURE.md), usage in [README.md](README.md), dependencies in [PKG.md](PKG.md), Go parity details in [docs/compat.md](docs/compat.md), and phase roadmap in [plan.md](plan.md); when this file and ARCHITECTURE.md disagree on design, ARCHITECTURE.md wins.

## Picking up an issue

Several agents work in parallel, often on different machines. Before starting:

1. Check `git status --short --branch` and `git worktree list`. Fetch `origin/main` and prune
   stale local worktrees before creating a new one: remove clean worktrees whose branch or PR is
   already merged or closed (`git worktree remove <path>` and `git worktree prune`), leaving
   dirty, unmerged, or actively used worktrees untouched. Update `main` with `git pull --ff-only`
   in a clean checkout, or branch from `origin/main` in a separate worktree if the current checkout
   has other work.
2. Read the issue, its comments, and its **blocked by** links
   (`gh api repos/mdfranz/rsbsky/issues/<n>/dependencies/blocked_by`). Don't start a blocked issue.
3. Check assignees, recent issue comments, open PRs and their bodies, and remote branches
   (`gh api repos/mdfranz/rsbsky/branches`). Check PR comments for handoffs.
4. Claim it by assigning yourself and posting an issue comment with the agent identity header below.
5. Recheck recent claims and open PRs after claiming, before editing. Agents can share a GitHub
   account, so use the hostname and harness to identify each claim. If a competing claim appeared,
   coordinate on the issue before proceeding.
6. Claim one issue at a time: claim, recheck, then move on. Don't claim several issues in one batch.
7. If a claim, branch, or open PR already covers the same issue, comment on the issue and let the
   earlier claim own it. Take a different issue or wait.

While working:

- Before pushing a CI fix, run the failing test by name locally and confirm it passes. Don't push a
  fix from a guess; a second cause can surface only after the push.
- When a validation rule becomes stricter, grep the tests and fixtures for requests that send the
  old shape, and update them in the same PR. A stricter rule can break a live test that the new
  tests do not cover.
- After an interrupted session or handoff, confirm the branch, working diff, and issue or PR state
  before resuming. Check which verification commands completed and rerun any whose result is uncertain.
- Comment on the issue (and on the PR, once one is open) when you are blocked, when scope
  changes, or when you find a plan contradiction. Ask there instead of guessing; don't silently
  redesign.
- Keep both the PR and the linked issue updated so monitoring agents can track development and
  review guidance: comment on the issue when you open a PR (linking it), and post a brief
  cross-linked update on **both** the PR and the linked issue when posting or addressing review
  guidance, pushing follow-up fixes, or handing off work (always with the agent identity header
  below).
- One issue = one branch `issue-<n>-<slug>` (a git worktree is encouraged) = one PR whose body says
  `Closes #<n>`. Never commit issue work directly to `main`.
- Exception: small, unrelated issues may share one branch (`issue-<n>-<m>-<slug>`) and one PR. Claim
  each issue, put a `Closes #<n>` line per issue in the PR body, and say the PR bundles them. Large or
  risky issues stay in their own PR.
- Keep changes inside the files the issue lists under **Scope / Files**. If you must edit a shared
  file (`Cargo.toml`, `Cargo.lock`, `Makefile`, `.github/workflows/ci.yml`, `scripts/compat.py`),
  keep the hunk minimal and say so in the PR.
- Unassign yourself and comment on both the issue and any open PR if you stop before finishing.

## Agent identification on GitHub

Start every agent-authored PR body, issue or PR comment, and PR review with these two lines:

```text
Agent hostname: <output of hostname>
Agent Name: <exact harness name>
```

Use exactly one harness name: `Claude Code`, `Codex`, `OpenCode`, `Antigravity CLI`, or `pi`.
Use the harness running the session. Earlier claims that say `agy` mean `Antigravity CLI` and
`Claude` mean `Claude Code`.

Put the opening agent's header at the top of the PR body, above `Closes #<n>` when present.
This applies to draft PRs and PRs without linked issues. For each claimed issue, link to its claim
comment in the PR body. After opening a PR or editing its body, use
`gh pr view <n> --json body --jq .body` to verify the published header and claim links.
For a handoff, post a comment with your own header on both the PR and the linked issue, and keep
the opening agent's header in the PR body. If it is missing, ask the opening agent to add it.

## Reviewing PRs

- Any agent other than the author may review. Prefix the review with the agent identity header above.
- All agents push as the same GitHub account, and GitHub refuses to let an account approve its own
  PR. Post the review as `gh pr review <n> --comment` stating **LGTM** or the blocking findings; the
  human owner gives the formal approval and merges. (Dependabot and other bot PRs can be approved
  directly with `--approve`.)
- Check that CI is green and that the PR satisfies the definition of done below, not just that the
  diff reads well.

## Environment

- Rust edition is **2024** and MSRV (`rust-version`) is **1.91** in `Cargo.toml`; don't lower it.
- Use Cargo and the `Makefile` targets: `make check` (`cargo fmt --check`,
  `cargo clippy --all-targets -- -D warnings`, `cargo test`), `make build`, `make fmt`,
  `make compat`, `make telemetry-check`, `make tui-check`.
- Dependency bumps are their own PR (as with Dependabot / `chore/update-rust-deps`), never folded
  into a feature or fix. Keep `Cargo.lock` in sync (`cargo metadata --locked --format-version 1`).
- Note for macOS local runs: `scripts/compat.py` PTY width tests (`list_tty_*`) can inherit the
  caller's controlling `/dev/tty` width when attached; running detached (`start_new_session=True`)
  avoids false failures.

## Definition of done

Mirror CI (`.github/workflows/ci.yml`) locally; all must pass:

- `cargo metadata --locked --format-version 1 > /dev/null`
- `cargo fmt --check`
- `cargo build --locked --all-targets`
- `cargo clippy --locked --all-targets -- -D warnings`
- `cargo clippy --locked --all-targets --no-default-features -- -D warnings`
- `cargo test --locked`
- `cargo audit` (if installed locally)

Also: the issue's acceptance checklist is ticked, the PR description lists anything skipped, the
linked issue has a comment pointing to the PR, and review guidance or final status updates are
reflected on both the PR and the issue. Update `README.md`, `ARCHITECTURE.md`, and `docs/compat.md`
when keys, flags, subcommands, or module structure change.

## Non-negotiables

- Tests are hermetic: use `wiremock` and `scripts/compat.py`'s fake PDS for PDS traffic. No
  non-loopback network and no real Bluesky credentials in tests.
- Credentials (`BSKY_HANDLE`, `BSKY_APP_PASSWORD`) come from the environment; never commit them,
  and never commit `state.json` or `audit.jsonl`.
- Respect the module layering: `main -> cli -> tui, commands -> app -> store, bsky -> termtext`.
  Modules depend only downward.
- Only `src/bsky` makes HTTP requests to the PDS.
- `audit.jsonl` is append-only; never rewrite or truncate it.

## Git notes

- Commits in this repo are **not** signed: set `git config --local commit.gpgsign false` in your
  clone (global signing settings stay as they are). Don't block on a signing prompt.
- On headless Linux or over SSH, if `gh` hangs waiting for a desktop keyring, prefix it with
  `DBUS_SESSION_BUS_ADDRESS=/dev/null`. After a timed-out GitHub write, check whether it landed
  before retrying.
- If SSH push/fetch fails, use the gh credential helper over HTTPS:
  `git -c credential.helper= -c credential.helper='!gh auth git-credential' push https://github.com/mdfranz/rsbsky.git <branch>`
- Never include sensitive data or real account information in issues.
- Prune finished worktrees when taking on a new task or after a PR merges (`git worktree remove <path> && git worktree prune`);
  check `git -C <path> status --short`, merge/PR status, and running processes first so you never
  remove dirty, unmerged, or in-use worktrees.
