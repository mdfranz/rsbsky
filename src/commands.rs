//! Headless subcommands: `log`, `list`, `baseline`, `show`, `posts --list/--json`,
//! `post`, `delete-post`, `like`, `unlike`, and the decision commands
//! (`block`, `unblock`, `follow`, `unfollow`, `keep`). Port of Go `internal/cli`.

use std::collections::HashSet;
use std::io::{BufRead, Write};
use std::path::PathBuf;

use chrono::{DateTime, Duration, Local, Utc};
use serde::Serialize;

use crate::app::App;
use crate::bsky::{self, Profile};
use crate::cli::{CliError, LogArgs, format_post};
use crate::store::{self, AuditEvent, Snapshot};
use crate::termtext::{collapse_ws, find_urls, human_age, sanitize, truncate_width};

/// What the subcommands read from and write to.
pub struct Ctx<'a> {
    pub app: App,
    pub stdin: &'a mut dyn BufRead,
    pub out: &'a mut dyn Write,
    pub stdout_is_tty: bool,
}

impl Ctx<'_> {
    /// Writes an audit event; a failing log is reported but never hides the action's result.
    fn record(&self, mut e: AuditEvent) {
        if e.source.is_empty() {
            e.source = "cli".into();
        }
        if let Err(err) = self.app.audit.log(e) {
            eprintln!("warning: audit log: {err}");
        }
    }

    fn linkify_if_tty(&self, s: &str) -> String {
        let s = sanitize(s);
        if self.stdout_is_tty { linkify(&s) } else { s }
    }
}

/// Wraps URLs and bare domains in OSC 8 hyperlinks so supporting terminals make them clickable.
fn linkify(s: &str) -> String {
    let mut out = String::new();
    let mut pos = 0;
    for l in crate::termtext::find_links(s) {
        out.push_str(&s[pos..l.start]);
        out.push_str(&format!(
            "\x1b]8;;{}\x1b\\{}\x1b]8;;\x1b\\",
            l.target, l.text
        ));
        out.push_str(&s[l.start + l.text.len()..l.end]);
        pos = l.end;
    }
    out.push_str(&s[pos..]);
    out
}

fn normalize_actor(s: &str) -> String {
    s.trim().trim_start_matches('@').to_string()
}

// ------------------------------------------------------------------------------------ log

/// Go's `parseSince`: Go durations plus a `d` suffix for days (`7d`; `2d12h` is not supported).
fn parse_since(s: &str) -> Result<Duration, String> {
    if let Some(days) = s.strip_suffix('d') {
        let n: f64 = days.parse().map_err(|_| format!("bad --since {s:?}"))?;
        return Ok(Duration::milliseconds((n * 24.0 * 3_600_000.0) as i64));
    }
    humantime::parse_duration(s)
        .ok()
        .and_then(|d| Duration::from_std(d).ok())
        .ok_or_else(|| format!("bad --since {s:?} (try 48h or 7d)"))
}

/// Parses a `--since` cutoff as either an RFC 3339 timestamp, a relative day suffix (`7d`,
/// `1.5d`), or a `humantime` duration (`24h`, `30m`).
pub fn parse_since_cutoff(s: &str, now: DateTime<Utc>) -> Result<DateTime<Utc>, String> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Ok(dt.with_timezone(&Utc));
    }
    if let Some(days) = s.strip_suffix('d') {
        let n: f64 = days
            .parse()
            .map_err(|_| format!("bad --since {s:?} (try 24h, 7d, or an RFC 3339 timestamp)"))?;
        if !n.is_finite() || n < 0.0 {
            return Err(format!(
                "bad --since {s:?} (try 24h, 7d, or an RFC 3339 timestamp)"
            ));
        }
        return Ok(now - Duration::milliseconds((n * 24.0 * 3_600_000.0) as i64));
    }
    humantime::parse_duration(s)
        .ok()
        .and_then(|d| Duration::from_std(d).ok())
        .map(|d| now - d)
        .ok_or_else(|| format!("bad --since {s:?} (try 24h, 7d, or an RFC 3339 timestamp)"))
}

/// `rsbsky log`: shows the audit log. Needs no login.
pub fn run_log(
    args: &LogArgs,
    audit_override: Option<&str>,
    out: &mut dyn Write,
) -> Result<(), CliError> {
    let path = match std::env::var("BSKYBAN_AUDIT")
        .ok()
        .filter(|p| !p.is_empty())
        .or_else(|| audit_override.filter(|p| !p.is_empty()).map(String::from))
    {
        Some(p) => PathBuf::from(p),
        None => store::default_audit_path().map_err(CliError::Failure)?,
    };
    let events = store::read_audit(&path).map_err(CliError::Failure)?;
    let cutoff = match args.since.as_deref().filter(|s| !s.is_empty()) {
        Some(s) => Some(Utc::now() - parse_since(s).map_err(CliError::Usage)?),
        None => None,
    };
    let who = args.who.as_deref().unwrap_or("").trim_start_matches('@');
    let action = args.action.as_deref().unwrap_or("");
    let mut shown: Vec<&AuditEvent> = events
        .iter()
        .filter(|e| {
            if let (Some(cut), Ok(t)) = (cutoff, DateTime::parse_from_rfc3339(&e.ts))
                && t.with_timezone(&Utc) < cut
            {
                return false;
            }
            if !action.is_empty() && e.action != action {
                return false;
            }
            who.is_empty() || e.handle.contains(who) || e.did == who
        })
        .collect();
    if args.n > 0 && shown.len() > args.n as usize {
        shown = shown.split_off(shown.len() - args.n as usize);
    }
    for e in shown {
        if args.json {
            if let Ok(s) = serde_json::to_string(e) {
                let _ = writeln!(out, "{}", store::audit::go_json(s));
            }
            continue;
        }
        let ts = match DateTime::parse_from_rfc3339(&e.ts) {
            Ok(t) => t
                .with_timezone(&Local)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string(),
            Err(_) => e.ts.clone(),
        };
        let mut line = format!(
            "{ts}  {:<8} {:<34} {}",
            e.action,
            format!("@{}", e.handle),
            e.source
        );
        if !e.via.is_empty() {
            line.push_str(&format!("  via @{}", e.via));
        }
        if e.dry_run {
            line.push_str("  [dry-run]");
        }
        if !e.ok {
            line.push_str(&format!("  FAILED: {}", e.error));
        }
        if !e.detail.is_empty() {
            line.push_str(&format!("  ({})", e.detail));
        }
        let _ = writeln!(out, "{}", sanitize(&line));
    }
    Ok(())
}

