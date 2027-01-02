//! Composing and replying to posts, sharing (quote post / plain repost), liking/unliking,
//! and deleting your own posts.
//!
//! Port of Go `internal/tui/compose.go`. Remote API calls live in [`run_post`],
//! [`run_repost`], [`run_like`], and [`run_delete_post`]; state transitions and audit
//! effects live in [`FeedApp`].

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use unicode_segmentation::UnicodeSegmentation;

use super::feed::{Effect, FeedApp, Now, TabId};
use crate::bsky::{
    Client, FeedItem, PostOptions, PostRef, ReplyRef, post_grapheme_count, post_url,
};
use crate::store::AuditEvent;
use crate::termtext::{collapse_ws, sanitize, strip_ansi, truncate_width};

/// Single-line UTF-8 / extended-grapheme-safe text input for composing posts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ComposeInput {
    pub value: String,
    /// Byte offset into `value`, always kept on an extended grapheme boundary.
    pub cursor: usize,
}

impl ComposeInput {
    pub fn clear(&mut self) {
        self.value.clear();
        self.cursor = 0;
    }

    pub fn set_value(&mut self, value: impl Into<String>) {
        self.value = value.into();
        self.cursor = self.value.len();
    }

    pub fn grapheme_count(&self) -> usize {
        post_grapheme_count(&self.value)
    }

    pub fn insert_char(&mut self, c: char) {
        self.value.insert(self.cursor, c);
        self.cursor += c.len_utf8();
    }

    /// Inserts pasted text at the cursor, flattening line breaks and tabs to spaces and
    /// stripping ANSI escapes and other control characters.
    pub fn insert_str(&mut self, s: &str) {
        let stripped = strip_ansi(s);
        let mut out = String::with_capacity(stripped.len());
        let mut chars = stripped.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    out.push(' ');
                }
                '\n' | '\t' => out.push(' '),
                c if c.is_control() => {}
                c => out.push(c),
            }
        }
        if !out.is_empty() {
            self.value.insert_str(self.cursor, &out);
            self.cursor += out.len();
        }
    }

    fn prev_boundary(&self) -> usize {
        self.value[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(i, _)| i)
    }

    fn next_boundary(&self) -> usize {
        self.value[self.cursor..]
            .grapheme_indices(true)
            .nth(1)
            .map_or(self.value.len(), |(i, _)| self.cursor + i)
    }

    pub fn move_left(&mut self) {
        self.cursor = self.prev_boundary();
    }

    pub fn move_right(&mut self) {
        self.cursor = self.next_boundary();
    }

    pub fn move_home(&mut self) {
        self.cursor = 0;
    }

    pub fn move_end(&mut self) {
        self.cursor = self.value.len();
    }

    pub fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let prev = self.prev_boundary();
        self.value.drain(prev..self.cursor);
        self.cursor = prev;
    }

    pub fn delete(&mut self) {
        if self.cursor >= self.value.len() {
            return;
        }
        let next = self.next_boundary();
        self.value.drain(self.cursor..next);
    }

    pub fn delete_to_start(&mut self) {
        self.value.drain(..self.cursor);
        self.cursor = 0;
    }

    pub fn delete_to_end(&mut self) {
        self.value.truncate(self.cursor);
    }

    pub fn delete_word_back(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let mut cut = self.cursor;
        // Skip trailing whitespace before the word, then delete the word itself.
        for (i, g) in self.value[..self.cursor].grapheme_indices(true).rev() {
            if g.trim().is_empty() {
                cut = i;
            } else {
                break;
            }
        }
        for (i, g) in self.value[..cut].grapheme_indices(true).rev() {
            if g.trim().is_empty() {
                break;
            }
            cut = i;
        }
        self.value.drain(cut..self.cursor);
        self.cursor = cut;
    }

    /// Processes an editing key event. Returns `true` when handled.
    pub fn on_key(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Left if !ctrl && !alt => self.move_left(),
            KeyCode::Right if !ctrl && !alt => self.move_right(),
            KeyCode::Home => self.move_home(),
            KeyCode::End => self.move_end(),
            KeyCode::Backspace => self.backspace(),
            KeyCode::Delete => self.delete(),
            KeyCode::Char('a') if ctrl => self.move_home(),
            KeyCode::Char('e') if ctrl => self.move_end(),
            KeyCode::Char('u') if ctrl => self.delete_to_start(),
            KeyCode::Char('k') if ctrl => self.delete_to_end(),
            KeyCode::Char('w') if ctrl => self.delete_word_back(),
            KeyCode::Char(c) if !ctrl && !alt => self.insert_char(c),
            _ => return false,
        }
        true
    }
}

/// Outcome of publishing a post, reply, quote post, or plain repost.
#[derive(Debug, Clone, PartialEq)]
pub struct PostedMsg {
    pub text: String,
    pub uri: String,
    pub reply: Option<ReplyRef>,
    pub quote: Option<PostRef>,
    pub repost: bool,
    pub err: Option<String>,
}