// ----------------------------------------------------------------------------------- list

#[derive(Serialize)]
struct ListLine<'a> {
    #[serde(rename = "createdAt")]
    created_at: &'a str,
    description: &'a str,
    did: &'a str,
    #[serde(rename = "displayName")]
    display_name: &'a str,
    followers: i64,
    following: i64,
    handle: &'a str,
    #[serde(rename = "hasAvatar")]
    has_avatar: bool,
    posts: i64,
    status: &'a str,
}

impl Ctx<'_> {
    pub async fn cmd_list(
        &mut self,
        since: i64,
        all: bool,
        backlog: bool,
        as_json: bool,
    ) -> Result<(), CliError> {
        let list = self.app.followers(since, all, backlog).await?;
        let dids: Vec<String> = list.iter().map(|f| f.did.clone()).collect();
        let profiles = self.app.client.get_profiles(&dids).await?;
        let by_did: std::collections::HashMap<&str, &Profile> =
            profiles.iter().map(|p| (p.did.as_str(), p)).collect();
        for f in &list {
            let p = by_did.get(f.did.as_str()).copied().unwrap_or(f);
            let status = match self.app.state.decision(&p.did) {
                "" => "new",
                d => d,
            };
            if as_json {
                let line = ListLine {
                    created_at: &p.created_at,
                    description: &p.description,
                    did: &p.did,
                    display_name: &p.display_name,
                    followers: p.followers_count,
                    following: p.follows_count,
                    handle: &p.handle,
                    has_avatar: !p.avatar.is_empty(),
                    posts: p.posts_count,
                    status,
                };
                if let Ok(s) = serde_json::to_string(&line) {
                    let _ = writeln!(self.out, "{}", store::audit::go_json(s));
                }
                continue;
            }
            let _ = writeln!(
                self.out,
                "{:<6} {:<32} posts={:<5} followers={:<6} following={:<6} age={:<8} {}",
                status,
                p.handle,
                p.posts_count,
                p.followers_count,
                p.follows_count,
                human_age(p.age()),
                p.did
            );
        }
        Ok(())
    }

    /// Marks every follower without a decision as skipped, so only followers who arrive
    /// afterwards show up by default.
    pub async fn cmd_baseline(&mut self) -> Result<(), CliError> {
        let list = self.app.followers(0, false, false).await?;
        let batch = list
            .iter()
            .map(|f| (f.did.clone(), store::Entry::now(&f.handle, store::SKIPPED)))
            .collect();
        let count = self
            .app
            .state
            .put_missing(batch)
            .map_err(|e| CliError::Failure(e.to_string()))?;
        self.record(AuditEvent {
            action: "baseline".into(),
            ok: true,
            detail: format!("{count} followers marked as old"),
            ..Default::default()
        });
        let _ = writeln!(
            self.out,
            "baselined {count} existing followers; only new ones will show by default (--backlog to revisit)"
        );
        Ok(())
    }

    pub async fn cmd_show(&mut self, who: &str) -> Result<(), CliError> {
        let p = self.app.client.get_profile(&normalize_actor(who)).await?;
        let mut status = self.app.state.decision(&p.did).to_string();
        if !p.viewer.blocking.is_empty() {
            status = "blocked".into();
        }
        if status.is_empty() {
            status = "new".into();
        }
        let bio = self.linkify_if_tty(&p.description);
        let _ = write!(
            self.out,
            "{} (@{})\nDID:       {}\nStatus:    {}\nCreated:   {} ({})\nPosts:     {}\nFollowers: {}\nFollowing: {}\nAvatar:    {}\nURL:       https://bsky.app/profile/{}\n\n{}\n",
            p.display_name,
            p.handle,
            p.did,
            status,
            p.created_at,
            human_age(p.age()),
            p.posts_count,
            p.followers_count,
            p.follows_count,
            !p.avatar.is_empty(),
            p.handle,
            bio
        );
        let posts = match self.app.client.get_recent_posts(&p.did, 5).await {
            Ok(posts) => posts,
            Err(e) => {
                eprintln!("recent posts: {e}");
                return Ok(());
            }
        };
        let _ = write!(self.out, "\nRecent posts:\n");
        if posts.is_empty() {
            let _ = writeln!(self.out, "  (none)");
        }
        for post in &posts {
            let line = self.linkify_if_tty(&format_post(post, Utc::now()));
            let _ = writeln!(self.out, "  {line}");
        }
        Ok(())
    }

    /// Expands `-` into the first whitespace-separated field of each stdin line.
    fn identifiers(&mut self, args: &[String]) -> Result<Vec<String>, CliError> {
        let mut ids = Vec::new();
        for arg in args {
            if arg != "-" {
                ids.push(normalize_actor(arg));
                continue;
            }
            let mut line = String::new();
            loop {
                line.clear();
                match self.stdin.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        if let Some(f) = line.split_whitespace().next() {
                            ids.push(normalize_actor(f));
                        }
                    }
                    Err(e) => return Err(CliError::Failure(e.to_string())),
                }
            }
        }
        Ok(ids)
    }

    /// `block`, `unblock`, `follow`, `unfollow` and `keep` for each identifier.
    pub async fn cmd_act(&mut self, cmd: &str, args: &[String], dry: bool) -> Result<(), CliError> {
        let ids = self.identifiers(args)?;
        if ids.is_empty() {
            return Err(CliError::Usage(format!(
                "{cmd} needs at least one handle or DID"
            )));
        }
        let mut failed = 0;
        for id in &ids {
            if let Err(e) = self.act(cmd, id, dry).await {
                eprintln!("{id}: {e}");
                failed += 1;
            }
        }
        if failed > 0 {
            return Err(CliError::Failure(format!(
                "{failed} of {} failed",
                ids.len()
            )));
        }
        Ok(())
    }

    async fn act(&mut self, cmd: &str, id: &str, dry: bool) -> Result<(), String> {
        let p = match self.app.client.get_profile(id).await {
            Ok(p) => p,
            Err(e) => {
                let e = e.to_string();
                self.record(AuditEvent {
                    action: cmd.into(),
                    handle: id.into(),
                    dry_run: dry,
                    error: e.clone(),
                    ..Default::default()
                });
                return Err(e);
            }
        };
        let mut ev = AuditEvent {
            action: cmd.into(),
            did: p.did.clone(),
            handle: p.handle.clone(),
            dry_run: dry,
            prev: self.app.state.decision(&p.did).to_string(),
            snapshot: Some(Snapshot::of(&p, true)),
            ..Default::default()
        };
        let result = self.act_inner(cmd, &p, dry, &mut ev).await;
        ev.ok = result.is_ok();
        if let Err(e) = &result {
            ev.error = e.clone();
        }
        self.record(ev);
        result
    }

    async fn act_inner(
        &mut self,
        cmd: &str,
        p: &Profile,
        dry: bool,
        ev: &mut AuditEvent,
    ) -> Result<(), String> {
        let prefix = if dry { "[dry-run] would " } else { "" };
        let done_prefix = prefix.replace("would ", "");
        let (client, did, handle) = (&self.app.client, p.did.as_str(), p.handle.as_str());
        let io = |e: std::io::Error| e.to_string();
        match cmd {
            "block" => {
                if !p.viewer.blocking.is_empty() {
                    let _ = writeln!(self.out, "{done_prefix}@{handle} is already blocked");
                    ev.detail = "already blocked".into();
                    ev.record = p.viewer.blocking.clone();
                    if dry {
                        return Ok(());
                    }
                    return self.app.state.set(did, handle, store::BLOCKED).map_err(io);
                }
                let _ = writeln!(self.out, "{prefix}block @{handle} ({did})");
                if dry {
                    return Ok(());
                }
                ev.record = client.block(did).await.map_err(|e| e.to_string())?;
                self.app.state.set(did, handle, store::BLOCKED).map_err(io)
            }
            "keep" => {
                let _ = writeln!(self.out, "{prefix}keep @{handle}");
                if dry {
                    return Ok(());
                }
                self.app.state.set(did, handle, store::KEPT).map_err(io)
            }
            "follow" => {
                if !p.viewer.following.is_empty() {
                    let _ = writeln!(self.out, "{done_prefix}@{handle}: you already follow them");
                    ev.detail = "already following".into();
                    ev.record = p.viewer.following.clone();
                    return Ok(());
                }
                let _ = writeln!(self.out, "{prefix}follow @{handle} ({did})");
                if dry {
                    return Ok(());
                }
                ev.record = client.follow(did).await.map_err(|e| e.to_string())?;
                self.app.state.set(did, handle, store::FOLLOWED).map_err(io)
            }
            "unfollow" => {
                let _ = writeln!(self.out, "{prefix}unfollow @{handle} ({did})");
                ev.record = p.viewer.following.clone();
                if dry {
                    return Ok(());
                }
                if p.viewer.following.is_empty() {
                    ev.detail = "not following".into();
                    return Ok(());
                }
                client
                    .unfollow(&p.viewer.following)
                    .await
                    .map_err(|e| e.to_string())?;
                if self.app.state.decision(did) == store::FOLLOWED {
                    return self.app.state.delete(did).map_err(io);
                }
                Ok(())
            }
            "unblock" => {
                let _ = writeln!(self.out, "{prefix}unblock @{handle} ({did})");
                ev.record = p.viewer.blocking.clone();
                if dry {
                    return Ok(());
                }
                if !p.viewer.blocking.is_empty() {
                    client
                        .unblock(&p.viewer.blocking)
                        .await
                        .map_err(|e| e.to_string())?;
                }
                self.app.state.delete(did).map_err(io)
            }
            _ => Ok(()),
        }
    }

    /// Expands `-` into the first whitespace-separated field of each stdin line, leaving
    /// non-`-` post references verbatim.
    fn post_refs(&mut self, args: &[String]) -> Result<Vec<String>, CliError> {
        let mut refs = Vec::new();
        for arg in args {
            if arg != "-" {
                refs.push(arg.clone());
                continue;
            }
            let mut line = String::new();
            loop {
                line.clear();
                match self.stdin.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        if let Some(f) = line.split_whitespace().next() {
                            refs.push(f.to_string());
                        }
                    }
                    Err(e) => return Err(CliError::Failure(e.to_string())),
                }
            }
        }
        Ok(refs)
    }

    /// Publishes a text post (arguments joined by spaces, or all of stdin when `-`).
    pub async fn cmd_post(&mut self, args: &[String], dry: bool) -> Result<(), CliError> {
        let raw = if args.len() == 1 && args[0] == "-" {
            let mut buf = String::new();
            self.stdin
                .read_to_string(&mut buf)
                .map_err(|e| CliError::Failure(e.to_string()))?;
            buf
        } else {
            args.join(" ")
        };
        let text = raw.trim();
        if text.is_empty() {
            return Err(CliError::Usage("post needs some text".into()));
        }
        bsky::validate_post_text(text).map_err(CliError::Failure)?;
        let mut ev = AuditEvent {
            action: "post".into(),
            did: self.app.client.did.clone(),
            handle: self.app.client.handle.clone(),
            dry_run: dry,
            detail: truncate_width(&collapse_ws(&sanitize(text)), 200),
            ..Default::default()
        };
        if dry {
            ev.ok = true;
            self.record(ev);
            let _ = writeln!(
                self.out,
                "[dry-run] would post ({} characters):\n{}",
                bsky::post_grapheme_count(text),
                sanitize(text)
            );
            return Ok(());
        }
        match self.app.client.post(text, None).await {
            Ok(uri) => {
                ev.ok = true;
                ev.record = uri.clone();
                self.record(ev);
                let _ = writeln!(self.out, "posted {}", bsky::post_url(&uri));
                Ok(())
            }
            Err(e) => {
                let msg = e.to_string();
                ev.error = msg.clone();
                self.record(ev);
                Err(CliError::Failure(msg))
            }
        }
    }

    /// Resolves an `at://` URI, `bsky.app` post link, or bare record key (for your own
    /// posts) into an `at://<did>/app.bsky.feed.post/<rkey>` URI.
    async fn resolve_post(&self, ref_: &str) -> Result<String, String> {
        let r = ref_.trim();
        let (mut actor, rkey) = if let Some(rest) = r.strip_prefix("at://") {
            let parts: Vec<&str> = rest.split('/').collect();
            if parts.len() != 3
                || parts[0].is_empty()
                || parts[1] != bsky::POST_COLLECTION
                || parts[2].is_empty()
            {
                return Err("not a post URI".into());
            }
            (parts[0].to_string(), parts[2])
        } else if let Some(rest) = r.strip_prefix("https://") {
            let parts: Vec<&str> = rest.split('/').collect();
            if parts.len() < 5
                || parts[0] != "bsky.app"
                || parts[1] != "profile"
                || parts[2].is_empty()
                || parts[3] != "post"
                || parts[4].is_empty()
            {
                return Err("not a bsky.app post link".into());
            }
            (parts[2].to_string(), parts[4])
        } else if !r.is_empty() && !r.contains(['/', ':']) {
            (self.app.client.did.clone(), r)
        } else {
            return Err("expected an at:// URI, bsky.app link or record key".into());
        };
        if !actor.starts_with("did:") {
            let p = self
                .app
                .client
                .get_profile(&normalize_actor(&actor))
                .await
                .map_err(|e| e.to_string())?;
            actor = p.did;
        }
        Ok(format!("at://{actor}/{}/{rkey}", bsky::POST_COLLECTION))
    }

    /// Resolves `ref_` and verifies that the post belongs to the logged-in account.
    async fn post_uri(&self, ref_: &str) -> Result<String, String> {
        let uri = self.resolve_post(ref_).await?;
        let prefix = format!("at://{}/", self.app.client.did);
        if !uri.starts_with(&prefix) {
            return Err("that post isn't yours; only your own posts can be deleted".into());
        }
        Ok(uri)
    }

    /// Deletes your own posts given as `at://` URIs, `bsky.app` links, bare record keys,
    /// or `-` (stdin).
    pub async fn cmd_delete_post(&mut self, args: &[String], dry: bool) -> Result<(), CliError> {
        let refs = self.post_refs(args)?;
        if refs.is_empty() {
            return Err(CliError::Usage(
                "delete-post needs at least one post".into(),
            ));
        }
        let mut failed = 0;
        for ref_ in &refs {
            if let Err(e) = self.delete_post(ref_, dry).await {
                eprintln!("{}: {e}", sanitize(ref_));
                failed += 1;
            }
        }
        if failed > 0 {
            return Err(CliError::Failure(format!(
                "{failed} of {} failed",
                refs.len()
            )));
        }
        Ok(())
    }

    async fn delete_post(&mut self, ref_: &str, dry: bool) -> Result<(), String> {
        let mut ev = AuditEvent {
            action: "delete-post".into(),
            did: self.app.client.did.clone(),
            handle: self.app.client.handle.clone(),
            dry_run: dry,
            detail: truncate_width(&sanitize(ref_), 200),
            ..Default::default()
        };
        let result: Result<(), String> = async {
            let uri = self.post_uri(ref_).await?;
            ev.record = uri.clone();
            if dry {
                let _ = writeln!(
                    self.out,
                    "[dry-run] would delete post {}",
                    bsky::post_url(&uri)
                );
                return Ok(());
            }
            self.app
                .client
                .delete_post(&uri)
                .await
                .map_err(|e| e.to_string())?;
            let _ = writeln!(self.out, "deleted post {}", bsky::post_url(&uri));
            Ok(())
        }
        .await;
        ev.ok = result.is_ok();
        if let Err(e) = &result {
            ev.error = e.clone();
        }
        self.record(ev);
        result
    }

    /// Likes or unlikes posts given as `at://` URIs, `bsky.app` links, bare record keys,
    /// or `-` (stdin).
    pub async fn cmd_like(
        &mut self,
        cmd: &str,
        args: &[String],
        dry: bool,
    ) -> Result<(), CliError> {
        let refs = self.post_refs(args)?;
        if refs.is_empty() {
            return Err(CliError::Usage(format!("{cmd} needs at least one post")));
        }
        let mut failed = 0;
        for ref_ in &refs {
            if let Err(e) = self.like_post(cmd, ref_, dry).await {
                eprintln!("{}: {e}", sanitize(ref_));
                failed += 1;
            }
        }
        if failed > 0 {
            return Err(CliError::Failure(format!(
                "{failed} of {} failed",
                refs.len()
            )));
        }
        Ok(())
    }

    async fn like_post(&mut self, cmd: &str, ref_: &str, dry: bool) -> Result<(), String> {
        let mut ev = AuditEvent {
            action: cmd.into(),
            did: self.app.client.did.clone(),
            handle: self.app.client.handle.clone(),
            dry_run: dry,
            detail: truncate_width(&sanitize(ref_), 200),
            ..Default::default()
        };
        let result: Result<(), String> = async {
            let uri = self.resolve_post(ref_).await?;
            let (post, like) = self
                .app
                .client
                .get_post(&uri)
                .await
                .map_err(|e| e.to_string())?;
            let prefix = if dry { "[dry-run] would " } else { "" };
            let url = bsky::post_url(&uri);
            match (cmd, like.is_empty()) {
                ("like", false) => {
                    ev.detail = "already liked".into();
                    ev.record = like;
                    let _ = writeln!(self.out, "already liked {url}");
                    Ok(())
                }
                ("unlike", true) => {
                    ev.detail = "not liked".into();
                    let _ = writeln!(self.out, "you haven't liked {url}");
                    Ok(())
                }
                ("like", true) => {
                    let _ = writeln!(self.out, "{prefix}like {url}");
                    if !dry {
                        ev.record = self
                            .app
                            .client
                            .like(&post)
                            .await
                            .map_err(|e| e.to_string())?;
                    }
                    Ok(())
                }
                _ => {
                    ev.record = like.clone();
                    let _ = writeln!(self.out, "{prefix}unlike {url}");
                    if !dry {
                        self.app
                            .client
                            .unlike(&like)
                            .await
                            .map_err(|e| e.to_string())?;
                    }
                    Ok(())
                }
            }
        }
        .await;
        ev.ok = result.is_ok();
        if let Err(e) = &result {
            ev.error = e.clone();
        }
        self.record(ev);
        result
    }
}

#[derive(Serialize)]
struct OwnPostLine<'a> {
    #[serde(rename = "createdAt")]
    created_at: &'a str,
    rkey: &'a str,
    text: &'a str,
    uri: &'a str,
}

/// Prints up to `n` of your own posts, newest first, with the record key that `delete-post` accepts.
pub async fn posts_list(
    app: &App,
    n: i64,
    as_json: bool,
    out: &mut dyn Write,
    term_width: Option<usize>,
) -> Result<(), bsky::Error> {
    let mut cursor = String::new();
    let mut printed = 0i64;
    while printed < n {
        let limit = (n - printed).clamp(1, 100) as usize;
        let (items, next) = app.client.get_own_posts(&cursor, limit).await?;
        for it in &items {
            if printed >= n {
                break;
            }
            printed += 1;
            let rkey = bsky::rkey(&it.uri);
            if as_json {
                let line = OwnPostLine {
                    created_at: &it.post.created_at,
                    rkey,
                    text: &it.post.text,
                    uri: &it.uri,
                };
                if let Ok(s) = serde_json::to_string(&line) {
                    let _ = writeln!(out, "{}", store::audit::go_json(s));
                }
                continue;
            }
            let mut line = format!("{rkey:<14} {}", format_post(&it.post, Utc::now()));
            if let Some(tw) = term_width {
                line = truncate_width(&line, tw.saturating_sub(1));
            }
            let _ = writeln!(out, "{line}");
        }
        if next.is_empty() || next == cursor {
            break;
        }
        cursor = next;
    }
    Ok(())
}