/// Outcome of liking or unliking a post.
#[derive(Debug, Clone, PartialEq)]
pub struct LikedMsg {
    pub item: FeedItem,
    /// Like record URI now in place (empty after an unlike).
    pub like: String,
    pub unlike: bool,
    pub err: Option<String>,
}

/// Outcome of deleting one of your own posts.
#[derive(Debug, Clone, PartialEq)]
pub struct DeletedMsg {
    pub item: FeedItem,
    pub err: Option<String>,
}

/// Publishes a post (with optional reply/quote references). Never touches local state.
pub async fn run_post(
    c: &Client,
    text: String,
    reply: Option<ReplyRef>,
    quote: Option<PostRef>,
) -> PostedMsg {
    match c
        .post_with(
            &text,
            PostOptions {
                reply: reply.clone(),
                quote: quote.clone(),
            },
        )
        .await
    {
        Ok(uri) => PostedMsg {
            text,
            uri,
            reply,
            quote,
            repost: false,
            err: None,
        },
        Err(e) => PostedMsg {
            text,
            uri: String::new(),
            reply,
            quote,
            repost: false,
            err: Some(e.to_string()),
        },
    }
}

/// Creates a plain repost record without a comment. Never touches local state.
pub async fn run_repost(c: &Client, quote: PostRef) -> PostedMsg {
    match c.repost(&quote).await {
        Ok(uri) => PostedMsg {
            text: String::new(),
            uri,
            reply: None,
            quote: Some(quote),
            repost: true,
            err: None,
        },
        Err(e) => PostedMsg {
            text: String::new(),
            uri: String::new(),
            reply: None,
            quote: Some(quote),
            repost: true,
            err: Some(e.to_string()),
        },
    }
}

/// Likes `item`, or unlikes it if `item.like` is already set.
pub async fn run_like(c: &Client, item: FeedItem) -> LikedMsg {
    if !item.like.is_empty() {
        let err = c.unlike(&item.like).await.err().map(|e| e.to_string());
        return LikedMsg {
            item,
            like: String::new(),
            unlike: true,
            err,
        };
    }
    match c.like(&item.ref_()).await {
        Ok(uri) => LikedMsg {
            item,
            like: uri,
            unlike: false,
            err: None,
        },
        Err(e) => LikedMsg {
            item,
            like: String::new(),
            unlike: false,
            err: Some(e.to_string()),
        },
    }
}

/// Deletes one of your own posts by URI.
pub async fn run_delete_post(c: &Client, item: FeedItem) -> DeletedMsg {
    let err = c.delete_post(&item.uri).await.err().map(|e| e.to_string());
    DeletedMsg { item, err }
}

impl FeedApp {
    /// Opens the composer for a new post, reply, or share (quote / repost).
    pub(super) fn start_compose(&mut self, reply_to: Option<FeedItem>, quoting: Option<FeedItem>) {
        self.composing = true;
        self.reply_to = reply_to;
        self.quoting = quoting;
        self.clear_status();
        self.err = None;
        self.input.clear();
    }