/// Normalizes `--author` values (trims whitespace and leading `@`), rejects empty entries,
/// and deduplicates while preserving first-seen order.
pub fn normalize_timeline_authors(raw: &[String]) -> Result<Vec<String>, String> {
    let mut out = Vec::with_capacity(raw.len());
    for entry in raw {
        let actor = normalize_actor(entry);
        if actor.is_empty() {
            return Err("--author must not be empty".into());
        }
        if !out.contains(&actor) {
            out.push(actor);
        }
    }
    Ok(out)
}

/// Options for [`timeline_list`].
#[derive(Debug, Clone, Default)]
pub struct TimelineOpts {
    pub authors: Vec<String>,
    pub since: Option<DateTime<Utc>>,
    pub max_items: Option<usize>,
    pub json: bool,
    pub no_reposts: bool,
    pub no_replies: bool,
    pub has_links: bool,
    pub links_only: bool,
}

fn is_bsky_app_url(url: &str) -> bool {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    host.eq_ignore_ascii_case("bsky.app") || host.eq_ignore_ascii_case("www.bsky.app")
}

/// Extracts deduplicated external `(url, title)` pairs from a post's link card, inline URLs,
/// quoted post link card, and quoted post inline URLs (skipping `bsky.app` links).
fn extract_post_links(p: &bsky::Post) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |url: &str, title: &str| {
        if !url.is_empty() && !is_bsky_app_url(url) && seen.insert(url.to_string()) {
            out.push((url.to_string(), title.to_string()));
        }
    };
    if let Some(l) = &p.link {
        push(&l.uri, &l.title);
    }
    for u in find_urls(&p.text) {
        push(&u, "");
    }
    if let Some(l) = &p.quote_link {
        push(&l.uri, &l.title);
    }
    for u in find_urls(&p.quote) {
        push(&u, "");
    }
    out
}

fn item_activity_time(it: &bsky::FeedItem) -> Option<DateTime<Utc>> {
    let ts = if !it.reposted_at.is_empty() {
        it.reposted_at.as_str()
    } else {
        it.post.created_at.as_str()
    };
    DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

#[derive(Serialize)]
struct TimelineAuthor<'a> {
    did: &'a str,
    handle: &'a str,
    #[serde(rename = "displayName", skip_serializing_if = "str::is_empty")]
    display_name: &'a str,
}

#[derive(Serialize)]
struct TimelineReplyTo<'a> {
    #[serde(skip_serializing_if = "str::is_empty")]
    uri: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    handle: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    text: &'a str,
}

#[derive(Serialize)]
struct TimelineQuote<'a> {
    #[serde(skip_serializing_if = "str::is_empty")]
    uri: &'a str,
    text: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    link: Option<TimelineLink<'a>>,
}

#[derive(Serialize)]
struct TimelineLink<'a> {
    uri: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    title: &'a str,
}

#[derive(Serialize)]
struct TimelineLinkHit<'a> {
    url: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    title: &'a str,
    #[serde(rename = "postUrl")]
    post_url: String,
    author: TimelineAuthor<'a>,
    #[serde(rename = "createdAt")]
    created_at: &'a str,
}