    /// Handles keys while the composer is open: `Enter` publishes, `Esc` cancels.
    pub(super) fn compose_key(&mut self, key: KeyEvent, now: Now) -> Vec<Effect> {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            if self.busy {
                self.quitting = true;
                self.set_sticky_status("finishing action before quitting…");
                return Vec::new();
            }
            return vec![Effect::Quit];
        }
        if self.busy {
            return Vec::new();
        }
        match key.code {
            KeyCode::Esc => {
                self.composing = false;
                self.reply_to = None;
                self.quoting = None;
                self.err = None;
                self.flush_pending_if_ready(now)
            }
            KeyCode::Enter => {
                let text = self.input.value.trim().to_string();
                if text.is_empty()
                    && let Some(q) = &self.quoting
                {
                    if !q.repost.is_empty() || self.reposted.contains(&q.uri) {
                        self.composing = false;
                        self.quoting = None;
                        self.err = None;
                        let effects = self.flush_pending_if_ready(now);
                        self.set_status("you already reposted this post", now);
                        return effects;
                    }
                    let quote = q.ref_();
                    self.busy = true;
                    self.err = None;
                    return vec![Effect::Repost { quote }];
                }
                if text.is_empty() {
                    return Vec::new();
                }
                if let Err(e) = crate::bsky::validate_post_text(&text) {
                    self.err = Some(e);
                    return Vec::new();
                }
                let reply = self.reply_to.as_ref().map(FeedItem::reply_to);
                let quote = self.quoting.as_ref().map(FeedItem::ref_);
                self.busy = true;
                self.err = None;
                vec![Effect::Post { text, reply, quote }]
            }
            _ => {
                self.input.on_key(key);
                self.err = None;
                Vec::new()
            }
        }
    }

    /// Records the outcome of a finished post, reply, quote post, or plain repost.
    pub fn apply_posted(&mut self, msg: PostedMsg, now: Now) -> Vec<Effect> {
        self.busy = false;
        let mut ev = AuditEvent {
            action: "post".into(),
            did: self.me_did.clone(),
            handle: self.me_handle.clone(),
            source: "tui:following".into(),
            ok: msg.err.is_none(),
            record: msg.uri.clone(),
            detail: truncate_width(&collapse_ws(&sanitize(&msg.text)), 200),
            ..Default::default()
        };
        if msg.repost {
            ev.action = "repost".into();
            ev.detail = msg
                .quote
                .as_ref()
                .map(|q| q.uri.clone())
                .unwrap_or_default();
        } else if let Some(q) = &msg.quote {
            ev.via = format!("quote of {}", q.uri);
        } else if let Some(r) = &msg.reply {
            ev.via = format!("reply to {}", r.parent.uri);
        }
        if let Some(err) = &msg.err {
            ev.error = err.clone();
            self.err = Some(err.clone());
            self.cancel_quit(); // keep composing and preserve the draft text
            return vec![Effect::Audit(Box::new(ev))];
        }
        if msg.repost
            && let Some(q) = &msg.quote
        {
            self.reposted.insert(q.uri.clone());
        }
        self.composing = false;
        self.reply_to = None;
        self.quoting = None;
        self.input.clear();
        let mut effects = vec![Effect::Audit(Box::new(ev))];
        if self.quitting && self.err.is_none() {
            effects.push(Effect::Quit);
            return effects;
        }
        self.quitting = false;
        effects.extend(self.start_check(true));
        self.set_status(
            if msg.repost {
                "reposted".into()
            } else {
                format!("posted {}", post_url(&msg.uri))
            },
            now,
        );
        effects
    }

    /// `h`: likes the selected post, or removes your like if already liked.
    pub(super) fn like_key(&mut self) -> Vec<Effect> {
        let Some(it) = self.selected().filter(|it| !it.uri.is_empty()) else {
            return Vec::new();
        };
        self.busy = true;
        self.err = None;
        self.clear_status();
        vec![Effect::Like(Box::new(it))]
    }

    /// Records the outcome of a like or unlike and updates every cached copy of the post.
    pub fn apply_liked(&mut self, msg: LikedMsg, now: Now) -> Vec<Effect> {
        self.busy = false;
        let it = &msg.item;
        let mut ev = AuditEvent {
            action: if msg.unlike { "unlike" } else { "like" }.into(),
            did: self.me_did.clone(),
            handle: self.me_handle.clone(),
            source: "tui:following".into(),
            ok: msg.err.is_none(),
            record: if msg.unlike {
                it.like.clone()
            } else {
                msg.like.clone()
            },
            detail: it.uri.clone(),
            via: format!("@{}", it.author.handle),
            ..Default::default()
        };
        if let Some(err) = &msg.err {
            ev.error = err.clone();
            self.err = Some(err.clone());
            self.cancel_quit();
            let mut effects = vec![Effect::Audit(Box::new(ev))];
            effects.extend(self.flush_pending_if_ready(now));
            return effects;
        }
        let set_like = |x: &mut FeedItem| {
            if x.like.is_empty() && !msg.like.is_empty() {
                x.stats.likes += 1;
            } else if !x.like.is_empty() && msg.like.is_empty() && x.stats.likes > 0 {
                x.stats.likes -= 1;
            }
            x.like = msg.like.clone();
        };
        if let Some(ctxs) = &mut self.ctxs {
            for rc in ctxs.values_mut() {
                if rc.item.uri == it.uri {
                    set_like(&mut rc.item);
                }
            }
        }
        for x in self.items.iter_mut().chain(self.new_posts.iter_mut()) {
            if x.uri == it.uri {
                set_like(x);
            }
        }
        if msg.unlike {
            self.like_pulses.remove(&it.uri);
        } else if self.motion && self.theme.color {
            self.like_pulses.insert(it.uri.clone(), now.mono);
        }
        let status = if msg.unlike {
            "removed your like"
        } else {
            "liked"
        };
        let mut effects = vec![Effect::Audit(Box::new(ev))];
        if self.quitting {
            self.set_status(status, now);
            effects.push(Effect::Quit);
            return effects;
        }
        effects.extend(self.flush_pending_if_ready(now));
        self.set_status(status, now);
        effects.extend(self.schedule_anim());
        effects
    }

    /// The selected timeline post when it belongs to the logged-in account.
    pub fn own_item(&self) -> Option<FeedItem> {
        if self.active() != TabId::Following {
            return None;
        }
        let it = self.items.get(self.cur)?;
        (it.author.did == self.me_did && !it.uri.is_empty()).then(|| it.clone())
    }

    /// `d`: deletes your own selected post after a second press.
    pub(super) fn delete_key(&mut self, confirm: &str, now: Now) -> Vec<Effect> {
        let Some(it) = self.own_item() else {
            if self.active() == TabId::Following && self.has_timeline {
                self.set_status("you can only delete your own posts", now);
            }
            return Vec::new();
        };
        let want = format!("del:{}", it.uri);
        if confirm != want {
            self.confirm = want;
            self.set_sticky_status("Press d again to delete this post.");
            return Vec::new();
        }
        self.busy = true;
        self.err = None;
        self.clear_status();
        vec![Effect::DeletePost(Box::new(it))]
    }

    /// Records a deletion and removes the post from the displayed and pending lists.
    pub fn apply_deleted(&mut self, msg: DeletedMsg, now: Now) -> Vec<Effect> {
        self.busy = false;
        let it = &msg.item;
        let mut ev = AuditEvent {
            action: "delete-post".into(),
            did: self.me_did.clone(),
            handle: self.me_handle.clone(),
            source: "tui:following".into(),
            ok: msg.err.is_none(),
            record: it.uri.clone(),
            detail: truncate_width(&collapse_ws(&sanitize(&it.post.text)), 200),
            ..Default::default()
        };
        if let Some(err) = &msg.err {
            ev.error = err.clone();
            self.err = Some(err.clone());
            self.cancel_quit();
            let mut effects = vec![Effect::Audit(Box::new(ev))];
            effects.extend(self.flush_pending_if_ready(now));
            return effects;
        }
        let removed_before = self
            .items
            .iter()
            .take(self.cur)
            .filter(|x| x.uri == it.uri)
            .count();
        self.items.retain(|x| x.uri != it.uri);
        self.new_posts.retain(|x| x.uri != it.uri);
        let prefix = format!("{}|", it.uri);
        self.fresh.retain(|k, _| !k.starts_with(&prefix));
        self.like_pulses.remove(&it.uri);
        self.cur = self
            .cur
            .saturating_sub(removed_before)
            .min(self.items.len().saturating_sub(1));
        if self.items.is_empty() {
            self.in_post = false;
        }
        self.list_top = self.list_top.min(self.cur);
        self.scroll = 0;
        self.ensure_visible(now);
        let mut effects = vec![Effect::Audit(Box::new(ev))];
        if self.quitting {
            self.set_status("deleted post", now);
            effects.push(Effect::Quit);
            return effects;
        }
        effects.extend(self.flush_pending_if_ready(now));
        self.set_status("deleted post", now);
        effects.extend(self.prefetch(now));
        effects
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::time::Duration;

    use super::*;
    use crate::app::RepostCtx;
    use crate::bsky::{Post, PostStats, Profile};
    use crate::store::State;
    use crate::tui::feed::{CheckOutcome, Mode, Msg};
    use crate::tui::theme::Theme;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn make_item(rkey: &str, did: &str, handle: &str, text: &str) -> FeedItem {
        FeedItem {
            uri: format!("at://{did}/app.bsky.feed.post/{rkey}"),
            cid: format!("cid-{rkey}"),
            author: Profile {
                did: did.into(),
                handle: handle.into(),
                ..Default::default()
            },
            post: Post {
                text: text.into(),
                created_at: "2026-01-01T00:00:00Z".into(),
                ..Default::default()
            },
            stats: PostStats {
                likes: 2,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn app() -> (tempfile::TempDir, FeedApp) {
        let dir = tempfile::tempdir().unwrap();
        let mut a = FeedApp::new_feed(
            Theme::named("dark", true, true),
            Duration::from_secs(30),
            false,
            "did:me",
            "me.test",
            State::new(dir.path().join("state.json")),
        );
        a.follow_loading = false;
        a.loading = false;
        a.width = 100;
        a.height = 30;
        a.items = vec![
            make_item("p1", "did:a", "a.test", "hello world"),
            make_item("p2", "did:me", "me.test", "my own post"),
        ];
        (dir, a)
    }

    fn audits(eff: &[Effect]) -> Vec<&AuditEvent> {
        eff.iter()
            .filter_map(|e| match e {
                Effect::Audit(ev) => Some(ev.as_ref()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn compose_input_handles_graphemes_and_editing_keys() {
        let mut input = ComposeInput::default();
        for c in "a 👨‍👩‍👧‍👦 b".chars() {
            assert!(input.on_key(key(KeyCode::Char(c))));
        }
        assert_eq!(input.grapheme_count(), 5);
        input.on_key(key(KeyCode::Left)); // before 'b'
        input.on_key(key(KeyCode::Left)); // before ' '
        input.on_key(key(KeyCode::Backspace)); // removes entire ZWJ emoji
        assert_eq!(input.value, "a  b");
        input.on_key(ctrl('a'));
        input.on_key(key(KeyCode::Delete));
        assert_eq!(input.value, "  b");
        input.on_key(ctrl('e'));
        input.on_key(ctrl('w'));
        assert_eq!(input.value, "  ");
        input.on_key(ctrl('w'));
        assert_eq!(input.value, "");
        input.set_value("one two");
        input.move_left();
        input.move_left();
        input.on_key(ctrl('k'));
        assert_eq!(input.value, "one t");
        input.on_key(ctrl('u'));
        assert_eq!(input.value, "");
    }

    #[test]
    fn new_post_validates_retains_draft_on_failure_and_audits_success() {
        let (_dir, mut a) = app();
        let now = Now::current();
        assert!(a.on_key(key(KeyCode::Char('n')), now).is_empty());
        assert!(a.composing && a.reply_to.is_none() && a.quoting.is_none());

        // Blank Enter is a no-op.
        assert!(a.on_key(key(KeyCode::Enter), now).is_empty());
        assert!(a.composing && !a.busy);

        // Over-length post sets error and keeps draft.
        a.input.set_value("x".repeat(301));
        assert!(a.on_key(key(KeyCode::Enter), now).is_empty());
        assert!(a.err.as_deref().unwrap().contains("301 characters"));
        assert_eq!(a.input.grapheme_count(), 301);

        // Valid post emits Effect::Post.
        a.input.set_value("hi there");
        let eff = a.on_key(key(KeyCode::Enter), now);
        assert!(a.busy);
        assert!(matches!(
            eff.as_slice(),
            [Effect::Post { text, reply: None, quote: None }] if text == "hi there"
        ));

        // Failure keeps composing and preserves draft, cancelling deferred quit.
        let eff = a.on_key(ctrl('c'), now);
        assert!(eff.is_empty() && a.quitting);
        let eff = a.on_msg(
            Msg::Posted(Box::new(PostedMsg {
                text: "hi there".into(),
                uri: String::new(),
                reply: None,
                quote: None,
                repost: false,
                err: Some("network down".into()),
            })),
            now,
        );
        assert!(!a.busy && a.composing && !a.quitting);
        assert_eq!(a.input.value, "hi there");
        assert_eq!(a.err.as_deref(), Some("network down"));
        assert!(!audits(&eff)[0].ok);

        // Success clears composer, audits post, and starts a manual refresh check.
        let eff = a.on_msg(
            Msg::Posted(Box::new(PostedMsg {
                text: "hi there".into(),
                uri: "at://did:me/app.bsky.feed.post/new1".into(),
                reply: None,
                quote: None,
                repost: false,
                err: None,
            })),
            now,
        );
        assert!(!a.composing && a.input.value.is_empty());
        assert_eq!(a.status, "posted https://bsky.app/profile/did:me/post/new1");
        assert_eq!(audits(&eff)[0].action, "post");
        assert!(audits(&eff)[0].ok);
        assert!(
            eff.iter()
                .any(|e| matches!(e, Effect::Check { manual: true, .. }))
        );
    }

    #[test]
    fn reply_threads_and_esc_cancels_without_clobbering_pending_save_retry() {
        let (_dir, mut a) = app();
        let now = Now::current();
        let root = PostRef {
            uri: "at://did:r/app.bsky.feed.post/0".into(),
            cid: "cid-0".into(),
        };
        a.items[0].root = root.clone();

        a.on_key(key(KeyCode::Char('r')), now);
        assert!(a.composing && a.reply_to.is_some());
        a.input.set_value("nice post");
        let eff = a.on_key(key(KeyCode::Enter), now);
        let [
            Effect::Post {
                reply: Some(r),
                quote: None,
                ..
            },
        ] = eff.as_slice()
        else {
            panic!("expected reply Effect::Post, got {eff:?}");
        };
        assert_eq!(r.root, root);
        assert_eq!(r.parent, a.items[0].ref_());

        let eff = a.on_msg(
            Msg::Posted(Box::new(PostedMsg {
                text: "nice post".into(),
                uri: "at://did:me/app.bsky.feed.post/rep1".into(),
                reply: Some(r.clone()),
                quote: None,
                repost: false,
                err: None,
            })),
            now,
        );
        assert_eq!(audits(&eff)[0].via, format!("reply to {}", r.parent.uri));

        // Esc cancels compose.
        a.on_key(key(KeyCode::Char('n')), now);
        a.on_key(key(KeyCode::Esc), now);
        assert!(!a.composing && a.err.is_none());

        // When pending save exists, `r` retries saving instead of opening reply composer.
        a.pending = Some(crate::tui::actions::ActMsg {
            undo: crate::tui::actions::UndoEntry {
                tab: TabId::Following,
                idx: 0,
                profile: a.items[0].author.clone(),
                decision: crate::store::KEPT.into(),
                record: String::new(),
                prev: None,
            },
            is_undo: false,
            is_unfollow: false,
            new_uri: String::new(),
            lifted: false,
            err: None,
        });
        let eff = a.on_key(key(KeyCode::Char('r')), now);
        assert!(!a.composing);
        assert!(a.pending.is_none());
        assert_eq!(audits(&eff)[0].action, "keep");
    }

    #[test]
    fn share_quote_repost_and_duplicate_guard() {
        let (_dir, mut a) = app();
        let now = Now::current();
        let target = a.items[0].clone();

        // Quote post when comment is entered.
        a.on_key(key(KeyCode::Char('t')), now);
        assert!(a.composing && a.quoting.is_some());
        a.input.set_value("my thoughts");
        let eff = a.on_key(key(KeyCode::Enter), now);
        assert!(matches!(
            eff.as_slice(),
            [Effect::Post { quote: Some(q), reply: None, .. }] if q == &target.ref_()
        ));
        let eff = a.on_msg(
            Msg::Posted(Box::new(PostedMsg {
                text: "my thoughts".into(),
                uri: "at://did:me/app.bsky.feed.post/q1".into(),
                reply: None,
                quote: Some(target.ref_()),
                repost: false,
                err: None,
            })),
            now,
        );
        assert_eq!(audits(&eff)[0].via, format!("quote of {}", target.uri));

        // Empty comment triggers plain repost and records URI in `reposted`.
        a.on_key(key(KeyCode::Char('t')), now);
        let eff = a.on_key(key(KeyCode::Enter), now);
        assert!(matches!(eff.as_slice(), [Effect::Repost { quote }] if quote == &target.ref_()));
        let eff = a.on_msg(
            Msg::Posted(Box::new(PostedMsg {
                text: String::new(),
                uri: "at://did:me/app.bsky.feed.repost/rp1".into(),
                reply: None,
                quote: Some(target.ref_()),
                repost: true,
                err: None,
            })),
            now,
        );
        assert_eq!(a.status, "reposted");
        assert!(a.reposted.contains(&target.uri));
        assert_eq!(audits(&eff)[0].action, "repost");
        assert_eq!(audits(&eff)[0].detail, target.uri);

        // Second plain repost in same session is blocked.
        a.on_key(key(KeyCode::Char('t')), now);
        let eff = a.on_key(key(KeyCode::Enter), now);
        assert!(eff.is_empty() && !a.composing);
        assert_eq!(a.status, "you already reposted this post");

        // Server-reported viewer.repost also blocks reposting.
        a.reposted.clear();
        a.items[0].repost = "at://did:me/app.bsky.feed.repost/existing".into();
        a.on_key(key(KeyCode::Char('t')), now);
        assert!(a.on_key(key(KeyCode::Enter), now).is_empty());
        assert_eq!(a.status, "you already reposted this post");
    }

    #[test]
    fn like_unlike_updates_all_copies_and_review_keeps_h_for_nav() {
        let (_dir, mut a) = app();
        let now = Now::current();
        let copy = a.items[0].clone();
        a.new_posts.push(copy.clone());
        let mut ctxs = HashMap::new();
        ctxs.insert(
            "did:a".into(),
            RepostCtx {
                post: copy.post.clone(),
                item: copy,
                by: vec!["r.test".into()],
            },
        );
        a.ctxs = Some(ctxs);
        // Hold new_posts open while verifying that like/unlike updates the held copy too.
        a.in_post = true;

        let eff = a.on_key(key(KeyCode::Char('h')), now);
        assert!(matches!(eff.as_slice(), [Effect::Like(_)]));
        let eff = a.on_msg(
            Msg::Liked(Box::new(LikedMsg {
                item: a.items[0].clone(),
                like: "at://did:me/app.bsky.feed.like/l1".into(),
                unlike: false,
                err: None,
            })),
            now,
        );
        assert_eq!(a.status, "liked");
        assert_eq!(a.items[0].stats.likes, 3);
        assert_eq!(a.new_posts[0].stats.likes, 3);
        assert_eq!(
            a.ctxs.as_ref().unwrap()["did:a"].item.like,
            "at://did:me/app.bsky.feed.like/l1"
        );
        assert_eq!(audits(&eff)[0].action, "like");
        assert_eq!(audits(&eff)[0].via, "@a.test");

        // Unlike decrements back down.
        a.on_msg(
            Msg::Liked(Box::new(LikedMsg {
                item: a.items[0].clone(),
                like: String::new(),
                unlike: true,
                err: None,
            })),
            now,
        );
        assert_eq!(a.status, "removed your like");
        assert_eq!(a.items[0].stats.likes, 2);
        assert!(a.items[0].like.is_empty());

        // In review mode, `h` still navigates left rather than liking.
        let dir2 = tempfile::tempdir().unwrap();
        let mut rev = FeedApp::new_review(
            Theme::named("dark", true, true),
            false,
            "did:me",
            "me.test",
            State::new(dir2.path().join("state.json")),
        );
        rev.loading = false;
        rev.list = vec![
            Profile {
                did: "did:1".into(),
                ..Default::default()
            },
            Profile {
                did: "did:2".into(),
                ..Default::default()
            },
        ];
        rev.idx = 1;
        rev.on_key(key(KeyCode::Char('h')), now);
        assert_eq!(rev.idx, 0);
        assert!(!rev.busy);
    }

    #[test]
    fn delete_own_post_requires_confirm_removes_copies_and_audits_failures() {
        let (_dir, mut a) = app();
        let now = Now::current();

        // Cannot delete someone else's post.
        assert!(a.on_key(key(KeyCode::Char('d')), now).is_empty());
        assert_eq!(a.status, "you can only delete your own posts");

        // Move to own post; first press asks confirmation.
        a.cur = 1;
        let own = a.items[1].clone();
        a.new_posts.push(own.clone());
        a.fresh.insert(own.key(), now.mono);
        assert!(a.on_key(key(KeyCode::Char('d')), now).is_empty());
        assert_eq!(a.status, "Press d again to delete this post.");
        let eff = a.on_key(key(KeyCode::Char('d')), now);
        assert!(matches!(eff.as_slice(), [Effect::DeletePost(it)] if it.uri == own.uri));

        // Failure keeps the post and audits error (keep detail view open so new_posts stays held).
        a.in_post = true;
        let eff = a.on_msg(
            Msg::Deleted(Box::new(DeletedMsg {
                item: own.clone(),
                err: Some("boom".into()),
            })),
            now,
        );
        assert_eq!(a.items.len(), 2);
        assert!(!audits(&eff)[0].ok);

        // Success removes copies and fresh marker.
        let eff = a.on_msg(
            Msg::Deleted(Box::new(DeletedMsg {
                item: own,
                err: None,
            })),
            now,
        );
        assert_eq!(a.items.len(), 1);
        assert!(a.new_posts.is_empty() && a.fresh.is_empty());
        assert_eq!(a.cur, 0);
        assert_eq!(a.status, "deleted post");
        assert_eq!(audits(&eff)[0].action, "delete-post");
        assert!(audits(&eff)[0].ok);
    }

    #[test]
    fn refresh_holds_new_posts_while_composing_and_posts_mode_is_single_tab() {
        let (_dir, mut a) = app();
        let now = Now::current();
        a.on_key(key(KeyCode::Char('n')), now);
        assert!(!a.can_insert_above());
        let eff = a.on_key(key(KeyCode::Char('R')), now); // typed into composer, not refresh!
        assert!(eff.is_empty() && a.input.value == "R");
        a.on_msg(
            Msg::Check {
                id: 0,
                manual: false,
                result: Ok(CheckOutcome {
                    items: vec![make_item("new", "did:b", "b.test", "incoming")],
                    gap: false,
                }),
            },
            now,
        );
        assert_eq!(a.items.len(), 2);

        let dir2 = tempfile::tempdir().unwrap();
        let mut p = FeedApp::new_posts(
            Theme::named("dark", true, true),
            Duration::from_secs(30),
            "did:me",
            "me.test",
            State::new(dir2.path().join("state.json")),
        );
        assert_eq!(p.mode, Mode::Posts);
        assert_eq!(p.title, "posts");
        assert_eq!(p.tabs, [TabId::Following]);
        assert!(!p.loading && p.follow_loading && p.has_timeline);
        let eff = p.start();
        assert!(matches!(eff.as_slice(), [Effect::LoadPage { .. }]));
        assert!(p.on_key(key(KeyCode::Tab), now).is_empty());
    }

    #[test]
    fn compose_keys_enabled_by_default_in_feed_and_posts_and_disabled_in_review() {
        let now = Now::current();
        for is_posts in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let state = State::new(dir.path().join("state.json"));
            let mut a = if is_posts {
                FeedApp::new_posts(
                    Theme::named("dark", true, true),
                    Duration::from_secs(30),
                    "did:me",
                    "me.test",
                    state,
                )
            } else {
                FeedApp::new_feed(
                    Theme::named("dark", true, true),
                    Duration::from_secs(30),
                    false,
                    "did:me",
                    "me.test",
                    state,
                )
            };
            a.follow_loading = false;
            a.loading = false;
            a.width = 100;
            a.height = 30;
            a.items = vec![make_item("p1", "did:me", "me.test", "hello")];

            a.on_key(key(KeyCode::Char('n')), now);
            assert!(a.composing, "n opens composer (is_posts={is_posts})");
            a.on_key(key(KeyCode::Esc), now);
            assert!(!a.composing);
            let eff = a.on_key(key(KeyCode::Char('h')), now);
            assert!(matches!(eff.as_slice(), [Effect::Like(_)]));
            a.busy = false;
            a.on_key(key(KeyCode::Char('d')), now);
            assert!(a.confirm.starts_with("del:"));
        }

        let dir = tempfile::tempdir().unwrap();
        let mut r = FeedApp::new_review(
            Theme::named("dark", true, true),
            false,
            "did:me",
            "me.test",
            State::new(dir.path().join("state.json")),
        );
        r.loading = false;
        r.list = vec![crate::bsky::Profile {
            did: "did:f0".into(),
            handle: "f0.test".into(),
            ..Default::default()
        }];
        for ch in ['n', 'r', 't', 'd'] {
            let eff = r.on_key(key(KeyCode::Char(ch)), now);
            assert!(!r.composing && !r.busy && eff.is_empty());
        }
    }

    #[test]
    fn compose_input_paste_flattens_newlines_strips_controls_and_preserves_cursor() {
        let mut input = ComposeInput::default();
        input.set_value("ad");
        input.move_left(); // between 'a' and 'd'
        input.insert_str("b\r\nc\nd\re\tf\x1b[31m!\x1b[0m\x07\x00🎉");
        assert_eq!(input.value, "ab c d e f!🎉d");
        assert_eq!(input.cursor, input.value.len() - 1);
    }

    #[test]
    fn paste_msg_inserts_multiline_text_without_submitting_and_is_ignored_outside_composer() {
        let (_dir, mut a) = app();
        let now = Now::current();

        // Ignored when not composing.
        let eff = a.on_msg(Msg::Paste("ignored\nline".into()), now);
        assert!(eff.is_empty() && a.input.value.is_empty());

        // Inserts flattened lines while composing without publishing.
        a.on_key(key(KeyCode::Char('n')), now);
        a.err = Some("old error".into());
        let eff = a.on_msg(Msg::Paste("line1\nline2\r\nline3".into()), now);
        assert!(eff.is_empty());
        assert!(a.composing && !a.busy && a.err.is_none());
        assert_eq!(a.input.value, "line1 line2 line3");

        // Ignored while busy.
        a.busy = true;
        let eff = a.on_msg(Msg::Paste(" nope".into()), now);
        assert!(eff.is_empty());
        assert_eq!(a.input.value, "line1 line2 line3");
    }

    #[test]
    fn held_posts_flush_after_like_and_delete_without_clobbering_status() {
        let now = Now::current();
        let hold_one = |a: &mut FeedApp, rkey: &str| {
            let eff = a.on_msg(Msg::RefreshTick, now);
            let id = eff
                .iter()
                .find_map(|e| match e {
                    Effect::Check { id, .. } => Some(*id),
                    _ => None,
                })
                .expect("refresh check effect");
            a.on_msg(
                Msg::Check {
                    id,
                    manual: false,
                    result: Ok(CheckOutcome {
                        items: vec![make_item(rkey, "did:new", "new.test", "arrived")],
                        gap: false,
                    }),
                },
                now,
            );
            assert_eq!(a.new_posts.len(), 1, "post held while busy");
        };

        // 1. Like success flushes held post and keeps "liked" status.
        let (_dir, mut a) = app();
        let it = a.items[0].clone();
        a.on_key(key(KeyCode::Char('h')), now);
        hold_one(&mut a, "n_like");
        a.apply_liked(
            LikedMsg {
                item: it.clone(),
                like: "at://did:me/app.bsky.feed.like/1".into(),
                unlike: false,
                err: None,
            },
            now,
        );
        assert!(a.new_posts.is_empty(), "held post flushed after like");
        assert_eq!(a.items.len(), 3);
        assert_eq!(a.status, "liked");

        // 2. Unlike success flushes held post and keeps "removed your like" status.
        a.on_key(key(KeyCode::Char('h')), now);
        hold_one(&mut a, "n_unlike");
        let liked = a.items[1].clone();
        a.apply_liked(
            LikedMsg {
                item: liked,
                like: String::new(),
                unlike: true,
                err: None,
            },
            now,
        );
        assert!(a.new_posts.is_empty(), "held post flushed after unlike");
        assert_eq!(a.items.len(), 4);
        assert_eq!(a.status, "removed your like");

        // 3. Like error flushes held post while keeping error.
        a.on_key(key(KeyCode::Char('h')), now);
        hold_one(&mut a, "n_like_err");
        a.apply_liked(
            LikedMsg {
                item: it,
                like: String::new(),
                unlike: false,
                err: Some("boom".into()),
            },
            now,
        );
        assert!(a.new_posts.is_empty(), "held post flushed after like error");
        assert_eq!(a.err.as_deref(), Some("boom"));

        // 4. Delete success flushes held post and keeps "deleted post" status.
        let (_dir, mut a) = app();
        a.cur = 1;
        a.on_key(key(KeyCode::Char('d')), now);
        a.on_key(key(KeyCode::Char('d')), now);
        assert!(a.busy);
        hold_one(&mut a, "n_del");
        let own = a.items[1].clone();
        a.apply_deleted(
            DeletedMsg {
                item: own.clone(),
                err: None,
            },
            now,
        );
        assert!(a.new_posts.is_empty(), "held post flushed after delete");
        assert_eq!(a.items.len(), 2); // 2 - 1 deleted + 1 inserted
        assert_eq!(a.status, "deleted post");

        // 5. Delete error flushes held post while keeping error.
        a.busy = true;
        hold_one(&mut a, "n_del_err");
        a.apply_deleted(
            DeletedMsg {
                item: own,
                err: Some("delete failed".into()),
            },
            now,
        );
        assert!(
            a.new_posts.is_empty(),
            "held post flushed after delete error"
        );
        assert_eq!(a.err.as_deref(), Some("delete failed"));
    }
}