#[derive(Serialize)]
struct TimelineStats {
    likes: i64,
    reposts: i64,
    replies: i64,
    quotes: i64,
}

#[derive(Serialize)]
struct TimelineLine<'a> {
    uri: &'a str,
    cid: &'a str,
    url: String,
    #[serde(rename = "createdAt")]
    created_at: &'a str,
    author: TimelineAuthor<'a>,
    text: &'a str,
    #[serde(rename = "repostedBy", skip_serializing_if = "str::is_empty")]
    reposted_by: &'a str,
    #[serde(rename = "repostedAt", skip_serializing_if = "str::is_empty")]
    reposted_at: &'a str,
    #[serde(rename = "replyTo", skip_serializing_if = "Option::is_none")]
    reply_to: Option<TimelineReplyTo<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    quote: Option<TimelineQuote<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    link: Option<TimelineLink<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    links: Vec<String>,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    images: &'a [String],
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    attachments: &'a [String],
    stats: TimelineStats,
}

#[derive(Clone, Copy)]
enum FeedSource<'a> {
    Home,
    Author(&'a str),
}

async fn fetch_timeline_page(
    client: &bsky::Client,
    source: FeedSource<'_>,
    cursor: &str,
    limit: usize,
) -> Result<(Vec<bsky::FeedItem>, String), bsky::Error> {
    match source {
        FeedSource::Home => client.get_timeline(cursor, limit).await,
        FeedSource::Author(actor) => client.get_author_feed(actor, cursor, limit).await,
    }
}

fn emit_timeline_item(
    it: &bsky::FeedItem,
    opts: &TimelineOpts,
    now: DateTime<Utc>,
    out: &mut dyn Write,
    term_width: Option<usize>,
) {
    if opts.json {
        let line = TimelineLine {
            uri: &it.uri,
            cid: &it.cid,
            url: it.post_url(),
            created_at: &it.post.created_at,
            author: TimelineAuthor {
                did: &it.author.did,
                handle: &it.author.handle,
                display_name: &it.author.display_name,
            },
            text: &it.post.text,
            reposted_by: &it.by,
            reposted_at: &it.reposted_at,
            reply_to: it.post.reply.then_some(TimelineReplyTo {
                uri: &it.parent.uri,
                handle: &it.post.parent_handle,
                text: &it.post.parent_text,
            }),
            quote: (!it.post.quote.is_empty()).then_some(TimelineQuote {
                uri: &it.post.quote_uri,
                text: &it.post.quote,
                link: it.post.quote_link.as_ref().map(|l| TimelineLink {
                    uri: &l.uri,
                    title: &l.title,
                }),
            }),
            link: it.post.link.as_ref().map(|l| TimelineLink {
                uri: &l.uri,
                title: &l.title,
            }),
            links: extract_post_links(&it.post)
                .into_iter()
                .map(|(url, _)| url)
                .collect(),
            images: &it.post.images,
            attachments: &it.post.attach,
            stats: TimelineStats {
                likes: it.stats.likes,
                reposts: it.stats.reposts,
                replies: it.stats.replies,
                quotes: it.stats.quotes,
            },
        };
        if let Ok(s) = serde_json::to_string(&line) {
            let _ = writeln!(out, "{s}");
        }
    } else {
        let handle = sanitize(&it.author.handle);
        let who = if it.by.is_empty() {
            format!("@{handle}")
        } else {
            format!("@{handle} (reposted by @{})", sanitize(&it.by))
        };
        let mut body = format_post(&it.post, now);
        if !it.post.quote.is_empty() {
            body.push_str(&format!("  ▎ {}", collapse_ws(&sanitize(&it.post.quote))));
        }
        let mut line = format!("{who:<34} {body}");
        if let Some(tw) = term_width {
            line = truncate_width(&line, tw.saturating_sub(1));
        }
        let _ = writeln!(out, "{line}");
    }
}

fn emit_link_hits(
    it: &bsky::FeedItem,
    opts: &TimelineOpts,
    seen_urls: &mut HashSet<String>,
    emitted: &mut usize,
    out: &mut dyn Write,
) -> bool {
    for (url, title) in extract_post_links(&it.post) {
        if !seen_urls.insert(url.clone()) {
            continue;
        }
        if opts.max_items.is_some_and(|max| *emitted >= max) {
            return false;
        }
        if opts.json {
            let hit = TimelineLinkHit {
                url: &url,
                title: &title,
                post_url: it.post_url(),
                author: TimelineAuthor {
                    did: &it.author.did,
                    handle: &it.author.handle,
                    display_name: &it.author.display_name,
                },
                created_at: &it.post.created_at,
            };
            if let Ok(s) = serde_json::to_string(&hit) {
                let _ = writeln!(out, "{s}");
            }
        } else {
            let _ = writeln!(out, "{}", sanitize(&url));
        }
        *emitted += 1;
        if opts.max_items.is_some_and(|max| *emitted >= max) {
            return false;
        }
    }
    true
}

async fn collect_timeline_source(
    client: &bsky::Client,
    source: FeedSource<'_>,
    opts: &TimelineOpts,
    mut on_item: impl FnMut(bsky::FeedItem) -> bool,
) -> Result<(), bsky::Error> {
    if opts.max_items == Some(0) {
        return Ok(());
    }
    let want_links = opts.has_links || opts.links_only;
    let mut cursor = String::new();
    let mut collected = 0usize;
    loop {
        let limit = if !opts.no_reposts && !opts.no_replies && !want_links && opts.since.is_none() {
            match opts.max_items {
                Some(max) => (max - collected).clamp(1, 100),
                None => 100,
            }
        } else {
            100
        };
        let (items, next) = fetch_timeline_page(client, source, &cursor, limit).await?;
        let tail_ts = items.iter().rev().find_map(item_activity_time);
        let empty = items.is_empty();
        for it in items {
            if opts.no_reposts && !it.by.is_empty() {
                continue;
            }
            if opts.no_replies && it.post.reply {
                continue;
            }
            if opts
                .since
                .is_some_and(|cut| item_activity_time(&it).is_some_and(|t| t < cut))
            {
                continue;
            }
            if want_links && extract_post_links(&it.post).is_empty() {
                continue;
            }
            collected += 1;
            if !on_item(it) {
                return Ok(());
            }
        }
        if next.is_empty() || next == cursor || empty {
            break;
        }
        if let Some(cut) = opts.since
            && let Some(last_ts) = tail_ts
            && last_ts < cut
        {
            break;
        }
        cursor = next;
    }
    Ok(())
}

/// Prints posts from your home timeline (Following) or specific accounts (`--author`), newest
/// first.
pub async fn timeline_list(
    app: &App,
    opts: &TimelineOpts,
    now: DateTime<Utc>,
    out: &mut dyn Write,
    term_width: Option<usize>,
) -> Result<(), bsky::Error> {
    if opts.max_items == Some(0) {
        return Ok(());
    }
    let mut emitted = 0usize;
    let mut seen_urls = HashSet::new();
    let mut emit = |it: &bsky::FeedItem| -> bool {
        if opts.links_only {
            emit_link_hits(it, opts, &mut seen_urls, &mut emitted, out)
        } else {
            emit_timeline_item(it, opts, now, out, term_width);
            emitted += 1;
            opts.max_items.is_none_or(|max| emitted < max)
        }
    };
    match opts.authors.as_slice() {
        [] => collect_timeline_source(&app.client, FeedSource::Home, opts, |it| emit(&it)).await,
        [author] => {
            collect_timeline_source(&app.client, FeedSource::Author(author), opts, |it| {
                emit(&it)
            })
            .await
        }
        authors => {
            let mut all = Vec::new();
            for author in authors {
                let mut per_author = 0usize;
                collect_timeline_source(&app.client, FeedSource::Author(author), opts, |it| {
                    all.push(it);
                    per_author += 1;
                    opts.links_only || opts.max_items.is_none_or(|max| per_author < max)
                })
                .await?;
            }
            all.sort_by_key(|a| std::cmp::Reverse(item_activity_time(a)));
            if !opts.links_only
                && let Some(max) = opts.max_items
            {
                all.truncate(max);
            }
            for it in &all {
                if !emit(it) {
                    break;
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bsky::Client;
    use crate::store::{Audit, State};

    fn test_ctx<'a>(stdin: &'a mut dyn BufRead, out: &'a mut dyn Write) -> Ctx<'a> {
        let mut client = Client::new("http://127.0.0.1:1");
        client.did = "did:me".into();
        client.handle = "me.test".into();
        let dir = tempfile::tempdir().unwrap().keep();
        let app = App {
            client,
            state: State::new(dir.join("state.json")),
            audit: Audit::new(dir.join("audit.jsonl")),
        };
        Ctx {
            app,
            stdin,
            out,
            stdout_is_tty: false,
        }
    }

    #[tokio::test]
    async fn resolve_post_and_own_post_validation() {
        let mut input = std::io::empty();
        let mut out = Vec::new();
        let ctx = test_ctx(&mut input, &mut out);

        assert_eq!(
            ctx.resolve_post("at://did:me/app.bsky.feed.post/abc")
                .await
                .unwrap(),
            "at://did:me/app.bsky.feed.post/abc"
        );
        assert_eq!(
            ctx.resolve_post("https://bsky.app/profile/did:other/post/xyz")
                .await
                .unwrap(),
            "at://did:other/app.bsky.feed.post/xyz"
        );
        assert_eq!(
            ctx.resolve_post("barekey").await.unwrap(),
            "at://did:me/app.bsky.feed.post/barekey"
        );
        assert_eq!(
            ctx.resolve_post("at://did:me/app.bsky.graph.block/abc")
                .await
                .unwrap_err(),
            "not a post URI"
        );
        assert_eq!(
            ctx.resolve_post("https://example.com/profile/did:me/post/abc")
                .await
                .unwrap_err(),
            "not a bsky.app post link"
        );
        assert_eq!(
            ctx.resolve_post("http://bad/url").await.unwrap_err(),
            "expected an at:// URI, bsky.app link or record key"
        );

        assert_eq!(
            ctx.post_uri("barekey").await.unwrap(),
            "at://did:me/app.bsky.feed.post/barekey"
        );
        assert_eq!(
            ctx.post_uri("at://did:other/app.bsky.feed.post/xyz")
                .await
                .unwrap_err(),
            "that post isn't yours; only your own posts can be deleted"
        );
    }

    #[test]
    fn parse_since_cutoff_cases() {
        let now = DateTime::parse_from_rfc3339("2027-01-01T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            parse_since_cutoff("24h", now).unwrap(),
            DateTime::parse_from_rfc3339("2026-12-31T12:00:00Z")
                .unwrap()
                .with_timezone(&Utc)
        );
        assert_eq!(
            parse_since_cutoff("30m", now).unwrap(),
            DateTime::parse_from_rfc3339("2027-01-01T11:30:00Z")
                .unwrap()
                .with_timezone(&Utc)
        );
        assert_eq!(
            parse_since_cutoff("7d", now).unwrap(),
            DateTime::parse_from_rfc3339("2026-12-25T12:00:00Z")
                .unwrap()
                .with_timezone(&Utc)
        );
        assert_eq!(
            parse_since_cutoff("1.5d", now).unwrap(),
            DateTime::parse_from_rfc3339("2026-12-31T00:00:00Z")
                .unwrap()
                .with_timezone(&Utc)
        );
        assert_eq!(
            parse_since_cutoff("2026-12-30T05:00:00+02:00", now).unwrap(),
            DateTime::parse_from_rfc3339("2026-12-30T03:00:00Z")
                .unwrap()
                .with_timezone(&Utc)
        );
        assert_eq!(
            parse_since_cutoff("2026-12-30T03:00:00Z", now).unwrap(),
            DateTime::parse_from_rfc3339("2026-12-30T03:00:00Z")
                .unwrap()
                .with_timezone(&Utc)
        );
        for bad in ["", "nope", "-5d", "NaNd", "infd"] {
            assert!(
                parse_since_cutoff(bad, now).is_err(),
                "expected error for {bad:?}"
            );
        }
    }

    #[test]
    fn item_activity_time_prefers_reposted_at() {
        let mut it = bsky::FeedItem::default();
        it.post.created_at = "2026-01-01T00:00:00Z".into();
        assert_eq!(
            item_activity_time(&it).unwrap(),
            DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
                .unwrap()
                .with_timezone(&Utc)
        );
        it.reposted_at = "2027-01-01T11:55:00Z".into();
        assert_eq!(
            item_activity_time(&it).unwrap(),
            DateTime::parse_from_rfc3339("2027-01-01T11:55:00Z")
                .unwrap()
                .with_timezone(&Utc)
        );
        it.reposted_at = "not-a-timestamp".into();
        assert!(item_activity_time(&it).is_none());
    }

    #[test]
    fn normalize_timeline_authors_trims_dedups_and_rejects_empty() {
        assert_eq!(
            normalize_timeline_authors(&[]).unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(
            normalize_timeline_authors(&[
                " @alice.test ".into(),
                "bob.test".into(),
                "alice.test".into(),
                "did:plc:123".into(),
            ])
            .unwrap(),
            vec!["alice.test", "bob.test", "did:plc:123"]
        );
        for bad in ["", "   ", "@", " @ "] {
            assert!(
                normalize_timeline_authors(&[bad.into()]).is_err(),
                "expected error for {bad:?}"
            );
        }
    }

    #[test]
    fn extract_post_links_dedups_keeps_titles_and_skips_bsky_app() {
        let p = bsky::Post {
            text: "read https://example.com/a and https://bsky.app/profile/x/post/1 and https://example.com/card".into(),
            link: Some(bsky::LinkCard {
                uri: "https://example.com/card".into(),
                title: "Card Title".into(),
            }),
            quote: "@q.test: also https://example.com/a and https://www.bsky.app/foo and https://example.com/q".into(),
            quote_link: Some(bsky::LinkCard {
                uri: "https://example.com/qcard".into(),
                title: "Quoted Card".into(),
            }),
            ..Default::default()
        };
        assert_eq!(
            extract_post_links(&p),
            vec![
                ("https://example.com/card".into(), "Card Title".into()),
                ("https://example.com/a".into(), "".into()),
                ("https://example.com/qcard".into(), "Quoted Card".into()),
                ("https://example.com/q".into(), "".into()),
            ]
        );
    }
}
