//! The Following feed view as a pure state machine.
//!
//! Input (keys, timer ticks, request results) goes in through [`FeedApp::on_key`] and
//! [`FeedApp::on_msg`]; side effects come out as [`Effect`]s that the runtime performs.
//! Nothing here touches the terminal, the network, the clock or the filesystem, so refresh
//! ordering, deduplication, gap reporting and error auditing are unit-testable.
//!
//! Ported from the Following tab of Go `internal/tui/ui.go`.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::actions::{ActMsg, ActRequest, UndoEntry};
use super::compose::{ComposeInput, DeletedMsg, LikedMsg, PostedMsg};
use super::detail::PLine;
use super::picker::{PickLink, post_links};
use super::theme::Theme;
use crate::app::{RepostCtx, merge_repost_candidates_with};
use crate::bsky::{FeedItem, Post, Profile};
use crate::store::{AuditEvent, State};
use crate::termtext::{clip, collapse_ws};

/// Timeline items per page.
pub const PAGE_SIZE: usize = 50;
/// How many pages one background check reads while looking for the overlap with what is shown.
pub const CHECK_PAGES: usize = 4;
/// How long a newly inserted post stays highlighted by default (disabled by `--boring` or `BSKYBAN_MOTION=0`).
pub const FRESH_FOR: Duration = Duration::from_secs(1);
/// How long a freshly liked post's heart pulses bright before settling to its normal colour.
pub const LIKE_PULSE_FOR: Duration = Duration::from_millis(300);
/// Redraw interval while a highlight fades.
pub const ANIM_TICK: Duration = Duration::from_millis(80);
/// How long a transient status message stays at full brightness before dimming (or clearing when motion is off).
pub const STATUS_DIM_AFTER: Duration = Duration::from_secs(3);
/// How long a dimmed status message stays visible before clearing (when motion is on).
pub const STATUS_CLEAR_AFTER: Duration = Duration::from_secs(1);
/// Lines of post text shown in the list.
pub const PREVIEW_LINES: usize = 3;
/// Lines of a quoted post shown in the list.
pub const QUOTE_LINES: usize = 2;
/// Text lines sit under the author's name: age (5) + space.
pub(super) const LIST_INDENT: &str = "      ";
/// Maximum wrapped line width in columns for list-view post prose on wide terminals.
pub(super) const MAX_BODY_WIDTH: i64 = 90;
/// Spinner frames (shown while profiles, posts or the timeline load).
pub const SPINNER: [&str; 8] = ["⣾", "⣽", "⣻", "⢿", "⡿", "⣟", "⣯", "⣷"];
/// Recent posts fetched for the author panel.
pub const RECENT_POSTS: usize = 25;
/// How long a fetched profile or recent-posts list stays fresh before revisiting triggers a refresh.
pub const PROFILE_CACHE_TTL: Duration = Duration::from_secs(5 * 60);
/// Gap between the profile and post panels.
pub const PANEL_GAP: i64 = 4;
/// Items closer than this to the end of the list trigger loading the next page.
const LOAD_MORE_WITHIN: usize = 8;

/// A reading of the monotonic and wall clocks, injected so tests are deterministic.
#[derive(Clone, Copy, Debug)]
pub struct Now {
    pub mono: Instant,
    pub wall: DateTime<Utc>,
}

impl Now {
    pub fn current() -> Self {
        Now {
            mono: Instant::now(),
            wall: Utc::now(),
        }
    }

    pub fn plus(self, d: Duration) -> Self {
        Now {
            mono: self.mono + d,
            wall: self.wall + chrono::Duration::from_std(d).unwrap(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CheckOutcome {
    /// Newest first; none of them was known when the check started.
    pub items: Vec<FeedItem>,
    /// More new posts arrived than one check looks at.
    pub gap: bool,
}

/// Session mode for the feed / review UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Feed,
    Review,
    Posts,
}

/// Active tab in the feed / review UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabId {
    /// Your home timeline.
    Following,
    /// Repost authors (`feed`) or new followers (`review`).
    Candidates,
}

/// Result of loading candidates for the Reposts or New followers tab.
pub type CandidatesResult = Result<(Vec<Profile>, Option<HashMap<String, RepostCtx>>), String>;

#[derive(Debug, Clone)]
pub enum Msg {
    /// Candidates (repost authors or new followers) requested with [`Effect::LoadCandidates`].
    CandidatesLoaded {
        result: CandidatesResult,
    },
    /// A timeline page requested with [`Effect::LoadPage`].
    Page {
        id: u64,
        result: Result<(Vec<FeedItem>, String), String>,
    },
    /// A check requested with [`Effect::Check`].
    Check {
        id: u64,
        manual: bool,
        result: Result<CheckOutcome, String>,
    },
    /// The refresh timer fired.
    RefreshTick,
    /// The animation timer fired.
    AnimTick,
    /// A transient status message reached its dim or clear deadline.
    StatusTick,
    /// The spinner timer fired.
    SpinTick,
    Resize(u16, u16),
    /// Writing the audit log failed.
    AuditFailed(String),
    /// A profile requested with [`Effect::FetchProfile`].
    Profile {
        did: String,
        req: u64,
        result: Result<Box<Profile>, String>,
    },
    /// The author's recent posts requested with [`Effect::FetchProfile`].
    Posts {
        did: String,
        req: u64,
        result: Result<Vec<Post>, String>,
    },
    /// A remote action requested with [`Effect::Act`] finished.
    Act(Box<ActMsg>),
    /// A post, reply, quote post, or repost finished.
    Posted(Box<PostedMsg>),
    /// A like or unlike finished.
    Liked(Box<LikedMsg>),
    /// A post deletion finished.
    Deleted(Box<DeletedMsg>),
    /// Bracketed paste from the terminal.
    Paste(String),
    /// A page of the accounts being browsed (see [`Effect::LoadFollows`]).
    FollowsPage {
        req: u64,
        result: Result<(Vec<Profile>, String), String>,
    },
    /// A browser launch requested with [`Effect::Open`] finished.
    OpenDone {
        result: Result<(), String>,
        status: String,
        err_prefix: &'static str,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    LoadCandidates,
    LoadPage {
        id: u64,
        cursor: String,
    },
    Check {
        id: u64,
        manual: bool,
        known: HashSet<String>,
    },
    /// Send [`Msg::AnimTick`] after [`ANIM_TICK`].
    ScheduleAnim,
    Audit(Box<AuditEvent>),
    /// Fetch the profile and/or recent posts of `did` (results: [`Msg::Profile`], [`Msg::Posts`]).
    FetchProfile {
        did: String,
        profile_req: Option<u64>,
        posts_req: Option<u64>,
    },
    /// Perform the remote half of a decision (answered with [`Msg::Act`]).
    Act(Box<ActRequest>),
    /// Publish a post (with optional reply and quote-post refs).
    Post {
        text: String,
        reply: Option<crate::bsky::ReplyRef>,
        quote: Option<crate::bsky::PostRef>,
    },
    /// Create a plain repost without a comment.
    Repost {
        quote: crate::bsky::PostRef,
    },
    /// Like or unlike the given post (answered with [`Msg::Liked`]).
    Like(Box<FeedItem>),
    /// Delete one of your own posts (answered with [`Msg::Deleted`]).
    DeletePost(Box<FeedItem>),
    /// Load a page of the accounts `actor` follows (answered with [`Msg::FollowsPage`]).
    LoadFollows {
        req: u64,
        actor: String,
        cursor: String,
    },
    /// Open `urls` in the browser; the runtime answers with [`Msg::OpenDone`].
    Open {
        urls: Vec<String>,
        status: String,
        err_prefix: &'static str,
    },
    Quit,
}

/// The accounts followed by the author on screen (`F`).
#[derive(Debug, Clone)]
pub struct FollowsBrowser {
    pub req: u64,
    pub actor: Profile,
    pub accounts: Vec<Profile>,
    pub cursor: String,
    pub selected: usize,
    pub loading: bool,
    pub loaded: bool,
}

/// A profile that is loading or has loaded.
#[derive(Debug, Clone)]
pub enum ProfileSlot {
    Loading,
    Loaded(Box<Profile>),
}

/// An author's recent posts, loading or loaded.
#[derive(Debug, Clone)]
pub enum PostsSlot {
    Loading,
    Loaded(Vec<Post>),
}

/// Cached wrapped text of one list item at one width.
#[derive(Clone, Default)]
pub(super) struct Clipped {
    pub text: Vec<String>,
    pub quote: Vec<String>,
}

/// Cache key for rendered post-view lines at a given panel width.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct PostClipKey {
    pub created_at: String,
    pub text: String,
    pub quote: String,
    pub repost: bool,
    pub reply: bool,
    pub attach: Vec<String>,
    pub link: Option<(String, String)>,
    pub parent_handle: String,
    pub parent_text: String,
    pub images: Vec<String>,
    pub cw: i64,
    pub full: bool,
}

pub struct FeedApp {
    pub mode: Mode,
    pub title: &'static str,
    pub cand_label: &'static str,
    pub tabs: Vec<TabId>,
    pub tab: usize,
    pub has_timeline: bool,
    pub backlog: bool,

    // candidates tab (repost authors or new followers)
    pub list: Vec<Profile>,
    pub ctxs: Option<HashMap<String, RepostCtx>>,
    pub idx: usize,
    pub loading: bool,

    pub theme: Theme,
    /// Whether UI animations are enabled (disabled by `--boring` or `BSKYBAN_MOTION=0`).
    pub motion: bool,
    /// Background check interval; zero turns checking off.
    pub refresh: Duration,
    pub me_did: String,
    pub me_handle: String,
    /// Recorded decisions (`state.json`); also drives the blocked/followed/kept tags.
    pub state: State,
    /// Block/follow records behind current decisions (this session).
    pub records: HashMap<String, String>,
    /// Decisions made this session, for `U`.
    pub history: Vec<UndoEntry>,
    /// Action awaiting a second keypress (`b` on someone you follow, `u`).
    pub confirm: String,
    /// A remote action succeeded but its local save failed: only `r` (retry) and nothing else.
    pub pending: Option<ActMsg>,
    /// `q` was pressed while an action ran: quit once it is saved and audited.
    pub quitting: bool,
    /// The follows browser, while open.
    pub follows: Option<FollowsBrowser>,

    pub items: Vec<FeedItem>,
    pub cur: usize,
    pub list_top: usize,
    pub tl_cursor: String,
    pub follow_loading: bool,
    pub more_busy: bool,
    /// New posts found by a check but not yet inserted (newest first).
    pub new_posts: Vec<FeedItem>,
    /// Newly inserted posts currently sitting above `list_top`.
    pub unseen_above: usize,
    /// ...and there were more than one check could fetch.
    pub new_gap: bool,
    pub checking: bool,
    /// `R` was pressed during a check: insert its result when it lands.
    pub apply_when_done: bool,
    /// The last background check failed.
    pub refresh_err: Option<String>,
    pub fresh: HashMap<String, Instant>,
    /// Post URIs whose like heart is currently pulsing bright.
    pub like_pulses: HashMap<String, Instant>,
    pub animating: bool,

    // States that block automatic insertion once later phases add them (detail view,
    // composer, busy actions). Always false in Phase 2, but already consulted.
    /// Whether the `?` keybinding help overlay is open.
    pub show_help: bool,
    pub in_post: bool,
    pub composing: bool,
    /// Short commit hash shown on the title row; empty in tests and builds without git.
    pub commit: &'static str,
    pub reply_to: Option<FeedItem>,
    pub quoting: Option<FeedItem>,
    pub input: ComposeInput,
    /// Post URIs reposted during this session (duplicate-repost guard).
    pub reposted: HashSet<String>,
    pub busy: bool,

    // detail view
    pub profiles: HashMap<String, ProfileSlot>,
    pub posts: HashMap<String, PostsSlot>,
    pub profile_at: HashMap<String, Instant>,
    pub posts_at: HashMap<String, Instant>,
    pub profile_req_ids: HashMap<String, u64>,
    pub posts_req_ids: HashMap<String, u64>,
    pub(super) profile_stale: HashSet<String>,
    pub(super) retry_profiles: HashSet<String>,
    pub(super) retry_posts: HashSet<String>,
    /// Right-panel scroll offset.
    pub scroll: usize,
    /// The link picker, while open.
    pub picking: Option<Vec<PickLink>>,
    pub pick_index: usize,

    pub status: String,
    /// When `status` was set, if it is a transient message that should fade and clear.
    /// `None` for empty status or sticky messages (confirmations, in-progress, pending-save).
    pub status_at: Option<Instant>,
    pub err: Option<String>,
    pub width: u16,
    pub height: u16,
    pub spin_frame: usize,

    next_id: u64,
    /// Outstanding page request (initial load or load-more).
    page_req: Option<u64>,
    /// Outstanding check.
    check_req: Option<u64>,
    pub(super) clips: RefCell<HashMap<(String, i64), Clipped>>,
    pub(super) post_clips: RefCell<HashMap<PostClipKey, Vec<PLine>>>,
}

impl FeedApp {
    /// Creates a `feed` TUI with default `backlog = false`.
    pub fn new(
        theme: Theme,
        refresh: Duration,
        me_did: &str,
        me_handle: &str,
        state: State,
    ) -> Self {
        Self::new_feed(theme, refresh, false, me_did, me_handle, state)
    }

    /// Creates a multi-tab `feed` TUI (`Following` + `Reposts`).
    pub fn new_feed(
        theme: Theme,
        refresh: Duration,
        backlog: bool,
        me_did: &str,
        me_handle: &str,
        state: State,
    ) -> Self {
        FeedApp {
            mode: Mode::Feed,
            title: "feed",
            cand_label: "Reposts",
            tabs: vec![TabId::Following, TabId::Candidates],
            tab: 0,
            has_timeline: true,
            backlog,
            list: Vec::new(),
            ctxs: None,
            idx: 0,
            loading: true,
            theme,
            motion: true,
            refresh,
            me_did: me_did.into(),
            me_handle: me_handle.into(),
            state,
            records: HashMap::new(),
            history: Vec::new(),
            confirm: String::new(),
            pending: None,
            quitting: false,
            follows: None,
            items: Vec::new(),
            cur: 0,
            list_top: 0,
            tl_cursor: String::new(),
            follow_loading: true,
            more_busy: false,
            new_posts: Vec::new(),
            unseen_above: 0,
            new_gap: false,
            checking: false,
            apply_when_done: false,
            refresh_err: None,
            fresh: HashMap::new(),
            like_pulses: HashMap::new(),
            animating: false,
            show_help: false,
            in_post: false,
            composing: false,
            commit: "",
            reply_to: None,
            quoting: None,
            input: ComposeInput::default(),
            reposted: HashSet::new(),
            busy: false,
            profiles: HashMap::new(),
            posts: HashMap::new(),
            profile_at: HashMap::new(),
            posts_at: HashMap::new(),
            profile_req_ids: HashMap::new(),
            posts_req_ids: HashMap::new(),
            profile_stale: HashSet::new(),
            retry_profiles: HashSet::new(),
            retry_posts: HashSet::new(),
            scroll: 0,
            picking: None,
            pick_index: 0,
            status: String::new(),
            status_at: None,
            err: None,
            width: 0,
            height: 0,
            spin_frame: 0,
            next_id: 0,
            page_req: None,
            check_req: None,
            clips: RefCell::new(HashMap::new()),
            post_clips: RefCell::new(HashMap::new()),
        }
    }

    /// Creates a single-tab `review` TUI walking through new followers.
    pub fn new_review(
        theme: Theme,
        backlog: bool,
        me_did: &str,
        me_handle: &str,
        state: State,
    ) -> Self {
        let mut app = Self::new_feed(theme, Duration::ZERO, backlog, me_did, me_handle, state);
        app.mode = Mode::Review;
        app.title = "review";
        app.cand_label = "New followers";
        app.tabs = vec![TabId::Candidates];
        app.has_timeline = false;
        app.follow_loading = false;
        app
    }

    /// Creates a single-tab `posts` TUI showing your own posts and replies.
    pub fn new_posts(
        theme: Theme,
        refresh: Duration,
        me_did: &str,
        me_handle: &str,
        state: State,
    ) -> Self {
        let mut app = Self::new_feed(theme, refresh, false, me_did, me_handle, state);
        app.mode = Mode::Posts;
        app.title = "posts";
        app.tabs = vec![TabId::Following];
        app.loading = false;
        app
    }

    /// Currently active tab.
    pub fn active(&self) -> TabId {
        self.tabs[self.tab]
    }

    fn id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    /// Effects to run at startup: load the first timeline page (feed/posts) and candidates.
    pub fn start(&mut self) -> Vec<Effect> {
        let mut effects = Vec::new();
        if self.has_timeline {
            let id = self.id();
            self.page_req = Some(id);
            effects.push(Effect::LoadPage {
                id,
                cursor: String::new(),
            });
        }
        if self.tabs.contains(&TabId::Candidates) {
            effects.push(Effect::LoadCandidates);
        }
        effects
    }

    /// Sets a transient status message that dims after [`STATUS_DIM_AFTER`] and clears after
    /// [`STATUS_CLEAR_AFTER`] (or clears directly at [`STATUS_DIM_AFTER`] when `!self.motion`).
    pub(super) fn set_status(&mut self, msg: impl Into<String>, now: Now) {
        self.status = msg.into();
        self.status_at = if self.status.is_empty() {
            None
        } else {
            Some(now.mono)
        };
    }

    /// Sets a sticky status message (confirmations, in-progress, pending-save) that never times out.
    pub(super) fn set_sticky_status(&mut self, msg: impl Into<String>) {
        self.status = msg.into();
        self.status_at = None;
    }

    /// Clears the status message and disarms any pending fade/clear timer.
    pub(super) fn clear_status(&mut self) {
        self.status.clear();
        self.status_at = None;
    }

    /// Cancels a deferred quit after an action fails, clearing the quitting status message.
    pub(super) fn cancel_quit(&mut self) {
        if self.quitting {
            self.quitting = false;
            if self.status == "finishing action before quitting…" {
                self.clear_status();
            }
        }
    }

    fn status_lifetime(&self) -> Duration {
        if self.motion {
            STATUS_DIM_AFTER + STATUS_CLEAR_AFTER
        } else {
            STATUS_DIM_AFTER
        }
    }

    /// Whether `status` should be drawn at `now`.
    pub fn status_visible(&self, now: Now) -> bool {
        if self.status.is_empty() {
            return false;
        }
        match self.status_at {
            None => true,
            Some(at) => now.mono.saturating_duration_since(at) < self.status_lifetime(),
        }
    }

    /// Whether a transient status message is currently in its dimmed phase.
    pub fn status_dimmed(&self, now: Now) -> bool {
        if !self.motion || self.status.is_empty() {
            return false;
        }
        self.status_at.is_some_and(|at| {
            let age = now.mono.saturating_duration_since(at);
            age >= STATUS_DIM_AFTER && age < STATUS_DIM_AFTER + STATUS_CLEAR_AFTER
        })
    }

    /// Next instant at which the status display changes (dim or clear), or `None` when idle/sticky.
    pub fn next_status_at(&self, now: Now) -> Option<Instant> {
        if self.status.is_empty() {
            return None;
        }
        let at = self.status_at?;
        if self.motion {
            let dim_at = at + STATUS_DIM_AFTER;
            if now.mono < dim_at {
                return Some(dim_at);
            }
            let clear_at = dim_at + STATUS_CLEAR_AFTER;
            if now.mono < clear_at {
                return Some(clear_at);
            }
        } else {
            let clear_at = at + STATUS_DIM_AFTER;
            if now.mono < clear_at {
                return Some(clear_at);
            }
        }
        Some(now.mono)
    }

    /// Whether a spinner is on screen (so the runtime keeps its timer running).
    pub fn needs_spin(&self) -> bool {
        if !self.motion {
            return false;
        }
        if self.loading || self.follow_loading || self.busy {
            return true;
        }
        if self
            .follows
            .as_ref()
            .is_some_and(|b| b.loading && b.accounts.is_empty())
        {
            return true;
        }
        if (self.follows.is_some() || self.active() == TabId::Candidates || self.in_post)
            && let Some(p) = self.subject()
        {
            return !matches!(self.profiles.get(&p.did), Some(ProfileSlot::Loaded(_)))
                || !matches!(self.posts.get(&p.did), Some(PostsSlot::Loaded(_)));
        }
        false
    }

    pub fn spinner(&self) -> &'static str {
        SPINNER[self.spin_frame % SPINNER.len()]
    }

    // ------------------------------------------------------------------ layout

    pub fn list_width(&self) -> i64 {
        if self.width == 0 {
            110
        } else {
            (self.width as i64 - 2).max(40)
        }
    }

    pub fn hint_items(&self) -> Vec<String> {
        if self.follows.is_some() {
            return if self.err.is_some() {
                vec!["R retry".into(), "esc back".into()]
            } else {
                [
                    "← → move",
                    "↑ ↓ scroll",
                    "enter open profile",
                    "esc back",
                    "? help",
                ]
                .map(String::from)
                .to_vec()
            };
        }
        if self.pending.is_some() {
            return vec!["r retry saving (actions and quit wait for a successful save)".into()];
        }
        if self.picking.is_some() {
            return ["↑ ↓ select", "enter open", "esc cancel"]
                .map(String::from)
                .to_vec();
        }
        if self.composing {
            return if self.reply_to.is_some() {
                ["enter reply", "esc cancel"].map(String::from).to_vec()
            } else if self.quoting.is_some() {
                ["enter share (no comment: plain repost)", "esc cancel"]
                    .map(String::from)
                    .to_vec()
            } else {
                ["enter post", "esc cancel"].map(String::from).to_vec()
            };
        }
        let mut items: Vec<&str> = if self.active() == TabId::Candidates {
            if self.tabs.len() > 1 {
                vec![
                    "← → move",
                    "↑ ↓ scroll",
                    "b/f/k/s decide",
                    "tab switch",
                    "? help",
                    "q quit",
                ]
            } else {
                vec![
                    "← → move",
                    "↑ ↓ scroll",
                    "b/f/k/s decide",
                    "U undo",
                    "F following",
                    "? help",
                    "q quit",
                ]
            }
        } else if self.in_post {
            if self.mode == Mode::Posts {
                let mut v = vec!["← → prev/next", "↑ ↓ scroll", "esc back", "o open"];
                if self.own_item().is_some() {
                    v.push("d delete");
                }
                v.extend(["? help", "q quit"]);
                v
            } else {
                vec![
                    "← → prev/next",
                    "↑ ↓ scroll",
                    "esc back",
                    "o open",
                    "b/f/k decide",
                    "? help",
                    "q quit",
                ]
            }
        } else if self.mode == Mode::Posts {
            let mut v = vec!["↑ ↓ move", "→ post", "n new post"];
            if self.own_item().is_some() {
                v.push("d delete");
            }
            v.extend(["R refresh", "? help", "q quit"]);
            v
        } else {
            vec![
                "↑ ↓ move",
                "→ post",
                "b/f/k decide",
                "tab switch",
                "R refresh",
                "? help",
                "q quit",
            ]
        };
        items.drain(..).map(String::from).collect()
    }

    pub fn hint_lines(&self) -> Vec<String> {
        wrap_items(&self.hint_items(), self.width as usize)
    }

    /// Rows available to the list.
    pub fn avail(&self) -> usize {
        if self.height == 0 {
            return 1000;
        }
        (self.height as usize)
            .saturating_sub(6 + self.hint_lines().len() - 1)
            .max(4)
    }

    /// Whether item `i` answers the post right above it (so the list indents it).
    pub fn in_thread(&self, i: usize) -> bool {
        if i == 0 || i >= self.items.len() {
            return false;
        }
        let it = &self.items[i];
        it.post.reply
            && it.by.is_empty()
            && !it.parent.uri.is_empty()
            && it.parent.uri == self.items[i - 1].uri
    }

    /// Effective wrap width for list-view post body lines, capped at [`MAX_BODY_WIDTH`].
    pub(super) fn list_body_width(w: i64, gw: usize) -> i64 {
        (w - 2 - LIST_INDENT.len() as i64 - gw as i64).min(MAX_BODY_WIDTH)
    }

    /// Wrapped text and quote of an item at body width `bw` (cached per item and width).
    pub(super) fn body_lines(&self, it: &FeedItem, bw: i64) -> Clipped {
        let bw = bw.min(MAX_BODY_WIDTH);
        let key = (it.key(), bw);
        if let Some(c) = self.clips.borrow().get(&key) {
            return c.clone();
        }
        let c = Clipped {
            text: clip(&it.post.preview(), bw, PREVIEW_LINES),
            quote: clip(&collapse_ws(&it.post.quote), bw - 2, QUOTE_LINES),
        };
        if !it.uri.is_empty() {
            // without a URI, items cannot be told apart
            self.clips.borrow_mut().insert(key, c.clone());
        }
        c
    }

    /// Rows item `i` occupies: header (1 or 2 rows), text/quote lines (or "(no text)"), blank separator.
    pub fn item_height(&self, i: usize, w: i64, now: Now) -> usize {
        let hdr = self.header_layout(i, w, now);
        let c = self.body_lines(&self.items[i], Self::list_body_width(w, hdr.gw));
        let hdr_rows = 1 + usize::from(hdr.split_ctx);
        hdr_rows + (c.text.len() + c.quote.len()).max(1) + 1
    }

    /// Scrolls the list so the selected item is fully on screen.
    pub fn ensure_visible(&mut self, now: Now) {
        if self.items.is_empty() {
            return;
        }
        self.cur = self.cur.min(self.items.len() - 1);
        self.list_top = self.list_top.min(self.cur);
        // Walk up from the selection to the highest item that still fits with it on screen.
        let (w, room) = (self.list_width(), self.avail());
        let (mut h, mut low) = (0, self.cur);
        for i in (self.list_top..=self.cur).rev() {
            h += self.item_height(i, w, now);
            if h > room {
                break;
            }
            low = i;
        }
        self.list_top = low;
        self.unseen_above = self.unseen_above.min(self.list_top);
    }

    /// Whether the reader is on the `Following` list with no modal, overlay, or action
    /// in progress, so new posts can be inserted above the viewport without disrupting them.
    pub fn can_insert_above(&self) -> bool {
        self.active() == TabId::Following
            && self.follows.is_none()
            && self.picking.is_none()
            && !self.show_help
            && !self.in_post
            && !self.composing
            && !self.busy
            && self.pending.is_none()
    }

    /// Flushes any held `new_posts` if we have returned to the `Following` list unblocked.
    pub(super) fn flush_pending_if_ready(&mut self, now: Now) -> Vec<Effect> {
        if !self.new_posts.is_empty() && self.can_insert_above() {
            return self.apply_pending(now);
        }
        Vec::new()
    }

    /// The reader is on the first post of Following with nothing open or being written, so
    /// new posts can be added without moving anything they read.
    pub fn reading_top(&self) -> bool {
        self.active() == TabId::Following
            && self.cur == 0
            && self.list_top == 0
            && !self.show_help
            && !self.in_post
            && !self.composing
            && !self.busy
    }

    /// The currently selected post (the reposted post on the Reposts tab, or the highlighted
    /// timeline item on Following).
    pub fn selected(&self) -> Option<FeedItem> {
        if self.active() == TabId::Candidates {
            if self.loading {
                return None;
            }
            let p = self.list.get(self.idx)?;
            let it = self.ctxs.as_ref()?.get(&p.did)?.item.clone();
            return (!it.uri.is_empty()).then_some(it);
        }
        self.items.get(self.cur).cloned()
    }

    // ------------------------------------------------------------------ input

    // ------------------------------------------------------------------ detail layout

    /// Widths of the profile and post panels, and whether they are stacked (narrow terminals).
    pub fn panel_widths(&self) -> (i64, i64, bool) {
        let w = if self.width == 0 {
            110
        } else {
            self.width as i64
        };
        if w < 96 {
            return (w - 2, w - 2, true);
        }
        // The profile gets 40% (at least 44, at most 80 columns); the posts take the rest.
        let l = (w * 2 / 5).clamp(44, 80);
        (l, w - l - PANEL_GAP, false)
    }

    /// Scrollable lines of the right-hand panel (empty outside detail/candidate/follows views).
    pub fn right_lines(&self, now: Now) -> Vec<PLine> {
        let (_, rw, _) = self.panel_widths();
        if self.follows.is_some() {
            return self
                .subject()
                .map(|p| self.recent_lines(&p.did, rw, &Post::default(), now))
                .unwrap_or_default();
        }
        match self.active() {
            TabId::Candidates if !self.loading && self.idx < self.list.len() => {
                self.cand_right(rw, now)
            }
            TabId::Following if self.in_post && self.cur < self.items.len() => {
                self.post_right(rw, now)
            }
            _ => Vec::new(),
        }
    }

    /// Height of the scrollable posts area; when stacked, what remains below the profile.
    pub fn right_avail(&self, now: Now) -> usize {
        let (lw, _, stacked) = self.panel_widths();
        if !stacked {
            return self.avail();
        }
        (self.avail() as i64 - self.profile_panel(lw, "", now).len() as i64 - 1).max(3) as usize
    }

    fn clamp_scroll(&mut self, now: Now) {
        let max = self
            .right_lines(now)
            .len()
            .saturating_sub(self.right_avail(now));
        self.scroll = self.scroll.min(max);
    }

    fn fetch_profile_if_needed(&mut self, did: String, now: Now, retry: bool) -> Option<Effect> {
        let need_profile = match self.profiles.get(&did) {
            None => true,
            Some(ProfileSlot::Loading) => false,
            Some(ProfileSlot::Loaded(_)) => {
                self.profile_stale.contains(&did)
                    || (retry && self.retry_profiles.contains(&did))
                    || self.profile_at.get(&did).is_some_and(|t| {
                        now.mono.saturating_duration_since(*t) >= PROFILE_CACHE_TTL
                    })
            }
        };
        let profile_req = need_profile.then(|| {
            self.profile_stale.remove(&did);
            self.retry_profiles.remove(&did);
            // Preserve any Loaded profile while a background TTL refresh is in flight.
            self.profiles
                .entry(did.clone())
                .or_insert(ProfileSlot::Loading);
            self.profile_at.insert(did.clone(), now.mono);
            let id = self.id();
            self.profile_req_ids.insert(did.clone(), id);
            id
        });

        let need_posts = match self.posts.get(&did) {
            None => true,
            Some(PostsSlot::Loading) => false,
            Some(PostsSlot::Loaded(_)) => {
                (retry && self.retry_posts.contains(&did))
                    || self.posts_at.get(&did).is_some_and(|t| {
                        now.mono.saturating_duration_since(*t) >= PROFILE_CACHE_TTL
                    })
            }
        };
        let posts_req = need_posts.then(|| {
            self.retry_posts.remove(&did);
            // Preserve any Loaded posts while a background TTL refresh is in flight.
            self.posts.entry(did.clone()).or_insert(PostsSlot::Loading);
            self.posts_at.insert(did.clone(), now.mono);
            let id = self.id();
            self.posts_req_ids.insert(did.clone(), id);
            id
        });

        if profile_req.is_none() && posts_req.is_none() {
            return None;
        }
        Some(Effect::FetchProfile {
            did,
            profile_req,
            posts_req,
        })
    }

    fn prefetch_inner(&mut self, now: Now, retry: bool) -> Vec<Effect> {
        let dids: Vec<String> = if let Some(b) = &self.follows {
            (b.selected..=b.selected + 1)
                .filter_map(|i| b.accounts.get(i).map(|p| p.did.clone()))
                .collect()
        } else {
            match self.active() {
                TabId::Candidates => (self.idx..=self.idx + 1)
                    .filter_map(|i| self.list.get(i).map(|p| p.did.clone()))
                    .collect(),
                TabId::Following if self.in_post => (self.cur..=self.cur + 1)
                    .filter_map(|i| self.items.get(i).map(|it| it.author.did.clone()))
                    .collect(),
                _ => return Vec::new(),
            }
        };
        dids.into_iter()
            .filter_map(|did| self.fetch_profile_if_needed(did, now, retry))
            .collect()
    }

    /// Profile and recent posts for the current and next author (follows browser, candidates
    /// tab, or detail view).
    pub fn prefetch(&mut self, now: Now) -> Vec<Effect> {
        self.prefetch_inner(now, false)
    }

    /// Handles `↑`/`↓`/`PgUp`/`PgDn` scrolling for the right panel.
    fn scroll_keys(&mut self, code: KeyCode, now: Now) -> bool {
        let page = self.right_avail(now).saturating_sub(2).max(1);
        match code {
            KeyCode::Up => self.scroll = self.scroll.saturating_sub(1),
            KeyCode::Down => self.scroll += 1,
            KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(page),
            KeyCode::PageDown => self.scroll += page,
            _ => return false,
        }
        self.clamp_scroll(now);
        true
    }

    // ------------------------------------------------------------------ input

    pub fn on_key(&mut self, key: KeyEvent, now: Now) -> Vec<Effect> {
        if self.composing {
            return self.compose_key(key, now);
        }
        let ctrl_c =
            key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL);
        if self.show_help {
            self.show_help = false;
            if ctrl_c {
                return self.quit_key();
            }
            return self.flush_pending_if_ready(now);
        }
        if self.picking.is_some() && !ctrl_c {
            let mut effects = self.pick_key(key.code);
            effects.extend(self.flush_pending_if_ready(now));
            return effects;
        }
        if self.follows.is_some() && !ctrl_c {
            let mut effects = self.follows_key(key.code, now);
            effects.extend(self.flush_pending_if_ready(now));
            return effects;
        }
        if ctrl_c || (key.code == KeyCode::Char('q') && key.modifiers.is_empty()) {
            return self.quit_key();
        }
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return Vec::new();
        }
        if self.pending.is_some() {
            // the remote action is done; only the local save is outstanding
            return match (key.code, self.pending.clone()) {
                (KeyCode::Char('r'), Some(msg)) => self.apply_act(msg, now),
                _ => Vec::new(),
            };
        }
        let confirm = std::mem::take(&mut self.confirm);
        if self.busy {
            return Vec::new();
        }
        match key.code {
            KeyCode::Char('?') => {
                self.show_help = true;
                return Vec::new();
            }
            KeyCode::Char('u') => return self.unfollow_key(&confirm),
            KeyCode::Char('F') => return self.open_follows(),
            KeyCode::Char('n') if self.has_timeline => {
                self.start_compose(None, None);
                return Vec::new();
            }
            KeyCode::Char('r') if self.has_timeline => {
                if let Some(it) = self.selected() {
                    self.start_compose(Some(it), None);
                }
                return Vec::new();
            }
            KeyCode::Char('t') if self.has_timeline => {
                if let Some(it) = self.selected().filter(|it| !it.uri.is_empty()) {
                    self.start_compose(None, Some(it));
                }
                return Vec::new();
            }
            KeyCode::Char('h') if self.has_timeline => {
                return self.like_key();
            }
            KeyCode::Char('o') if self.has_timeline => {
                self.open_key(now);
                return Vec::new();
            }
            KeyCode::Char('i') if self.has_timeline => return self.open_images(now),
            KeyCode::Char('R') if self.has_timeline => {
                let mut effects = self.refresh_key(now);
                effects.extend(self.prefetch(now));
                return effects;
            }
            KeyCode::Tab if self.tabs.len() > 1 => {
                self.tab = (self.tab + 1) % self.tabs.len();
                self.scroll = 0;
                self.clear_status();
                self.err = None;
                let mut effects = self.flush_pending_if_ready(now);
                effects.extend(self.prefetch(now));
                return effects;
            }
            _ => {}
        }
        if self.active() == TabId::Candidates {
            if self.loading {
                return Vec::new();
            }
            let effects = self.cand_key(key.code, now);
            self.clamp_scroll(now);
            return effects;
        }
        let effects = self.browse_key(key.code, &confirm, now);
        self.clamp_scroll(now);
        effects
    }

    fn cand_key(&mut self, code: KeyCode, now: Now) -> Vec<Effect> {
        if self.scroll_keys(code, now) {
            return Vec::new();
        }
        let target = match code {
            KeyCode::Left => Some(self.idx.saturating_sub(1)),
            KeyCode::Char('h') if !self.has_timeline => Some(self.idx.saturating_sub(1)),
            KeyCode::Right => Some(self.idx + 1),
            KeyCode::Char('l') if !self.has_timeline => Some(self.idx + 1),
            KeyCode::Home => Some(0),
            KeyCode::End => Some(self.list.len().saturating_sub(1)),
            _ => None,
        };
        if let Some(i) = target {
            // allow idx == list.len() for the "All caught up" state
            self.idx = i.min(self.list.len());
            self.scroll = 0;
            self.clear_status();
            self.err = None;
            return self.prefetch(now);
        }
        match code {
            KeyCode::Enter if self.has_timeline => {
                self.open_key(now);
                return Vec::new();
            }
            KeyCode::Char('U') => return self.undo_key(now),
            KeyCode::Char(c @ ('b' | 'f' | 'k' | 's')) => {
                let Some(p) = self.subject() else {
                    return Vec::new();
                };
                let decision = match c {
                    'b' => crate::store::BLOCKED,
                    'f' => crate::store::FOLLOWED,
                    'k' => crate::store::KEPT,
                    _ => crate::store::SKIPPED,
                };
                return self.decide_key(p, decision, now);
            }
            _ => {}
        }
        Vec::new()
    }

    fn browse_key(&mut self, code: KeyCode, confirm: &str, now: Now) -> Vec<Effect> {
        if self.in_post && self.scroll_keys(code, now) {
            return Vec::new();
        }
        let rows = (self.avail() / (PREVIEW_LINES + 2)).max(1);
        let last = self.items.len().saturating_sub(1);
        let target = match code {
            KeyCode::Up => Some(self.cur.saturating_sub(1)),
            KeyCode::Down => Some(self.cur + 1),
            KeyCode::Home => Some(0),
            KeyCode::End => Some(last),
            KeyCode::PageUp => Some(self.cur.saturating_sub(rows)),
            KeyCode::PageDown => Some(self.cur + rows),
            KeyCode::Left if self.in_post => Some(self.cur.saturating_sub(1)),
            KeyCode::Right if self.in_post => Some(self.cur + 1),
            KeyCode::Right => {
                if !self.items.is_empty() {
                    self.in_post = true;
                    self.scroll = 0;
                }
                None
            }
            KeyCode::Enter => {
                self.open_key(now);
                None
            }
            KeyCode::Esc | KeyCode::Backspace => {
                self.in_post = false;
                self.scroll = 0;
                self.ensure_visible(now);
                None
            }
            KeyCode::Char('U') => return self.undo_key(now),
            KeyCode::Char('d') => return self.delete_key(confirm, now),
            KeyCode::Char(c @ ('b' | 'f' | 'k')) => {
                let effects = self.decision_key(c, confirm, now);
                if !effects.is_empty() {
                    return effects;
                }
                None
            }
            _ => None,
        };
        if let Some(i) = target {
            self.cur = i.min(last);
            self.scroll = 0;
            self.clear_status();
            self.err = None;
            self.ensure_visible(now);
        }
        let mut effects = self.maybe_load_more();
        if !self.in_post {
            effects.extend(self.flush_pending_if_ready(now));
        }
        effects.extend(self.prefetch(now));
        effects
    }

    /// `q` / Ctrl+C: quit, unless an action is running (wait for it) or its decision has
    /// not been saved yet (retry first).
    fn quit_key(&mut self) -> Vec<Effect> {
        if self.pending.is_some() {
            self.set_sticky_status(
                "decision has not been saved; press r to retry saving before quitting",
            );
            return Vec::new();
        }
        if self.busy {
            self.quitting = true;
            self.set_sticky_status("finishing action before quitting…");
            return Vec::new();
        }
        vec![Effect::Quit]
    }

    // ------------------------------------------------------------------ follows browser

    /// `F`: browse the accounts the author on screen follows.
    fn open_follows(&mut self) -> Vec<Effect> {
        let Some(actor) = self.subject() else {
            return Vec::new();
        };
        let req = self.id();
        self.follows = Some(FollowsBrowser {
            req,
            actor,
            accounts: Vec::new(),
            cursor: String::new(),
            selected: 0,
            loading: false,
            loaded: false,
        });
        self.scroll = 0;
        self.err = None;
        self.clear_status();
        self.load_follows()
    }

    fn load_follows(&mut self) -> Vec<Effect> {
        let Some(b) = self.follows.as_mut() else {
            return Vec::new();
        };
        if b.loading {
            return Vec::new();
        }
        b.loading = true;
        vec![Effect::LoadFollows {
            req: b.req,
            actor: b.actor.did.clone(),
            cursor: b.cursor.clone(),
        }]
    }

    fn follows_key(&mut self, code: KeyCode, now: Now) -> Vec<Effect> {
        if self.scroll_keys(code, now) {
            return Vec::new();
        }
        let target = {
            let Some(b) = self.follows.as_ref() else {
                return Vec::new();
            };
            match code {
                KeyCode::Left | KeyCode::Char('h') => Some(b.selected.saturating_sub(1)),
                KeyCode::Right | KeyCode::Char('l') => Some(b.selected + 1),
                KeyCode::Home => Some(0),
                KeyCode::End => Some(b.accounts.len().saturating_sub(1)),
                _ => None,
            }
        };
        if let Some(i) = target {
            let need_more = {
                let b = self.follows.as_mut().unwrap();
                b.selected = i.min(b.accounts.len().saturating_sub(1));
                b.loaded && !b.cursor.is_empty() && b.selected + 2 >= b.accounts.len()
            };
            self.scroll = 0;
            self.clear_status();
            self.err = None;
            let mut effects = self.prefetch(now);
            if need_more {
                effects.extend(self.load_follows());
            }
            return effects;
        }
        match code {
            KeyCode::Char('?') => {
                self.show_help = true;
            }
            KeyCode::Esc | KeyCode::Backspace | KeyCode::Char('q') => {
                self.follows = None;
                self.err = None;
                self.scroll = 0;
            }
            KeyCode::Char('R') => {
                let mut effects = self.prefetch_inner(now, true);
                let need_load = self
                    .follows
                    .as_ref()
                    .is_some_and(|b| !b.loaded || !b.cursor.is_empty());
                if need_load {
                    effects.extend(self.load_follows());
                }
                if !effects.is_empty() || self.err.is_some() {
                    self.err = None;
                }
                return effects;
            }
            KeyCode::Enter | KeyCode::Char('o') => {
                if let Some(p) = self
                    .follows
                    .as_ref()
                    .and_then(|b| b.accounts.get(b.selected))
                {
                    return vec![Effect::Open {
                        urls: vec![format!("https://bsky.app/profile/{}", p.did)],
                        status: format!("opened @{}'s profile", p.handle),
                        err_prefix: "open profile",
                    }];
                }
            }
            _ => {}
        }
        Vec::new()
    }

    /// `o` / Enter: offer the selected post's links.
    fn open_key(&mut self, now: Now) {
        let Some(it) = self.selected() else {
            return;
        };
        let links = post_links(&it);
        if links.is_empty() {
            self.set_status("nothing to open", now);
            return;
        }
        self.picking = Some(links);
        self.pick_index = 0;
        self.clear_status();
        self.err = None;
    }

    /// `i`: open the selected post's images in the browser.
    fn open_images(&mut self, now: Now) -> Vec<Effect> {
        let urls = self.selected().map(|it| it.post.images).unwrap_or_default();
        if urls.is_empty() {
            self.set_status("this post has no images", now);
            return Vec::new();
        }
        let status = format!("opened {} image(s) in your browser", urls.len());
        vec![Effect::Open {
            urls,
            status,
            err_prefix: "open image",
        }]
    }

    /// Navigates the picker and opens the highlighted link.
    fn pick_key(&mut self, code: KeyCode) -> Vec<Effect> {
        let Some(links) = &self.picking else {
            return Vec::new();
        };
        match code {
            KeyCode::Up | KeyCode::Left => self.pick_index = self.pick_index.saturating_sub(1),
            KeyCode::Down | KeyCode::Right => {
                self.pick_index = (self.pick_index + 1).min(links.len() - 1)
            }
            KeyCode::Enter | KeyCode::Char('o') => {
                let link = links[self.pick_index].clone();
                self.picking = None;
                return vec![Effect::Open {
                    urls: vec![link.url],
                    status: format!("opened {}", link.label),
                    err_prefix: "open link",
                }];
            }
            KeyCode::Esc | KeyCode::Backspace => self.picking = None,
            _ => {}
        }
        Vec::new()
    }

    /// `R` jumps to the top, where new posts land: insert what the header announced, or
    /// start a check (or ask an already-running one to apply when it finishes).
    fn refresh_key(&mut self, now: Now) -> Vec<Effect> {
        self.cur = 0;
        self.list_top = 0;
        self.unseen_above = 0;
        self.in_post = false;
        if self.active() == TabId::Following {
            self.scroll = 0;
        }
        if !self.new_posts.is_empty() {
            return self.apply_pending(now);
        }
        self.start_check(true)
    }

    /// Fetches the next timeline page when the cursor nears the end.
    fn maybe_load_more(&mut self) -> Vec<Effect> {
        if !self.has_timeline
            || self.tl_cursor.is_empty()
            || self.more_busy
            || self.follow_loading
            || self.items.len().saturating_sub(self.cur) > LOAD_MORE_WITHIN
        {
            return Vec::new();
        }
        self.more_busy = true;
        let id = self.id();
        self.page_req = Some(id);
        vec![Effect::LoadPage {
            id,
            cursor: self.tl_cursor.clone(),
        }]
    }

    // ------------------------------------------------------------------ checks

    /// Starts a read-only check for posts newer than what is shown or pending.
    pub(super) fn start_check(&mut self, manual: bool) -> Vec<Effect> {
        if !self.has_timeline {
            return Vec::new();
        }
        if self.follow_loading {
            if manual {
                self.set_sticky_status("still loading the timeline");
            }
            return Vec::new();
        }
        if self.checking {
            if manual {
                // a check is already running: show its result as soon as it lands
                self.apply_when_done = true;
                self.set_sticky_status("checking for new posts…");
            }
            return Vec::new();
        }
        let known: HashSet<String> = self
            .items
            .iter()
            .chain(self.new_posts.iter())
            .map(FeedItem::key)
            .collect();
        self.checking = true;
        if manual {
            self.set_sticky_status("checking for new posts…");
        }
        let id = self.id();
        self.check_req = Some(id);
        vec![Effect::Check { id, manual, known }]
    }

    /// Inserts the held-back posts at the top. The post being read stays selected, unless
    /// the reader is at the very top, where the newest post becomes the selection.
    fn apply_pending(&mut self, now: Now) -> Vec<Effect> {
        let n = self.new_posts.len();
        if n == 0 {
            self.set_status("no new posts", now);
            return Vec::new();
        }
        let at_top = self.cur == 0 && self.list_top == 0 && !self.in_post;
        let mut items = std::mem::take(&mut self.new_posts);
        if self.motion {
            for it in &items {
                self.fresh.insert(it.key(), now.mono);
            }
        }
        items.append(&mut self.items);
        self.items = items;
        if !at_top {
            self.cur += n;
            self.list_top += n;
            self.unseen_above += n;
        } else {
            self.unseen_above = 0;
        }
        let mut status = if n == 1 {
            "1 new post".into()
        } else {
            format!("{n} new posts")
        };
        if self.new_gap {
            status.push_str(" (more arrived than could be fetched; the newest are shown)");
        }
        self.set_status(status, now);
        self.new_gap = false;
        self.ensure_visible(now);
        let mut effects = self.schedule_anim();
        effects.extend(self.prefetch(now));
        effects
    }

    pub(super) fn schedule_anim(&mut self) -> Vec<Effect> {
        if !self.motion || (self.fresh.is_empty() && self.like_pulses.is_empty()) || self.animating
        {
            return Vec::new();
        }
        self.animating = true;
        vec![Effect::ScheduleAnim]
    }

    /// Bright highlight colour for a freshly liked post's `♥`, or `None` once settled.
    pub fn like_pulse_color(&self, uri: &str, now: Now) -> Option<ratatui::style::Color> {
        if !self.motion || !self.theme.color || self.theme.like_pulse.is_empty() {
            return None;
        }
        let t = self.like_pulses.get(uri)?;
        let age = now.mono.saturating_duration_since(*t);
        if age >= LIKE_PULSE_FOR {
            return None;
        }
        let n = self.theme.like_pulse.len();
        let i = ((age.as_millis() * n as u128) / LIKE_PULSE_FOR.as_millis()) as usize;
        Some(self.theme.like_pulse[i.min(n - 1)])
    }

    /// Highlight style for a post inserted at `t`, or `None` once it has faded.
    pub fn fresh_color(&self, key: &str, now: Now) -> Option<ratatui::style::Color> {
        if !self.motion {
            return None;
        }
        let t = self.fresh.get(key)?;
        let age = now.mono.saturating_duration_since(*t);
        if age >= FRESH_FOR || self.theme.fresh.is_empty() || !self.theme.color {
            return None;
        }
        let n = self.theme.fresh.len();
        let i = ((age.as_millis() * n as u128) / FRESH_FOR.as_millis()) as usize;
        Some(self.theme.fresh[i.min(n - 1)])
    }

    /// Whether `key` is still inside its highlight window (even if the theme has no colour).
    pub fn is_fresh(&self, key: &str, now: Now) -> bool {
        self.motion
            && self
                .fresh
                .get(key)
                .is_some_and(|t| now.mono.saturating_duration_since(*t) < FRESH_FOR)
    }

    // ------------------------------------------------------------------ results

    pub fn on_msg(&mut self, msg: Msg, now: Now) -> Vec<Effect> {
        match msg {
            Msg::CandidatesLoaded { result } => {
                self.loading = false;
                match result {
                    Ok((list, ctxs)) => {
                        self.list = list;
                        self.ctxs = ctxs;
                    }
                    Err(e) => self.err = Some(e),
                }
                self.prefetch(now)
            }
            Msg::Resize(w, h) => {
                if w != self.width {
                    self.clips.borrow_mut().clear(); // wrapped for the old width
                    self.post_clips.borrow_mut().clear(); // wrapped for the old width
                }
                self.width = w;
                self.height = h;
                self.ensure_visible(now);
                self.clamp_scroll(now);
                Vec::new()
            }
            Msg::SpinTick => {
                self.spin_frame = self.spin_frame.wrapping_add(1);
                Vec::new()
            }
            Msg::AuditFailed(e) => {
                tracing::warn!("audit log write failed");
                if self.err.is_none() {
                    self.err = Some(format!("audit log: {e}"));
                }
                Vec::new()
            }
            Msg::AnimTick => {
                self.animating = false;
                self.fresh
                    .retain(|_, t| now.mono.saturating_duration_since(*t) < FRESH_FOR);
                self.like_pulses
                    .retain(|_, t| now.mono.saturating_duration_since(*t) < LIKE_PULSE_FOR);
                self.schedule_anim()
            }
            Msg::StatusTick => {
                if let Some(at) = self.status_at
                    && now.mono.saturating_duration_since(at) >= self.status_lifetime()
                {
                    self.clear_status();
                }
                Vec::new()
            }
            Msg::RefreshTick => self.start_check(false),
            Msg::Profile { did, req, result } => {
                if req != 0 && self.profile_req_ids.get(&did).copied() != Some(req) {
                    return Vec::new();
                }
                match result {
                    Ok(p) => {
                        self.retry_profiles.remove(&did);
                        self.profiles.insert(did.clone(), ProfileSlot::Loaded(p));
                        self.profile_at.insert(did, now.mono);
                    }
                    Err(e) => {
                        if matches!(self.profiles.get(&did), Some(ProfileSlot::Loading)) {
                            self.profiles.remove(&did);
                            self.profile_at.remove(&did);
                        } else {
                            self.retry_profiles.insert(did);
                        }
                        self.err = Some(e);
                    }
                }
                self.clamp_scroll(now);
                Vec::new()
            }
            Msg::Posts { did, req, result } => {
                if req != 0 && self.posts_req_ids.get(&did).copied() != Some(req) {
                    return Vec::new();
                }
                match result {
                    Ok(p) => {
                        self.retry_posts.remove(&did);
                        self.posts.insert(did.clone(), PostsSlot::Loaded(p));
                        self.posts_at.insert(did, now.mono);
                    }
                    Err(e) => {
                        if matches!(self.posts.get(&did), Some(PostsSlot::Loading)) {
                            self.posts.remove(&did);
                            self.posts_at.remove(&did);
                        } else {
                            self.retry_posts.insert(did);
                        }
                        self.err = Some(e);
                    }
                }
                self.clamp_scroll(now);
                Vec::new()
            }
            Msg::Act(msg) => self.apply_act(*msg, now),
            Msg::Posted(msg) => self.apply_posted(*msg, now),
            Msg::Liked(msg) => self.apply_liked(*msg, now),
            Msg::Deleted(msg) => self.apply_deleted(*msg, now),
            Msg::Paste(text) => {
                if self.composing && !self.busy {
                    self.input.insert_str(&text);
                    self.err = None;
                }
                Vec::new()
            }
            Msg::FollowsPage { req, result } => {
                let Some(b) = self.follows.as_mut().filter(|b| b.req == req) else {
                    return Vec::new();
                };
                b.loading = false;
                match result {
                    Err(e) => self.err = Some(format!("load following: {e}")),
                    Ok((accounts, cursor)) => {
                        b.accounts.extend(accounts);
                        b.cursor = cursor;
                        b.loaded = true;
                        self.err = None;
                        return self.prefetch(now);
                    }
                }
                Vec::new()
            }
            Msg::OpenDone {
                result,
                status,
                err_prefix,
            } => {
                match result {
                    Ok(()) => self.set_status(status, now),
                    Err(e) => self.err = Some(format!("{err_prefix}: {e}")),
                }
                Vec::new()
            }
            Msg::Page { id, result } => {
                if self.page_req != Some(id) {
                    return Vec::new(); // stale: superseded or already answered
                }
                self.page_req = None;
                if self.follow_loading && self.status == "still loading the timeline" {
                    self.clear_status();
                }
                self.follow_loading = false;
                self.more_busy = false;
                match result {
                    Err(e) => self.err = Some(e),
                    Ok((items, cursor)) => {
                        self.items.extend(items);
                        self.tl_cursor = cursor;
                        self.ensure_visible(now);
                    }
                }
                self.prefetch(now)
            }
            Msg::Check { id, manual, result } => {
                if self.check_req != Some(id) {
                    return Vec::new();
                }
                self.check_req = None;
                self.on_check(manual, result, now)
            }
        }
    }

    fn on_check(
        &mut self,
        manual: bool,
        result: Result<CheckOutcome, String>,
        now: Now,
    ) -> Vec<Effect> {
        self.checking = false;
        let manual = manual || self.apply_when_done;
        self.apply_when_done = false;
        let outcome = match result {
            Ok(o) => o,
            Err(e) => {
                let mut effects = Vec::new();
                // A background check retries every interval: audit a failure when it starts
                // or changes, not once per tick while the same problem persists. Manual
                // failures are always audited.
                let repeat = self.refresh_err.as_deref() == Some(e.as_str());
                if manual || !repeat {
                    effects.push(Effect::Audit(Box::new(AuditEvent {
                        action: "refresh".into(),
                        did: self.me_did.clone(),
                        handle: self.me_handle.clone(),
                        source: "tui:following".into(),
                        detail: if manual {
                            "manual refresh (R)"
                        } else {
                            "background check"
                        }
                        .into(),
                        error: e.clone(),
                        ..Default::default()
                    })));
                }
                if manual {
                    self.clear_status();
                    self.err = Some(format!("refresh: {e}"));
                } else {
                    self.refresh_err = Some(e);
                }
                return effects;
            }
        };
        self.refresh_err = None;
        // Deduplicate against what is shown and what is already pending.
        let have: HashSet<String> = self
            .items
            .iter()
            .chain(self.new_posts.iter())
            .map(FeedItem::key)
            .collect();
        let mut seen = HashSet::new();
        let mut fresh: Vec<FeedItem> = outcome
            .items
            .into_iter()
            .filter(|it| !have.contains(&it.key()) && seen.insert(it.key()))
            .collect();
        self.merge_candidates(&fresh);
        fresh.append(&mut self.new_posts);
        self.new_posts = fresh;
        self.new_gap |= outcome.gap;
        if manual || self.can_insert_above() {
            if manual {
                // R means "take me to the top", even if you moved while the check ran
                self.cur = 0;
                self.list_top = 0;
                self.unseen_above = 0;
                self.in_post = false;
                self.scroll = 0;
            }
            return self.apply_pending(now);
        }
        Vec::new()
    }

    /// Adds authors of newly reposted posts to the Reposts queue at the end, so the
    /// account being reviewed does not move.
    fn merge_candidates(&mut self, items: &[FeedItem]) {
        if self.loading {
            return;
        }
        if let Some(rc) = &mut self.ctxs {
            merge_repost_candidates_with(
                &self.me_did,
                &self.state.entries,
                &mut self.list,
                rc,
                items,
                self.backlog,
            );
        }
    }
}

/// Lays hint items out on one line if they fit in `width`, otherwise wraps them.
pub fn wrap_items(items: &[String], width: usize) -> Vec<String> {
    if width == 0 {
        return vec![items.join(" · ")];
    }
    for sep in [" · ", "  "] {
        let h = items.join(sep);
        if crate::termtext::width(&h) <= width {
            return vec![h];
        }
    }
    let mut lines = Vec::new();
    let mut cur = String::new();
    for it in items {
        if cur.is_empty() {
            cur = it.clone();
        } else if crate::termtext::width(&cur) + 2 + crate::termtext::width(it) <= width {
            cur.push_str("  ");
            cur.push_str(it);
        } else {
            lines.push(std::mem::replace(&mut cur, it.clone()));
        }
    }
    lines.push(cur);
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;

    pub(crate) fn item(rkey: &str, by: &str) -> FeedItem {
        let mut it = FeedItem {
            uri: format!("at://did:x/app.bsky.feed.post/{rkey}"),
            by: by.into(),
            ..Default::default()
        };
        it.post.text = format!("post {rkey}");
        it.author.handle = "x.test".into();
        it
    }

    fn app() -> FeedApp {
        let mut a = FeedApp::new(
            Theme::named("dark", true, true),
            Duration::from_secs(30),
            "did:me",
            "me.test",
            State::new(tempfile::tempdir().unwrap().keep().join("state.json")),
        );
        a.width = 100;
        a.height = 40;
        a
    }

    fn loaded(n: usize) -> FeedApp {
        let mut a = app();
        let eff = a.start();
        let Effect::LoadPage { id, .. } = eff[0].clone() else {
            panic!()
        };
        let items = (0..n).map(|i| item(&format!("old{i}"), "")).collect();
        a.on_msg(
            Msg::Page {
                id,
                result: Ok((items, "next".into())),
            },
            Now::current(),
        );
        a.on_msg(
            Msg::CandidatesLoaded {
                result: Ok((Vec::new(), Some(HashMap::new()))),
            },
            Now::current(),
        );
        a
    }

    fn key(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }

    fn check_id(eff: &[Effect]) -> u64 {
        match eff {
            [Effect::Check { id, .. }] => *id,
            other => panic!("expected a check, got {other:?}"),
        }
    }

    fn outcome(rkeys: &[&str], gap: bool) -> CheckOutcome {
        CheckOutcome {
            items: rkeys.iter().map(|k| item(k, "")).collect(),
            gap,
        }
    }

    #[test]
    fn initial_load_then_ignores_stale_page() {
        let mut a = app();
        let eff = a.start();
        assert_eq!(eff.len(), 2);
        assert_eq!(eff[1], Effect::LoadCandidates);
        let Effect::LoadPage { id, cursor } = eff[0].clone() else {
            panic!()
        };
        assert_eq!(cursor, "");
        assert!(a.follow_loading && a.needs_spin());
        a.on_msg(
            Msg::Page {
                id: id + 99,
                result: Ok((vec![item("x", "")], String::new())),
            },
            Now::current(),
        );
        assert!(
            a.items.is_empty() && a.follow_loading,
            "unknown id is ignored"
        );
        a.on_msg(
            Msg::Page {
                id,
                result: Ok((vec![item("a", ""), item("b", "")], "c".into())),
            },
            Now::current(),
        );
        assert_eq!(
            (a.items.len(), a.tl_cursor.as_str(), a.follow_loading),
            (2, "c", false)
        );
        a.on_msg(
            Msg::Page {
                id,
                result: Ok((vec![item("late", "")], String::new())),
            },
            Now::current(),
        );
        assert_eq!(a.items.len(), 2, "answered ids are ignored");
    }

    #[test]
    fn navigation_clamps_and_clears_messages() {
        let mut a = loaded(5);
        a.status = "s".into();
        a.err = Some("e".into());
        a.on_key(key(KeyCode::Up), Now::current());
        assert_eq!(a.cur, 0);
        assert!(a.status.is_empty() && a.err.is_none());
        a.on_key(key(KeyCode::Down), Now::current());
        a.on_key(key(KeyCode::Down), Now::current());
        assert_eq!(a.cur, 2);
        a.on_key(key(KeyCode::End), Now::current());
        assert_eq!(a.cur, 4);
        a.on_key(key(KeyCode::Down), Now::current());
        assert_eq!(a.cur, 4);
        a.on_key(key(KeyCode::Home), Now::current());
        assert_eq!(a.cur, 0);
    }

    #[test]
    fn load_more_near_the_end_only_once() {
        let mut a = loaded(20);
        assert!(
            a.on_key(key(KeyCode::Down), Now::current()).is_empty(),
            "far from the end"
        );
        a.cur = 12;
        let eff = a.on_key(key(KeyCode::Down), Now::current());
        let [Effect::LoadPage { id, cursor }] = &eff[..] else {
            panic!("{eff:?}")
        };
        assert_eq!(cursor, "next");
        assert!(a.more_busy);
        assert!(
            a.on_key(key(KeyCode::Down), Now::current()).is_empty(),
            "no overlapping load"
        );
        let id = *id;
        a.on_msg(
            Msg::Page {
                id,
                result: Ok((
                    (0..5).map(|i| item(&format!("p2-{i}"), "")).collect(),
                    String::new(),
                )),
            },
            Now::current(),
        );
        assert_eq!(
            (a.items.len(), a.more_busy, a.tl_cursor.as_str()),
            (25, false, "")
        );
        a.cur = 24;
        assert!(
            a.on_key(key(KeyCode::Down), Now::current()).is_empty(),
            "cursor ended"
        );
    }

    #[test]
    fn quit_keys() {
        let mut a = loaded(1);
        assert_eq!(
            a.on_key(key(KeyCode::Char('q')), Now::current()),
            [Effect::Quit]
        );
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(a.on_key(ctrl_c, Now::current()), [Effect::Quit]);
    }

    #[test]
    fn background_result_inserts_immediately_at_the_top() {
        let mut a = loaded(3);
        let now = Now::current();
        let id = check_id(&a.on_msg(Msg::RefreshTick, now));
        assert!(a.checking);
        let eff = a.on_msg(
            Msg::Check {
                id,
                manual: false,
                result: Ok(outcome(&["n2", "n1"], false)),
            },
            now,
        );
        assert_eq!(
            a.items
                .iter()
                .map(|i| i.uri.rsplit('/').next().unwrap())
                .collect::<Vec<_>>(),
            ["n2", "n1", "old0", "old1", "old2"]
        );
        assert_eq!(a.cur, 0);
        assert_eq!(a.status, "2 new posts");
        assert_eq!(
            eff,
            [Effect::ScheduleAnim],
            "motion mode animates the highlight"
        );
        assert!(a.new_posts.is_empty() && !a.checking);
    }

    #[test]
    fn background_result_inserts_above_viewport_when_scrolled() {
        let mut a = loaded(10);
        let now = Now::current();
        a.on_key(key(KeyCode::Down), now);
        a.on_key(key(KeyCode::Down), now);
        let id = check_id(&a.on_msg(Msg::RefreshTick, now));
        a.on_msg(
            Msg::Check {
                id,
                manual: false,
                result: Ok(outcome(&["n1"], false)),
            },
            now,
        );
        assert_eq!(
            (a.items.len(), a.new_posts.len(), a.cur, a.unseen_above),
            (11, 0, 3, 1),
            "silently inserted above viewport, selection preserved"
        );
        assert_eq!(a.status, "1 new post");
        // a second check inserts another post above the viewport
        let id = check_id(&a.on_msg(Msg::RefreshTick, now));
        a.on_msg(
            Msg::Check {
                id,
                manual: false,
                result: Ok(outcome(&["n2"], false)),
            },
            now,
        );
        assert_eq!(
            (a.items.len(), a.cur, a.unseen_above),
            (12, 4, 2),
            "unseen_above accumulates"
        );
        assert_eq!(a.items[0].uri.rsplit('/').next(), Some("n2"));
        assert_eq!(a.items[1].uri.rsplit('/').next(), Some("n1"));

        // Scrolling up into the newly inserted posts shrinks unseen_above and clears at top.
        a.on_key(key(KeyCode::Home), now);
        assert_eq!((a.cur, a.list_top, a.unseen_above), (0, 0, 0));

        // Scrolled down again with unseen_above > 0: R jumps to top and clears it.
        a.on_key(key(KeyCode::Down), now);
        a.on_key(key(KeyCode::Down), now);
        let id = check_id(&a.on_msg(Msg::RefreshTick, now));
        a.on_msg(
            Msg::Check {
                id,
                manual: false,
                result: Ok(outcome(&["n3"], false)),
            },
            now,
        );
        assert_eq!(a.unseen_above, 1);
        a.on_key(key(KeyCode::Char('R')), now);
        assert_eq!((a.cur, a.list_top, a.unseen_above), (0, 0, 0));
    }

    #[test]
    fn held_posts_auto_flush_when_returning_to_following_list() {
        let now = Now::current();

        // 1. Held during in_post, flushed on Esc.
        let mut a = loaded(4);
        a.on_key(key(KeyCode::Down), now);
        a.on_key(key(KeyCode::Right), now);
        assert!(a.in_post);
        let id = check_id(&a.on_msg(Msg::RefreshTick, now));
        a.on_msg(
            Msg::Check {
                id,
                manual: false,
                result: Ok(outcome(&["p1"], false)),
            },
            now,
        );
        assert_eq!(a.new_posts.len(), 1);
        a.on_key(key(KeyCode::Esc), now);
        assert!(!a.in_post);
        assert!(a.new_posts.is_empty());
        assert_eq!((a.items.len(), a.cur, a.unseen_above), (5, 2, 1));

        // 2. Held during show_help, flushed when dismissed.
        let mut a = loaded(4);
        a.on_key(key(KeyCode::Char('?')), now);
        assert!(a.show_help);
        let id = check_id(&a.on_msg(Msg::RefreshTick, now));
        a.on_msg(
            Msg::Check {
                id,
                manual: false,
                result: Ok(outcome(&["p2"], false)),
            },
            now,
        );
        assert_eq!(a.new_posts.len(), 1);
        a.on_key(key(KeyCode::Char(' ')), now);
        assert!(!a.show_help);
        assert!(a.new_posts.is_empty());
        assert_eq!((a.items.len(), a.cur, a.unseen_above), (5, 0, 0));

        // 3. Held during composing, flushed on Esc.
        let mut a = loaded(4);
        a.on_key(key(KeyCode::Char('n')), now);
        assert!(a.composing);
        let id = check_id(&a.on_msg(Msg::RefreshTick, now));
        a.on_msg(
            Msg::Check {
                id,
                manual: false,
                result: Ok(outcome(&["p3"], false)),
            },
            now,
        );
        assert_eq!(a.new_posts.len(), 1);
        a.on_key(key(KeyCode::Esc), now);
        assert!(!a.composing);
        assert!(a.new_posts.is_empty());
        assert_eq!(a.items.len(), 5);

        // 4. Held on Reposts tab, flushed when switching back via Tab.
        let mut a = loaded(4);
        a.on_key(key(KeyCode::Tab), now);
        assert_eq!(a.active(), TabId::Candidates);
        let id = check_id(&a.on_msg(Msg::RefreshTick, now));
        a.on_msg(
            Msg::Check {
                id,
                manual: false,
                result: Ok(outcome(&["p4"], false)),
            },
            now,
        );
        assert_eq!(a.new_posts.len(), 1);
        a.on_key(key(KeyCode::Tab), now);
        assert_eq!(a.active(), TabId::Following);
        assert!(a.new_posts.is_empty());
        assert_eq!(a.items.len(), 5);
    }

    #[test]
    fn insertion_is_blocked_while_detail_or_composer_is_open() {
        let mut a = loaded(3);
        let now = Now::current();
        for blocker in ["in_post", "composing", "busy"] {
            let id = check_id(&a.on_msg(Msg::RefreshTick, now));
            match blocker {
                "in_post" => a.in_post = true,
                "composing" => a.composing = true,
                _ => a.busy = true,
            }
            a.on_msg(
                Msg::Check {
                    id,
                    manual: false,
                    result: Ok(outcome(&[&format!("b-{blocker}")], false)),
                },
                now,
            );
            assert_eq!(a.new_posts.len(), 1, "{blocker} holds the post back");
            (a.in_post, a.composing, a.busy) = (false, false, false);
            a.new_posts.clear();
        }
    }

    #[test]
    fn dedupes_against_displayed_pending_and_within_the_result() {
        let mut a = loaded(2);
        let now = Now::current();
        a.in_post = true; // modal open: results stay pending
        let id = check_id(&a.on_msg(Msg::RefreshTick, now));
        a.on_msg(
            Msg::Check {
                id,
                manual: false,
                result: Ok(outcome(&["n1", "n1", "old0"], false)),
            },
            now,
        );
        assert_eq!(
            a.new_posts.len(),
            1,
            "duplicate in result and displayed item dropped"
        );
        let id = check_id(&a.on_msg(Msg::RefreshTick, now));
        a.on_msg(
            Msg::Check {
                id,
                manual: false,
                result: Ok(outcome(&["n1", "n0"], false)),
            },
            now,
        );
        assert_eq!(a.new_posts.len(), 2, "already-pending item dropped");
        // identity is URI + reposter: the same post from a second reposter is a new entry
        let id = check_id(&a.on_msg(Msg::RefreshTick, now));
        let mut o = outcome(&[], false);
        o.items.push(item("n0", "r2.test"));
        o.items.push(item("n0", ""));
        a.on_msg(
            Msg::Check {
                id,
                manual: false,
                result: Ok(o),
            },
            now,
        );
        assert_eq!(a.new_posts.len(), 3);
        assert_eq!(a.new_posts[0].by, "r2.test");
    }

    #[test]
    fn checks_know_displayed_and_pending_keys() {
        let mut a = loaded(2);
        a.cur = 1;
        let now = Now::current();
        let id = check_id(&a.on_msg(Msg::RefreshTick, now));
        a.on_msg(
            Msg::Check {
                id,
                manual: false,
                result: Ok(outcome(&["p"], false)),
            },
            now,
        );
        let eff = a.on_msg(Msg::RefreshTick, now);
        let [Effect::Check { known, .. }] = &eff[..] else {
            panic!()
        };
        assert_eq!(known.len(), 3);
        assert!(known.contains("at://did:x/app.bsky.feed.post/p|"));
    }

    #[test]
    fn gap_is_reported_when_inserting() {
        let mut a = loaded(2);
        let now = Now::current();
        let id = check_id(&a.on_msg(Msg::RefreshTick, now));
        a.on_msg(
            Msg::Check {
                id,
                manual: false,
                result: Ok(outcome(&["n"], true)),
            },
            now,
        );
        assert_eq!(
            a.status,
            "1 new post (more arrived than could be fetched; the newest are shown)"
        );
        assert!(!a.new_gap);
    }

    #[test]
    fn r_during_a_check_applies_when_it_lands_and_never_overlaps() {
        let mut a = loaded(4);
        let now = Now::current();
        a.cur = 2;
        let id = check_id(&a.on_msg(Msg::RefreshTick, now));
        assert!(
            a.on_msg(Msg::RefreshTick, now).is_empty(),
            "no second check while one runs"
        );
        assert!(a.on_key(key(KeyCode::Char('R')), now).is_empty());
        assert!(a.apply_when_done && a.status == "checking for new posts…");
        assert_eq!(a.cur, 0, "R jumps to the top immediately");
        a.on_msg(
            Msg::Check {
                id,
                manual: false,
                result: Ok(outcome(&["n"], false)),
            },
            now,
        );
        assert_eq!((a.items.len(), a.cur, a.new_posts.len()), (5, 0, 0));
        assert!(!a.apply_when_done);
    }

    #[test]
    fn r_with_nothing_waiting_starts_a_manual_check_and_reports_none() {
        let mut a = loaded(2);
        let now = Now::current();
        let id = check_id(&a.on_key(key(KeyCode::Char('R')), now));
        assert_eq!(a.status, "checking for new posts…");
        a.on_msg(
            Msg::Check {
                id,
                manual: true,
                result: Ok(outcome(&[], false)),
            },
            now,
        );
        assert_eq!(a.status, "no new posts");
    }

    #[test]
    fn r_while_the_timeline_is_still_loading_does_nothing() {
        let mut a = app();
        a.start();
        assert!(a.on_key(key(KeyCode::Char('R')), Now::current()).is_empty());
        assert_eq!(a.status, "still loading the timeline");
    }

    #[test]
    fn stale_check_results_are_ignored() {
        let mut a = loaded(2);
        let now = Now::current();
        let id = check_id(&a.on_msg(Msg::RefreshTick, now));
        a.on_msg(
            Msg::Check {
                id: id + 1,
                manual: false,
                result: Ok(outcome(&["n"], false)),
            },
            now,
        );
        assert!(a.checking && a.items.len() == 2);
        a.on_msg(
            Msg::Check {
                id,
                manual: false,
                result: Ok(outcome(&[], false)),
            },
            now,
        );
        assert!(!a.checking);
        a.on_msg(
            Msg::Check {
                id,
                manual: false,
                result: Ok(outcome(&["dup"], false)),
            },
            now,
        );
        assert_eq!(a.items.len(), 2, "a repeated answer is ignored");
    }

    #[test]
    fn background_failure_warns_audits_once_and_clears_on_success() {
        let mut a = loaded(2);
        let now = Now::current();
        let fail = |a: &mut FeedApp, msg: &str| {
            let id = check_id(&a.on_msg(Msg::RefreshTick, now));
            a.on_msg(
                Msg::Check {
                    id,
                    manual: false,
                    result: Err(msg.into()),
                },
                now,
            )
        };
        let eff = fail(&mut a, "getTimeline: HTTP 502");
        let [Effect::Audit(ev)] = &eff[..] else {
            panic!("{eff:?}")
        };
        assert_eq!(
            (ev.action.as_str(), ev.source.as_str(), ev.detail.as_str()),
            ("refresh", "tui:following", "background check")
        );
        assert_eq!(
            (
                ev.did.as_str(),
                ev.handle.as_str(),
                ev.error.as_str(),
                ev.ok
            ),
            ("did:me", "me.test", "getTimeline: HTTP 502", false)
        );
        assert_eq!(a.refresh_err.as_deref(), Some("getTimeline: HTTP 502"));
        assert!(
            a.err.is_none(),
            "a background failure is only a header warning"
        );
        assert!(
            fail(&mut a, "getTimeline: HTTP 502").is_empty(),
            "same error is not audited again"
        );
        assert_eq!(
            fail(&mut a, "getTimeline: HTTP 500").len(),
            1,
            "a different error is"
        );
        let id = check_id(&a.on_msg(Msg::RefreshTick, now));
        a.on_msg(
            Msg::Check {
                id,
                manual: false,
                result: Ok(outcome(&[], false)),
            },
            now,
        );
        assert!(a.refresh_err.is_none());
        assert_eq!(
            fail(&mut a, "getTimeline: HTTP 500").len(),
            1,
            "audited again after it cleared"
        );
    }

    #[test]
    fn manual_failure_is_shown_and_always_audited() {
        let mut a = loaded(2);
        let now = Now::current();
        for _ in 0..2 {
            let id = check_id(&a.on_key(key(KeyCode::Char('R')), now));
            let eff = a.on_msg(
                Msg::Check {
                    id,
                    manual: true,
                    result: Err("boom".into()),
                },
                now,
            );
            let [Effect::Audit(ev)] = &eff[..] else {
                panic!("{eff:?}")
            };
            assert_eq!(ev.detail, "manual refresh (R)");
            assert_eq!(a.err.as_deref(), Some("refresh: boom"));
            assert!(a.status.is_empty());
        }
        assert!(
            a.refresh_err.is_none(),
            "a manual failure does not set the background warning"
        );
    }

    #[test]
    fn audit_write_failure_is_surfaced_once() {
        let mut a = loaded(1);
        a.on_msg(Msg::AuditFailed("disk full".into()), Now::current());
        a.on_msg(Msg::AuditFailed("other".into()), Now::current());
        assert_eq!(a.err.as_deref(), Some("audit log: disk full"));
    }

    #[test]
    fn new_post_highlight_fades_over_one_second_with_80ms_ticks() {
        let mut a = loaded(2);
        let t0 = Now::current();
        let id = check_id(&a.on_msg(Msg::RefreshTick, t0));
        a.on_msg(
            Msg::Check {
                id,
                manual: false,
                result: Ok(outcome(&["n"], false)),
            },
            t0,
        );
        let key = a.items[0].key();
        assert!(a.is_fresh(&key, t0) && a.animating);
        let first = a.fresh_color(&key, t0).unwrap();
        let last = a
            .fresh_color(&key, t0.plus(Duration::from_millis(990)))
            .unwrap();
        assert_ne!(first, last, "colour steps along the ramp");
        assert_eq!(first, a.theme.fresh[0]);
        assert_eq!(last, *a.theme.fresh.last().unwrap());
        // ticking keeps scheduling until the highlight expires
        assert_eq!(
            a.on_msg(Msg::AnimTick, t0.plus(ANIM_TICK)),
            [Effect::ScheduleAnim]
        );
        assert!(
            a.on_msg(Msg::AnimTick, t0.plus(Duration::from_millis(1100)))
                .is_empty()
        );
        assert!(a.fresh.is_empty() && !a.animating);
        assert!(
            a.fresh_color(&key, t0.plus(Duration::from_millis(1100)))
                .is_none()
        );
    }

    #[test]
    fn plain_mode_does_not_animate() {
        let mut a = loaded(2);
        a.motion = false;
        let now = Now::current();
        let id = check_id(&a.on_msg(Msg::RefreshTick, now));
        assert!(
            a.on_msg(
                Msg::Check {
                    id,
                    manual: false,
                    result: Ok(outcome(&["n"], false))
                },
                now
            )
            .is_empty()
        );
        assert!(a.fresh.is_empty());
    }

    #[test]
    fn resize_rewraps_and_keeps_selection_visible() {
        let mut a = loaded(30);
        a.cur = 20;
        a.on_msg(Msg::Resize(100, 20), Now::current());
        assert!(a.list_top <= a.cur && a.list_top > 0);
        let used: usize = (a.list_top..=a.cur)
            .map(|i| a.item_height(i, a.list_width(), Now::current()))
            .sum();
        assert!(used <= a.avail());
    }

    #[test]
    fn hints_wrap_on_narrow_terminals() {
        let items: Vec<String> = ["aaaa", "bbbb", "cccc"].map(String::from).to_vec();
        assert_eq!(wrap_items(&items, 100), ["aaaa · bbbb · cccc"]);
        assert_eq!(wrap_items(&items, 12), ["aaaa  bbbb", "cccc"]);
        assert_eq!(wrap_items(&items, 0), ["aaaa · bbbb · cccc"]);
    }

    // ---------------------------------------------------------------- detail view

    fn with_authors(n: usize) -> FeedApp {
        let mut a = loaded(n);
        for (i, it) in a.items.iter_mut().enumerate() {
            it.author.did = format!("did:a{i}");
        }
        a
    }

    fn fetches(eff: &[Effect]) -> Vec<String> {
        eff.iter()
            .filter_map(|e| {
                if let Effect::FetchProfile { did, .. } = e {
                    Some(did.clone())
                } else {
                    None
                }
            })
            .collect()
    }

    #[test]
    fn right_opens_detail_and_prefetches_this_and_the_next_author_once() {
        let mut a = with_authors(5);
        let now = Now::current();
        let eff = a.on_key(key(KeyCode::Right), now);
        assert!(a.in_post);
        assert_eq!(fetches(&eff), ["did:a0", "did:a1"]);
        assert!(a.needs_spin(), "profile and posts are loading");
        assert!(
            fetches(&a.on_key(key(KeyCode::Right), now)) == ["did:a2"],
            "only the new neighbour is fetched"
        );
        assert!(
            fetches(&a.on_key(key(KeyCode::Left), now)).is_empty(),
            "already requested"
        );
        a.on_key(key(KeyCode::Esc), now);
        assert!(!a.in_post);
        assert!(
            fetches(&a.on_key(key(KeyCode::Down), now)).is_empty(),
            "no prefetch from the list"
        );
    }

    #[test]
    fn detail_navigation_steps_through_posts_and_resets_scroll() {
        let mut a = with_authors(5);
        let now = Now::current();
        a.on_key(key(KeyCode::Right), now);
        a.scroll = 3;
        a.on_key(key(KeyCode::Right), now);
        assert_eq!((a.cur, a.scroll), (1, 0));
        a.on_key(key(KeyCode::Left), now);
        assert_eq!(a.cur, 0);
        a.on_key(key(KeyCode::Left), now);
        assert_eq!(a.cur, 0, "clamped at the first post");
        // In post view, Up/Down scroll the right panel instead of changing posts.
        a.height = 12;
        a.posts.insert(
            "did:a0".into(),
            PostsSlot::Loaded(
                (0..15)
                    .map(|i| Post {
                        text: format!("recent post {i}"),
                        ..Default::default()
                    })
                    .collect(),
            ),
        );
        a.on_key(key(KeyCode::Down), now);
        assert_eq!((a.cur, a.scroll), (0, 1));
        a.on_key(key(KeyCode::Up), now);
        assert_eq!((a.cur, a.scroll), (0, 0));
        a.on_key(key(KeyCode::Right), now);
        a.on_key(key(KeyCode::Right), now);
        assert_eq!(a.cur, 2);
        a.on_key(key(KeyCode::End), now);
        assert_eq!(a.cur, 4);
        a.on_key(key(KeyCode::Backspace), now);
        assert!(!a.in_post && a.cur == 4, "the cursor stays where it was");
        a.on_key(key(KeyCode::Right), now);
        a.on_key(key(KeyCode::Right), now);
        assert!(
            a.in_post && a.cur == 4,
            "Right on an empty list tail stays put"
        );
    }

    #[test]
    fn right_with_no_posts_does_nothing() {
        let mut a = app();
        a.follow_loading = false;
        a.on_key(key(KeyCode::Right), Now::current());
        assert!(!a.in_post);
    }

    #[test]
    fn profile_and_posts_results_fill_the_slots_and_errors_allow_a_retry() {
        let mut a = with_authors(3);
        let now = Now::current();
        a.on_key(key(KeyCode::Right), now);
        let p = Profile {
            did: "did:a0".into(),
            handle: "full.test".into(),
            ..Default::default()
        };
        a.on_msg(
            Msg::Profile {
                did: "did:a0".into(),
                req: a.profile_req_ids["did:a0"],
                result: Ok(Box::new(p)),
            },
            now,
        );
        a.on_msg(
            Msg::Posts {
                did: "did:a0".into(),
                req: a.posts_req_ids["did:a0"],
                result: Ok(vec![]),
            },
            now,
        );
        assert_eq!(
            a.subject().unwrap().handle,
            "full.test",
            "the fetched profile replaces the summary"
        );
        assert!(
            matches!(a.profiles.get("did:a1"), Some(ProfileSlot::Loading)),
            "the neighbour is still in flight"
        );
        assert!(
            !a.needs_spin(),
            "the author on screen is fully loaded, so no spinner"
        );
        a.on_msg(
            Msg::Profile {
                did: "did:a1".into(),
                req: a.profile_req_ids["did:a1"],
                result: Err("boom".into()),
            },
            now,
        );
        assert_eq!(a.err.as_deref(), Some("boom"));
        assert!(
            !a.profiles.contains_key("did:a1"),
            "removed so it can be requested again"
        );
        let eff = a.on_key(key(KeyCode::Right), now);
        assert_eq!(
            fetches(&eff),
            ["did:a1", "did:a2"],
            "the failed author is retried on the next move"
        );
    }

    #[test]
    fn page_down_scrolls_only_in_detail_and_is_clamped() {
        let mut a = with_authors(4);
        a.height = 20;
        let now = Now::current();
        a.on_key(key(KeyCode::PageDown), now);
        assert!(
            a.cur > 0 && !a.in_post,
            "in the list PgDn moves the selection"
        );
        a.cur = 0;
        a.on_key(key(KeyCode::Right), now);
        a.on_key(key(KeyCode::PageDown), now);
        assert_eq!(a.cur, 0);
        let max = a.right_lines(now).len().saturating_sub(a.right_avail(now));
        assert!(a.scroll <= max);
        for _ in 0..20 {
            a.on_key(key(KeyCode::PageDown), now);
        }
        assert_eq!(a.scroll, max);
        a.on_key(key(KeyCode::PageUp), now);
        assert!(a.scroll < max || max == 0);
        for _ in 0..20 {
            a.on_key(key(KeyCode::PageUp), now);
        }
        assert_eq!(a.scroll, 0);
    }

    fn open_urls(eff: &[Effect]) -> Vec<(Vec<String>, String, &'static str)> {
        eff.iter()
            .filter_map(|e| match e {
                Effect::Open {
                    urls,
                    status,
                    err_prefix,
                } => Some((urls.clone(), status.clone(), *err_prefix)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn picker_opens_the_chosen_link_through_an_effect() {
        let mut a = with_authors(2);
        a.items[0].post.text = "read https://example.com/x".into();
        let now = Now::current();
        a.on_key(key(KeyCode::Enter), now);
        let links = a.picking.clone().expect("picker open");
        assert_eq!(links[0].label, "post on bsky.app");
        assert_eq!(links[1].url, "https://example.com/x");
        a.on_key(key(KeyCode::Down), now);
        a.on_key(key(KeyCode::Down), now);
        a.on_key(key(KeyCode::Down), now);
        assert_eq!(a.pick_index, links.len() - 1, "clamped to the last link");
        a.on_key(key(KeyCode::Up), now);
        a.on_key(key(KeyCode::Up), now);
        a.on_key(key(KeyCode::Up), now);
        assert_eq!(a.pick_index, 0);
        a.on_key(key(KeyCode::Right), now);
        let eff = a.on_key(key(KeyCode::Enter), now);
        assert!(a.picking.is_none());
        assert_eq!(
            open_urls(&eff),
            [(
                vec!["https://example.com/x".into()],
                "opened example.com/x".into(),
                "open link"
            )]
        );
        // `o` opens the picker and, inside it, confirms too
        a.on_key(key(KeyCode::Char('o')), now);
        let eff = a.on_key(key(KeyCode::Char('o')), now);
        assert_eq!(open_urls(&eff)[0].1, "opened post on bsky.app");
    }

    #[test]
    fn picker_swallows_navigation_keys_and_esc_closes_it() {
        let mut a = with_authors(3);
        let now = Now::current();
        a.on_key(key(KeyCode::Char('o')), now);
        a.on_key(key(KeyCode::Char('q')), now);
        assert!(a.picking.is_some(), "q does not quit the picker");
        assert!(
            a.on_key(key(KeyCode::Char('R')), now).is_empty(),
            "R is ignored while picking"
        );
        a.on_key(key(KeyCode::PageDown), now);
        assert_eq!(a.cur, 0, "list keys do not leak through");
        assert_eq!(
            a.on_key(
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                now
            ),
            [Effect::Quit]
        );
        a.on_key(key(KeyCode::Esc), now);
        assert!(a.picking.is_none());
        assert_eq!(
            a.hint_items(),
            [
                "↑ ↓ move",
                "→ post",
                "b/f/k decide",
                "tab switch",
                "R refresh",
                "? help",
                "q quit"
            ]
        );
    }

    #[test]
    fn nothing_to_open_without_a_selected_post() {
        let mut a = app();
        a.follow_loading = false;
        a.on_key(key(KeyCode::Enter), Now::current());
        assert!(a.picking.is_none());
        let mut b = loaded(1);
        b.items[0] = FeedItem::default();
        b.on_key(key(KeyCode::Enter), Now::current());
        assert_eq!(b.status, "nothing to open");
    }

    #[test]
    fn i_opens_all_images_or_says_there_are_none() {
        let mut a = loaded(2);
        let now = Now::current();
        assert!(a.on_key(key(KeyCode::Char('i')), now).is_empty());
        assert_eq!(a.status, "this post has no images");
        a.items[0].post.images = vec!["https://cdn/1".into(), "https://cdn/2".into()];
        let eff = a.on_key(key(KeyCode::Char('i')), now);
        assert_eq!(
            open_urls(&eff),
            [(
                vec!["https://cdn/1".into(), "https://cdn/2".into()],
                "opened 2 image(s) in your browser".into(),
                "open image"
            )]
        );
    }

    #[test]
    fn open_results_set_status_or_error() {
        let mut a = loaded(1);
        let now = Now::current();
        a.on_msg(
            Msg::OpenDone {
                result: Ok(()),
                status: "opened x".into(),
                err_prefix: "open link",
            },
            now,
        );
        assert_eq!(a.status, "opened x");
        a.on_msg(
            Msg::OpenDone {
                result: Err("no such file".into()),
                status: "unused".into(),
                err_prefix: "open image",
            },
            now,
        );
        assert_eq!(a.err.as_deref(), Some("open image: no such file"));
    }

    #[test]
    fn new_posts_are_held_while_a_post_is_open_and_r_closes_it() {
        let mut a = with_authors(4);
        let now = Now::current();
        a.on_key(key(KeyCode::Right), now);
        let id = check_id(&a.on_msg(Msg::RefreshTick, now));
        a.on_msg(
            Msg::Check {
                id,
                manual: false,
                result: Ok(outcome(&["n"], false)),
            },
            now,
        );
        assert_eq!(
            (a.items.len(), a.new_posts.len(), a.cur, a.in_post),
            (4, 1, 0, true),
            "reading a post: nothing moves"
        );
        a.scroll = 2;
        let eff = a.on_key(key(KeyCode::Char('R')), now);
        assert!(!a.in_post && a.scroll == 0 && a.cur == 0);
        assert_eq!((a.items.len(), a.new_posts.len()), (5, 0));
        assert!(a.status.contains("1 new post"));
        assert!(fetches(&eff).is_empty(), "list view prefetches nothing");
    }

    #[test]
    fn loading_more_continues_while_stepping_through_posts() {
        let mut a = with_authors(12);
        let now = Now::current();
        a.on_key(key(KeyCode::Right), now);
        a.cur = 3;
        let eff = a.on_key(key(KeyCode::Right), now);
        assert!(
            eff.iter()
                .any(|e| matches!(e, Effect::LoadPage { cursor, .. } if cursor == "next"))
        );
    }

    // ---------------------------------------------------------------- decisions (Phase 4)

    use super::super::actions::{ActMsg, ActRequest};
    use crate::store::Entry;

    fn authored(n: usize) -> FeedApp {
        let mut a = with_authors(n);
        a.tl_cursor.clear(); // these tests are not about paging
        for (i, it) in a.items.iter_mut().enumerate() {
            it.author.handle = format!("user{i}.test");
            it.author.display_name = format!("User {i}");
        }
        a
    }

    fn act_req(eff: &[Effect]) -> ActRequest {
        match eff {
            [Effect::Act(r)] => (**r).clone(),
            other => panic!("expected one Act effect, got {other:?}"),
        }
    }

    fn ok_msg(req: &ActRequest, new_uri: &str) -> ActMsg {
        let (undo, is_undo, is_unfollow, lifted) = match req {
            ActRequest::Decide { entry, lift, .. } => (entry.clone(), false, false, *lift),
            ActRequest::Undo(e) => (e.clone(), true, false, false),
            ActRequest::Unfollow(e) => (e.clone(), false, true, false),
        };
        ActMsg {
            undo,
            is_undo,
            is_unfollow,
            new_uri: new_uri.into(),
            lifted,
            err: None,
        }
    }

    fn audits(eff: &[Effect]) -> Vec<AuditEvent> {
        eff.iter()
            .filter_map(|e| {
                if let Effect::Audit(a) = e {
                    Some((**a).clone())
                } else {
                    None
                }
            })
            .collect()
    }

    fn feed_state(a: &FeedApp) -> State {
        State::load(a.state.path()).unwrap()
    }

    /// Breaks saving: the lock file path becomes a directory.
    fn break_saves(a: &FeedApp) -> std::path::PathBuf {
        let lock = std::path::PathBuf::from(format!("{}.lock", a.state.path().display()));
        let _ = std::fs::remove_file(&lock);
        std::fs::create_dir_all(&lock).unwrap();
        lock
    }

    #[test]
    fn block_a_stranger_goes_remote_then_saves_audits_and_can_be_undone() {
        let mut a = authored(3);
        a.items[0].by = "carol.test".into();
        let now = Now::current();
        let req = act_req(&a.on_key(key(KeyCode::Char('b')), now));
        assert!(a.busy);
        let ActRequest::Decide { entry, lift, known } = &req else {
            panic!()
        };
        assert_eq!(
            (
                entry.decision.as_str(),
                *lift,
                known.as_str(),
                entry.profile.did.as_str()
            ),
            ("blocked", false, "", "did:a0")
        );
        assert!(
            a.state.entries.is_empty(),
            "nothing is saved before the remote action completes"
        );
        assert!(
            a.on_key(key(KeyCode::Down), now).is_empty() && a.cur == 0,
            "keys are ignored while busy"
        );

        let eff = a.on_msg(
            Msg::Act(Box::new(ok_msg(
                &req,
                "at://did:me/app.bsky.graph.block/r1",
            ))),
            now,
        );
        assert!(!a.busy);
        assert_eq!(a.status, "blocked @user0.test");
        assert_eq!(a.state.decision("did:a0"), "blocked");
        assert_eq!(
            feed_state(&a).decision("did:a0"),
            "blocked",
            "saved to disk"
        );
        assert_eq!(a.records["did:a0"], "at://did:me/app.bsky.graph.block/r1");
        let evs = audits(&eff);
        assert_eq!(evs.len(), 1);
        let ev = &evs[0];
        assert_eq!(
            (
                ev.action.as_str(),
                ev.source.as_str(),
                ev.via.as_str(),
                ev.ok
            ),
            ("block", "tui:following", "carol.test", true)
        );
        assert_eq!(
            (
                ev.did.as_str(),
                ev.handle.as_str(),
                ev.record.as_str(),
                ev.prev.as_str()
            ),
            (
                "did:a0",
                "user0.test",
                "at://did:me/app.bsky.graph.block/r1",
                ""
            )
        );
        assert!(
            ev.snapshot.as_ref().is_some_and(|s| s.posts.is_none()),
            "no counts for a timeline summary"
        );

        // the list now tags the author, and a second b says so
        assert!(a.on_key(key(KeyCode::Char('b')), now).is_empty());
        assert_eq!(a.status, "@user0.test is already blocked");

        // undo deletes exactly the record it created and forgets the decision
        let req = act_req(&a.on_key(key(KeyCode::Char('U')), now));
        let ActRequest::Undo(e) = &req else { panic!() };
        assert_eq!(e.record, "at://did:me/app.bsky.graph.block/r1");
        let eff = a.on_msg(Msg::Act(Box::new(ok_msg(&req, ""))), now);
        assert_eq!(a.status, "undid blocked for @user0.test");
        assert!(a.state.entries.is_empty() && feed_state(&a).entries.is_empty());
        let ev = &audits(&eff)[0];
        assert_eq!(
            (
                ev.action.as_str(),
                ev.detail.as_str(),
                ev.prev.as_str(),
                ev.record.as_str()
            ),
            (
                "undo",
                "undid blocked",
                "blocked",
                "at://did:me/app.bsky.graph.block/r1"
            )
        );
        assert!(a.on_key(key(KeyCode::Char('U')), now).is_empty());
        assert_eq!(a.status, "nothing to undo");
    }

    #[test]
    fn blocking_someone_you_follow_needs_a_second_press_and_any_key_cancels() {
        let mut a = authored(3);
        a.items[0].author.viewer.following = "at://did:me/app.bsky.graph.follow/f0".into();
        let now = Now::current();
        assert!(a.on_key(key(KeyCode::Char('b')), now).is_empty());
        assert_eq!(
            a.status,
            "You follow @user0.test. Press b again to block them."
        );
        assert!(!a.busy);
        a.on_key(key(KeyCode::Down), now); // cancels
        a.on_key(key(KeyCode::Up), now);
        assert!(
            a.on_key(key(KeyCode::Char('b')), now).is_empty(),
            "the confirmation was reset"
        );
        let eff = a.on_key(key(KeyCode::Char('b')), now);
        assert!(matches!(act_req(&eff), ActRequest::Decide { .. }));
    }

    #[test]
    fn cannot_act_on_yourself_and_duplicate_decisions_are_refused() {
        let mut a = authored(2);
        a.items[0].author.did = "did:me".into();
        let now = Now::current();
        assert!(a.on_key(key(KeyCode::Char('b')), now).is_empty());
        assert_eq!(a.status, "that's you");
        a.items[0].author.did = "did:a0".into();
        a.items[0].author.viewer.following = "at://x".into();
        assert!(a.on_key(key(KeyCode::Char('f')), now).is_empty());
        assert_eq!(a.status, "you already follow @user0.test");
        a.state
            .entries
            .insert("did:a0".into(), Entry::now("user0.test", "kept"));
        assert!(a.on_key(key(KeyCode::Char('k')), now).is_empty());
        assert_eq!(a.status, "@user0.test is already kept");
    }

    #[test]
    fn overriding_a_block_lifts_it_first_and_audits_both_steps() {
        let mut a = authored(2);
        a.state
            .entries
            .insert("did:a0".into(), Entry::now("user0.test", "blocked"));
        a.records.insert(
            "did:a0".into(),
            "at://did:me/app.bsky.graph.block/old".into(),
        );
        let now = Now::current();
        let req = act_req(&a.on_key(key(KeyCode::Char('k')), now));
        let ActRequest::Decide { lift, known, entry } = &req else {
            panic!()
        };
        assert!(*lift);
        assert_eq!(
            known, "at://did:me/app.bsky.graph.block/old",
            "the session's record is used"
        );
        assert_eq!(entry.prev.as_ref().unwrap().decision, "blocked");
        let eff = a.on_msg(Msg::Act(Box::new(ok_msg(&req, ""))), now);
        let evs = audits(&eff);
        assert_eq!(
            evs.iter().map(|e| e.action.as_str()).collect::<Vec<_>>(),
            ["unblock", "keep"]
        );
        assert_eq!(
            (
                evs[0].detail.as_str(),
                evs[0].record.as_str(),
                evs[1].prev.as_str()
            ),
            ("lifted by kept", "", "blocked")
        );
        assert!(
            !a.records.contains_key("did:a0"),
            "a kept account has no remote record"
        );
        assert_eq!(a.state.decision("did:a0"), "kept");
    }

    #[test]
    fn the_lifted_record_is_looked_up_from_the_loaded_profile_when_not_known() {
        let mut a = authored(2);
        a.state
            .entries
            .insert("did:a0".into(), Entry::now("user0.test", "followed"));
        let mut p = Profile {
            did: "did:a0".into(),
            ..Default::default()
        };
        p.viewer.following = "at://did:me/app.bsky.graph.follow/fromprofile".into();
        a.profiles
            .insert("did:a0".into(), ProfileSlot::Loaded(Box::new(p)));
        let req = act_req(&a.on_key(key(KeyCode::Char('k')), Now::current()));
        let ActRequest::Decide { known, .. } = &req else {
            panic!()
        };
        assert_eq!(known, "at://did:me/app.bsky.graph.follow/fromprofile");
    }

    #[test]
    fn undo_restores_the_lifted_record_and_later_undos_target_the_replacement() {
        let mut a = authored(2);
        let now = Now::current();
        // block, then keep (lifts the block)
        let req = act_req(&a.on_key(key(KeyCode::Char('b')), now));
        a.on_msg(
            Msg::Act(Box::new(ok_msg(
                &req,
                "at://did:me/app.bsky.graph.block/orig",
            ))),
            now,
        );
        let req = act_req(&a.on_key(key(KeyCode::Char('k')), now));
        a.on_msg(Msg::Act(Box::new(ok_msg(&req, ""))), now);
        assert_eq!(a.history.len(), 2);
        // undo keep: the block is created again, under a new record
        let req = act_req(&a.on_key(key(KeyCode::Char('U')), now));
        let ActRequest::Undo(e) = &req else { panic!() };
        assert_eq!(
            (
                e.decision.as_str(),
                e.prev.as_ref().unwrap().decision.as_str()
            ),
            ("kept", "blocked")
        );
        a.on_msg(
            Msg::Act(Box::new(ok_msg(
                &req,
                "at://did:me/app.bsky.graph.block/replacement",
            ))),
            now,
        );
        assert_eq!(
            a.state.decision("did:a0"),
            "blocked",
            "the previous decision is back"
        );
        assert_eq!(
            a.records["did:a0"],
            "at://did:me/app.bsky.graph.block/replacement"
        );
        // undoing the original block must now delete the replacement, not the deleted record
        let req = act_req(&a.on_key(key(KeyCode::Char('U')), now));
        let ActRequest::Undo(e) = &req else { panic!() };
        assert_eq!(e.record, "at://did:me/app.bsky.graph.block/replacement");
        a.on_msg(Msg::Act(Box::new(ok_msg(&req, ""))), now);
        assert!(a.state.entries.is_empty());
    }

    #[test]
    fn unfollow_asks_twice_then_clears_a_follow_decision_and_the_viewer_state() {
        let mut a = authored(3);
        a.items[0].author.viewer.following = "at://did:me/app.bsky.graph.follow/f0".into();
        a.items[1].author.did = "did:a0".into(); // the same author appears twice
        a.items[1].author.viewer.following = "at://did:me/app.bsky.graph.follow/f0".into();
        a.state
            .entries
            .insert("did:a0".into(), Entry::now("user0.test", "followed"));
        let now = Now::current();
        assert!(a.on_key(key(KeyCode::Char('u')), now).is_empty());
        assert_eq!(a.status, "Unfollow @user0.test? Press u again to confirm.");
        let req = act_req(&a.on_key(key(KeyCode::Char('u')), now));
        let ActRequest::Unfollow(e) = &req else {
            panic!()
        };
        assert_eq!(e.record, "at://did:me/app.bsky.graph.follow/f0");
        assert!(a.busy && a.status.is_empty());
        let eff = a.on_msg(Msg::Act(Box::new(ok_msg(&req, ""))), now);
        assert_eq!(a.status, "unfollowed @user0.test");
        assert!(a.state.entries.is_empty() && feed_state(&a).entries.is_empty());
        assert!(
            a.items
                .iter()
                .filter(|i| i.author.did == "did:a0")
                .all(|i| i.author.viewer.following.is_empty())
        );
        let ev = &audits(&eff)[0];
        assert_eq!(
            (ev.action.as_str(), ev.record.as_str()),
            ("unfollow", "at://did:me/app.bsky.graph.follow/f0")
        );
    }

    #[test]
    fn unfollow_keeps_other_decisions_and_uses_the_session_record_when_the_profile_lacks_one() {
        let mut a = authored(2);
        a.state
            .entries
            .insert("did:a0".into(), Entry::now("user0.test", "followed"));
        a.records.insert(
            "did:a0".into(),
            "at://did:me/app.bsky.graph.follow/session".into(),
        );
        let now = Now::current();
        a.on_key(key(KeyCode::Char('u')), now);
        let req = act_req(&a.on_key(key(KeyCode::Char('u')), now));
        let ActRequest::Unfollow(e) = &req else {
            panic!()
        };
        assert_eq!(e.record, "at://did:me/app.bsky.graph.follow/session");
        // a "kept" account that happens to be followed keeps its decision when unfollowed
        a.busy = false;
        a.state
            .entries
            .insert("did:a0".into(), Entry::now("user0.test", "kept"));
        a.on_msg(Msg::Act(Box::new(ok_msg(&req, ""))), now);
        assert_eq!(a.state.decision("did:a0"), "kept");
    }

    #[test]
    fn a_failed_remote_action_changes_nothing_but_is_shown_and_audited() {
        let mut a = authored(2);
        let now = Now::current();
        let req = act_req(&a.on_key(key(KeyCode::Char('b')), now));
        let mut msg = ok_msg(&req, "");
        msg.err = Some("com.atproto.repo.createRecord: nope (InvalidRequest)".into());
        let eff = a.on_msg(Msg::Act(Box::new(msg)), now);
        assert!(!a.busy);
        assert_eq!(
            a.err.as_deref(),
            Some("com.atproto.repo.createRecord: nope (InvalidRequest)")
        );
        assert!(
            a.state.entries.is_empty()
                && a.history.is_empty()
                && a.records.is_empty()
                && a.pending.is_none()
        );
        assert!(!a.state.path().exists(), "no state file written");
        let ev = &audits(&eff)[0];
        assert!(!ev.ok && ev.action == "block" && ev.error.contains("nope"));
        // the user can simply try again
        assert!(matches!(
            act_req(&a.on_key(key(KeyCode::Char('b')), now)),
            ActRequest::Decide { .. }
        ));
    }

    #[test]
    fn a_failed_undo_stays_undoable() {
        let mut a = authored(2);
        let now = Now::current();
        let req = act_req(&a.on_key(key(KeyCode::Char('b')), now));
        a.on_msg(Msg::Act(Box::new(ok_msg(&req, "at://r"))), now);
        let req = act_req(&a.on_key(key(KeyCode::Char('U')), now));
        assert!(a.history.is_empty());
        let mut msg = ok_msg(&req, "");
        msg.err = Some("down".into());
        a.on_msg(Msg::Act(Box::new(msg)), now);
        assert_eq!(a.history.len(), 1, "put back so it can be retried");
        assert_eq!(
            a.state.decision("did:a0"),
            "blocked",
            "and the decision is untouched"
        );
        assert!(matches!(
            act_req(&a.on_key(key(KeyCode::Char('U')), now)),
            ActRequest::Undo(_)
        ));
    }

    #[test]
    fn a_failed_lift_forgets_the_record_so_it_is_looked_up_again() {
        let mut a = authored(2);
        a.state
            .entries
            .insert("did:a0".into(), Entry::now("user0.test", "blocked"));
        a.records.insert("did:a0".into(), "at://stale".into());
        let now = Now::current();
        let req = act_req(&a.on_key(key(KeyCode::Char('f')), now));
        let mut msg = ok_msg(&req, "");
        msg.lifted = true;
        msg.err = Some("create failed after the block was removed".into());
        a.on_msg(Msg::Act(Box::new(msg)), now);
        assert!(!a.records.contains_key("did:a0"));
        assert_eq!(
            a.state.decision("did:a0"),
            "blocked",
            "the saved decision is not changed by a failure"
        );
    }

    #[test]
    fn remote_success_then_save_failure_keeps_the_result_and_retries_only_the_save() {
        let mut a = authored(2);
        let now = Now::current();
        let tmp = break_saves(&a);
        let req = act_req(&a.on_key(key(KeyCode::Char('b')), now));
        let eff = a.on_msg(
            Msg::Act(Box::new(ok_msg(
                &req,
                "at://did:me/app.bsky.graph.block/r9",
            ))),
            now,
        );
        // the remote record exists; locally nothing was saved
        assert!(a.pending.is_some() && !a.busy);
        assert!(a.state.entries.is_empty(), "in-memory state rolled back");
        assert!(a.err.as_deref().unwrap().starts_with("save decision: "));
        assert!(
            a.err
                .as_deref()
                .unwrap()
                .ends_with("(press r to retry saving)")
        );
        assert_eq!(a.status, "action completed; decision has not been saved");
        let ev = &audits(&eff)[0];
        assert!(
            !ev.ok
                && ev.detail == "action completed; local persistence failed"
                && ev.error.contains("save decision")
        );
        assert_eq!(
            ev.record, "at://did:me/app.bsky.graph.block/r9",
            "the created record is still recorded"
        );
        assert_eq!(
            a.hint_items(),
            ["r retry saving (actions and quit wait for a successful save)"]
        );

        // conflicting actions, navigation and quitting are blocked
        for k in [
            KeyCode::Char('k'),
            KeyCode::Char('b'),
            KeyCode::Char('f'),
            KeyCode::Char('U'),
            KeyCode::Char('u'),
            KeyCode::Down,
            KeyCode::Char('R'),
            KeyCode::Char('F'),
            KeyCode::Enter,
        ] {
            assert!(
                a.on_key(key(k), now).is_empty(),
                "{k:?} must do nothing while a save is pending"
            );
        }
        assert_eq!(a.cur, 0);
        assert!(
            a.on_key(key(KeyCode::Char('q')), now).is_empty(),
            "quit is refused"
        );
        assert_eq!(
            a.status,
            "decision has not been saved; press r to retry saving before quitting"
        );
        assert!(
            a.on_key(
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                now
            )
            .is_empty(),
            "ctrl+c too"
        );

        // retrying while the disk is still broken: still pending, no second remote action
        let eff = a.on_key(key(KeyCode::Char('r')), now);
        assert!(a.pending.is_some());
        assert!(
            eff.iter().all(|e| !matches!(e, Effect::Act(_))),
            "a retry never repeats the remote mutation"
        );
        assert_eq!(audits(&eff).len(), 1, "each failed attempt is audited");

        // fix the disk: the retry saves, audits success, and unblocks everything
        std::fs::remove_dir(&tmp).unwrap();
        let eff = a.on_key(key(KeyCode::Char('r')), now);
        assert!(a.pending.is_none() && a.err.is_none());
        assert!(eff.iter().all(|e| !matches!(e, Effect::Act(_))));
        let evs = audits(&eff);
        assert_eq!(evs.len(), 1);
        assert!(
            evs[0].ok
                && evs[0].action == "block"
                && evs[0].record == "at://did:me/app.bsky.graph.block/r9"
        );
        assert_eq!(feed_state(&a).decision("did:a0"), "blocked");
        assert_eq!(a.records["did:a0"], "at://did:me/app.bsky.graph.block/r9");
        assert_eq!(a.history.len(), 1);
        assert_eq!(a.on_key(key(KeyCode::Char('q')), now), [Effect::Quit]);
    }

    #[test]
    fn a_pending_unfollow_or_undo_retries_its_own_kind_of_save() {
        let mut a = authored(2);
        a.state.set("did:a0", "user0.test", "followed").unwrap();
        let now = Now::current();
        a.on_key(key(KeyCode::Char('u')), now);
        let req = act_req(&a.on_key(key(KeyCode::Char('u')), now));
        let tmp = break_saves(&a);
        a.on_msg(Msg::Act(Box::new(ok_msg(&req, ""))), now);
        assert!(a.pending.as_ref().is_some_and(|p| p.is_unfollow));
        assert_eq!(
            a.state.decision("did:a0"),
            "followed",
            "rolled back until the delete is saved"
        );
        std::fs::remove_dir(&tmp).unwrap();
        a.on_key(key(KeyCode::Char('r')), now);
        assert!(a.pending.is_none() && feed_state(&a).entries.is_empty());
        assert_eq!(a.status, "unfollowed @user0.test");
    }

    #[test]
    fn quitting_while_an_action_runs_waits_for_it_and_never_loses_the_save() {
        let mut a = authored(2);
        let now = Now::current();
        let req = act_req(&a.on_key(key(KeyCode::Char('b')), now));
        assert!(a.on_key(key(KeyCode::Char('q')), now).is_empty());
        assert!(a.quitting && a.status == "finishing action before quitting…");
        let eff = a.on_msg(Msg::Act(Box::new(ok_msg(&req, "at://r"))), now);
        assert!(
            eff.contains(&Effect::Quit),
            "quits once the result is saved and audited"
        );
        assert_eq!(audits(&eff).len(), 1);
        assert_eq!(feed_state(&a).decision("did:a0"), "blocked");

        // ...but not when the action failed: show the failure instead
        let mut b = authored(2);
        let req = act_req(&b.on_key(key(KeyCode::Char('b')), now));
        b.on_key(key(KeyCode::Char('q')), now);
        let mut msg = ok_msg(&req, "");
        msg.err = Some("down".into());
        let eff = b.on_msg(Msg::Act(Box::new(msg)), now);
        assert!(!eff.contains(&Effect::Quit) && !b.quitting);
        assert_eq!(b.err.as_deref(), Some("down"));

        // ...and not when saving failed (the decision must not be lost)
        let mut c = authored(2);
        let tmp = break_saves(&c);
        let req = act_req(&c.on_key(key(KeyCode::Char('b')), now));
        c.on_key(key(KeyCode::Char('q')), now);
        let eff = c.on_msg(Msg::Act(Box::new(ok_msg(&req, "at://r"))), now);
        assert!(!eff.contains(&Effect::Quit) && c.pending.is_some() && !c.quitting);
        std::fs::remove_dir(&tmp).unwrap();
    }

    #[test]
    fn audit_for_a_loaded_profile_includes_counts() {
        let mut a = authored(2);
        let p = Profile {
            did: "did:a0".into(),
            posts_count: 7,
            followers_count: 8,
            follows_count: 9,
            ..Default::default()
        };
        a.profiles
            .insert("did:a0".into(), ProfileSlot::Loaded(Box::new(p)));
        let now = Now::current();
        let req = act_req(&a.on_key(key(KeyCode::Char('k')), now));
        let eff = a.on_msg(Msg::Act(Box::new(ok_msg(&req, ""))), now);
        let s = audits(&eff)[0].snapshot.clone().unwrap();
        assert_eq!(
            (s.posts, s.followers, s.following),
            (Some(7), Some(8), Some(9))
        );
    }

    #[test]
    fn decisions_show_as_tags_immediately() {
        let mut a = authored(2);
        let now = Now::current();
        let req = act_req(&a.on_key(key(KeyCode::Char('k')), now));
        a.on_msg(Msg::Act(Box::new(ok_msg(&req, ""))), now);
        let th = a.theme.clone();
        assert_eq!(a.decision_tag("did:a0", &th).map(|t| t.0), Some("kept"));
        assert_eq!(a.decision_tag("did:a1", &th), None);
    }

    // ---------------------------------------------------------------- follows browser

    fn follow_page(n: usize, cursor: &str) -> Msg {
        let accounts = (0..n)
            .map(|i| Profile {
                did: format!("did:f{i}"),
                handle: format!("f{i}.test"),
                ..Default::default()
            })
            .collect();
        Msg::FollowsPage {
            req: 0,
            result: Ok((accounts, cursor.into())),
        }
    }

    fn open_browser(a: &mut FeedApp, now: Now) -> u64 {
        let eff = a.on_key(key(KeyCode::Char('F')), now);
        let [Effect::LoadFollows { req, actor, cursor }] = &eff[..] else {
            panic!("{eff:?}")
        };
        assert_eq!((actor.as_str(), cursor.as_str()), ("did:a0", ""));
        *req
    }

    fn deliver(a: &mut FeedApp, req: u64, msg: Msg, now: Now) -> Vec<Effect> {
        let Msg::FollowsPage { result, .. } = msg else {
            panic!()
        };
        a.on_msg(Msg::FollowsPage { req, result }, now)
    }

    #[test]
    fn follows_browser_pages_in_on_demand_and_opens_profiles() {
        let mut a = authored(2);
        a.height = 12;
        let now = Now::current();
        let req = open_browser(&mut a, now);
        assert!(a.follows.as_ref().unwrap().loading);
        assert!(a.needs_spin());
        assert_eq!(
            a.hint_items(),
            [
                "← → move",
                "↑ ↓ scroll",
                "enter open profile",
                "esc back",
                "? help"
            ]
        );
        let eff = deliver(&mut a, req, follow_page(3, "more"), now);
        assert_eq!(fetches(&eff), ["did:f0", "did:f1"]);
        let b = a.follows.as_ref().unwrap();
        assert_eq!((b.accounts.len(), b.loaded, b.loading), (3, true, false));

        // Up/Down/PgDn/PgUp scroll the selected followed account's recent posts.
        a.posts.insert(
            "did:f0".into(),
            PostsSlot::Loaded(
                (0..15)
                    .map(|i| Post {
                        text: format!("follow post {i}"),
                        ..Default::default()
                    })
                    .collect(),
            ),
        );
        a.on_key(key(KeyCode::Down), now);
        assert_eq!(a.scroll, 1);
        a.on_key(key(KeyCode::PageDown), now);
        assert!(a.scroll > 1);
        a.on_key(key(KeyCode::Up), now);
        a.on_key(key(KeyCode::PageUp), now);
        assert_eq!(a.scroll, 0);

        // Reaching within 2 of the end (index 1 of 3) auto-loads the next page.
        a.scroll = 3;
        let eff = a.on_key(key(KeyCode::Right), now);
        assert_eq!(a.scroll, 0);
        assert_eq!(a.follows.as_ref().unwrap().selected, 1);
        assert!(
            eff.iter()
                .any(|e| matches!(e, Effect::LoadFollows { cursor, .. } if cursor == "more")),
            "{eff:?}"
        );
        assert!(
            eff.iter()
                .any(|e| matches!(e, Effect::FetchProfile { did, .. } if did == "did:f2")),
            "{eff:?}"
        );
        // ...but only once while that page is in flight
        assert!(
            a.on_key(key(KeyCode::Char('l')), now)
                .iter()
                .all(|e| !matches!(e, Effect::LoadFollows { .. }))
        );
        assert_eq!(a.follows.as_ref().unwrap().selected, 2);
        deliver(&mut a, req, follow_page(2, ""), now);
        assert_eq!(a.follows.as_ref().unwrap().accounts.len(), 5);

        a.on_key(key(KeyCode::Char('h')), now);
        assert_eq!(a.follows.as_ref().unwrap().selected, 1);
        a.on_key(key(KeyCode::Home), now);
        assert_eq!(a.follows.as_ref().unwrap().selected, 0);
        a.on_key(key(KeyCode::End), now);
        assert_eq!(a.follows.as_ref().unwrap().selected, 4);
        a.on_key(key(KeyCode::Left), now);
        assert_eq!(a.follows.as_ref().unwrap().selected, 3);
        a.on_key(key(KeyCode::Left), now);
        assert_eq!(a.follows.as_ref().unwrap().selected, 2);
        let eff = a.on_key(key(KeyCode::Enter), now);
        let [
            Effect::Open {
                urls,
                status,
                err_prefix,
            },
        ] = &eff[..]
        else {
            panic!("{eff:?}")
        };
        assert_eq!(
            (urls[0].as_str(), status.as_str(), *err_prefix),
            (
                "https://bsky.app/profile/did:f2",
                "opened @f2.test's profile",
                "open profile"
            )
        );
    }

    #[test]
    fn follows_browser_keys_do_not_leak_and_q_only_closes_it() {
        let mut a = authored(2);
        let now = Now::current();
        let req = open_browser(&mut a, now);
        deliver(&mut a, req, follow_page(2, ""), now);
        for k in [
            KeyCode::Char('b'),
            KeyCode::Char('k'),
            KeyCode::Char('U'),
            KeyCode::Char('o'),
        ] {
            assert!(!matches!(
                a.on_key(key(k), now).as_slice(),
                [Effect::Act(_)]
            ));
        }
        assert!(
            a.state.entries.is_empty() && !a.busy,
            "no decisions from inside the browser"
        );
        assert!(a.on_key(key(KeyCode::Char('q')), now).is_empty());
        assert!(
            a.follows.is_none(),
            "q closes the browser instead of quitting"
        );
        open_browser(&mut a, now);
        assert_eq!(
            a.on_key(
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                now
            ),
            [Effect::Quit]
        );
    }

    #[test]
    fn follows_browser_errors_retry_and_stale_pages_are_ignored() {
        let mut a = authored(2);
        let now = Now::current();
        let req = open_browser(&mut a, now);
        a.on_msg(
            Msg::FollowsPage {
                req,
                result: Err("boom".into()),
            },
            now,
        );
        assert_eq!(a.err.as_deref(), Some("load following: boom"));
        assert_eq!(a.hint_items(), ["R retry", "esc back"]);
        let eff = a.on_key(key(KeyCode::Char('R')), now);
        assert!(
            matches!(&eff[..], [Effect::LoadFollows { .. }]),
            "R retries"
        );
        deliver(&mut a, req, follow_page(1, ""), now);
        assert!(a.err.is_none() && a.follows.as_ref().unwrap().loaded);
        assert!(
            a.on_key(key(KeyCode::Char('R')), now).is_empty(),
            "nothing more to load"
        );
        // R retries a failed profile/posts fetch for the selected followed account
        a.on_msg(
            Msg::Profile {
                did: "did:f0".into(),
                req: a.profile_req_ids["did:f0"],
                result: Err("profile down".into()),
            },
            now,
        );
        assert_eq!(a.err.as_deref(), Some("profile down"));
        let eff = a.on_key(key(KeyCode::Char('R')), now);
        assert_eq!(fetches(&eff), ["did:f0"]);
        assert!(a.err.is_none());
        // R retries a failed prefetch for the next account (selected + 1) and clears err
        a.on_key(key(KeyCode::Esc), now);
        let req_pair = open_browser(&mut a, now);
        deliver(&mut a, req_pair, follow_page(2, ""), now);
        a.on_msg(
            Msg::Profile {
                did: "did:f1".into(),
                req: a.profile_req_ids["did:f1"],
                result: Err("next profile down".into()),
            },
            now,
        );
        assert_eq!(a.err.as_deref(), Some("next profile down"));
        assert_eq!(a.hint_items(), ["R retry", "esc back"]);
        let eff = a.on_key(key(KeyCode::Char('R')), now);
        assert_eq!(fetches(&eff), ["did:f1"]);
        assert!(a.err.is_none());
        assert_eq!(
            a.hint_items(),
            [
                "← → move",
                "↑ ↓ scroll",
                "enter open profile",
                "esc back",
                "? help"
            ]
        );
        // R clears an unrelated error even with no missing profiles or pending pages
        a.on_msg(
            Msg::OpenDone {
                result: Err("no browser".into()),
                status: String::new(),
                err_prefix: "open profile",
            },
            now,
        );
        assert_eq!(a.err.as_deref(), Some("open profile: no browser"));
        assert_eq!(a.hint_items(), ["R retry", "esc back"]);
        assert!(a.on_key(key(KeyCode::Char('R')), now).is_empty());
        assert!(a.err.is_none());
        assert_eq!(
            a.hint_items(),
            [
                "← → move",
                "↑ ↓ scroll",
                "enter open profile",
                "esc back",
                "? help"
            ]
        );
        // a page for a browser that was closed and reopened is ignored
        a.on_key(key(KeyCode::Esc), now);
        let req2 = open_browser(&mut a, now);
        assert_ne!(req, req2);
        deliver(&mut a, req, follow_page(9, ""), now);
        assert!(
            a.follows.as_ref().unwrap().accounts.is_empty(),
            "stale result dropped"
        );
    }

    // ---------------------------------------------------------------- Phase 5: tabs & review

    fn cand_profile(did: &str, handle: &str) -> Profile {
        Profile {
            did: did.into(),
            handle: handle.into(),
            display_name: handle.into(),
            ..Default::default()
        }
    }

    fn cand_ctx(did: &str, handle: &str, by: &[&str], images: Vec<&str>) -> RepostCtx {
        let mut it = FeedItem {
            uri: format!("at://{did}/app.bsky.feed.post/c1"),
            author: cand_profile(did, handle),
            ..Default::default()
        };
        it.post.text = format!("reposted from {handle}");
        it.post.images = images.into_iter().map(String::from).collect();
        RepostCtx {
            post: it.post.clone(),
            item: it,
            by: by.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn feed_with_cands() -> FeedApp {
        let mut a = authored(3);
        let list = vec![
            cand_profile("did:c0", "c0.test"),
            cand_profile("did:c1", "c1.test"),
        ];
        let mut ctxs = HashMap::new();
        ctxs.insert(
            "did:c0".into(),
            cand_ctx(
                "did:c0",
                "c0.test",
                &["r1.test", "r2.test"],
                vec!["https://cdn/c0.jpg"],
            ),
        );
        ctxs.insert(
            "did:c1".into(),
            cand_ctx("did:c1", "c1.test", &["r3.test"], vec![]),
        );
        a.on_msg(
            Msg::CandidatesLoaded {
                result: Ok((list, Some(ctxs))),
            },
            Now::current(),
        );
        a
    }

    fn review_app(backlog: bool) -> FeedApp {
        let mut a = FeedApp::new_review(
            Theme::named("dark", true, true),
            backlog,
            "did:me",
            "me.test",
            State::new(tempfile::tempdir().unwrap().keep().join("state.json")),
        );
        a.width = 100;
        a.height = 14;
        a
    }

    #[test]
    fn tab_switching_resets_scroll_clears_messages_and_prefetches_candidates() {
        let mut a = feed_with_cands();
        let now = Now::current();
        a.scroll = 4;
        a.status = "old status".into();
        a.err = Some("old error".into());
        let eff = a.on_key(key(KeyCode::Tab), now);
        assert_eq!(a.active(), TabId::Candidates);
        assert_eq!(a.scroll, 0);
        assert!(a.status.is_empty() && a.err.is_none());
        assert_eq!(fetches(&eff), ["did:c0", "did:c1"]);
        assert_eq!(a.subject().unwrap().did, "did:c0");
        assert!(!a.reading_top(), "not on Following");

        // Switching back to Following preserves cur and returns to timeline.
        a.on_key(key(KeyCode::Tab), now);
        assert_eq!(a.active(), TabId::Following);
        assert_eq!(a.subject().unwrap().did, "did:a0");
    }

    #[test]
    fn candidate_navigation_scroll_and_repost_tab_actions() {
        let mut a = feed_with_cands();
        a.height = 12;
        let now = Now::current();
        a.on_key(key(KeyCode::Tab), now);
        a.posts.insert(
            "did:c0".into(),
            PostsSlot::Loaded(
                (0..15)
                    .map(|i| Post {
                        text: format!("cand post {i}"),
                        ..Default::default()
                    })
                    .collect(),
            ),
        );

        // l does not navigate in feed mode; h likes instead of navigating left.
        a.on_key(key(KeyCode::Char('l')), now);
        assert_eq!(a.idx, 0);
        let eff = a.on_key(key(KeyCode::Char('h')), now);
        assert_eq!(a.idx, 0);
        assert!(matches!(eff.as_slice(), [Effect::Like(_)]), "{eff:?}");
        a.busy = false;

        // Up/Down/PgDn/PgUp scroll the right panel.
        a.on_key(key(KeyCode::Down), now);
        assert_eq!(a.scroll, 1);
        a.on_key(key(KeyCode::PageDown), now);
        assert!(a.scroll > 1);
        a.on_key(key(KeyCode::Up), now);
        a.on_key(key(KeyCode::PageUp), now);
        assert_eq!(a.scroll, 0);

        // Enter/o opens link picker for the reposted post, i opens images.
        a.on_key(key(KeyCode::Enter), now);
        assert!(a.picking.is_some());
        a.on_key(key(KeyCode::Esc), now);
        let eff = a.on_key(key(KeyCode::Char('i')), now);
        assert_eq!(open_urls(&eff)[0].0, vec!["https://cdn/c0.jpg"]);

        // F opens follows browser for the candidate.
        let eff = a.on_key(key(KeyCode::Char('F')), now);
        assert!(matches!(
            eff.as_slice(),
            [Effect::LoadFollows { actor, .. }] if actor == "did:c0"
        ));
        a.on_key(key(KeyCode::Esc), now);

        // R starts a check without wiping Reposts tab scroll.
        a.scroll = 3;
        let eff = a.on_key(key(KeyCode::Char('R')), now);
        assert!(matches!(
            eff.as_slice(),
            [Effect::Check { manual: true, .. }]
        ));
        assert_eq!(a.scroll, 3);

        // Left/Right/Home/End step through candidates, including idx == list.len() caught-up.
        a.on_key(key(KeyCode::Right), now);
        assert_eq!((a.idx, a.scroll), (1, 0));
        a.on_key(key(KeyCode::Right), now);
        assert_eq!(a.idx, 2, "allows caught-up index past last candidate");
        assert!(a.subject().is_none());
        a.on_key(key(KeyCode::Left), now);
        assert_eq!(a.idx, 1);
        a.on_key(key(KeyCode::Home), now);
        assert_eq!(a.idx, 0);
        a.on_key(key(KeyCode::End), now);
        assert_eq!(a.idx, 1);
    }

    #[test]
    fn candidate_decisions_skip_auto_advance_and_tab_scoped_undo() {
        let mut a = feed_with_cands();
        let now = Now::current();

        // Make a decision on Following first.
        let f_req = act_req(&a.on_key(key(KeyCode::Char('k')), now));
        a.on_msg(Msg::Act(Box::new(ok_msg(&f_req, ""))), now);
        assert_eq!(a.state.decision("did:a0"), "kept");

        // Switch to Reposts and skip candidate 0.
        a.on_key(key(KeyCode::Tab), now);
        let req = act_req(&a.on_key(key(KeyCode::Char('s')), now));
        let ActRequest::Decide { entry, .. } = &req else {
            panic!("{req:?}")
        };
        assert_eq!(entry.tab, TabId::Candidates);
        assert_eq!(entry.decision, "skipped");
        let eff = a.on_msg(Msg::Act(Box::new(ok_msg(&req, ""))), now);
        assert_eq!(a.idx, 1, "advances after candidate decision");
        assert_eq!(a.state.decision("did:c0"), "skipped");
        let ev = &audits(&eff)[0];
        assert_eq!(
            (ev.action.as_str(), ev.source.as_str(), ev.via.as_str()),
            ("skip", "tui:reposts", "r1.test, r2.test")
        );

        // Unfollow clears viewer.following on candidate list profiles too.
        a.list[1].viewer.following = "at://did:me/app.bsky.graph.follow/fc1".into();
        a.on_key(key(KeyCode::Char('u')), now);
        let ureq = act_req(&a.on_key(key(KeyCode::Char('u')), now));
        a.on_msg(Msg::Act(Box::new(ok_msg(&ureq, ""))), now);
        assert!(a.list[1].viewer.following.is_empty());

        // Block candidate 1 (idx advances to 2).
        let breq = act_req(&a.on_key(key(KeyCode::Char('b')), now));
        a.on_msg(
            Msg::Act(Box::new(ok_msg(
                &breq,
                "at://did:me/app.bsky.graph.block/bc1",
            ))),
            now,
        );
        assert_eq!(a.idx, 2);

        // Undo on Following only undoes the Following decision, not the Reposts block.
        a.on_key(key(KeyCode::Tab), now);
        let uf_req = act_req(&a.on_key(key(KeyCode::Char('U')), now));
        let ActRequest::Undo(ue) = &uf_req else {
            panic!("{uf_req:?}")
        };
        assert_eq!(ue.profile.did, "did:a0");
        a.on_msg(Msg::Act(Box::new(ok_msg(&uf_req, ""))), now);
        assert_eq!(a.state.decision("did:c1"), "blocked");
        assert!(a.on_key(key(KeyCode::Char('U')), now).is_empty());
        assert_eq!(a.status, "nothing to undo");

        // Undo on Reposts restores idx to the undone candidate.
        a.on_key(key(KeyCode::Tab), now);
        let uc_req = act_req(&a.on_key(key(KeyCode::Char('U')), now));
        let ActRequest::Undo(ue) = &uc_req else {
            panic!("{uc_req:?}")
        };
        assert_eq!(ue.profile.did, "did:c1");
        a.on_msg(Msg::Act(Box::new(ok_msg(&uc_req, ""))), now);
        assert_eq!(a.idx, 1);
        assert!(a.state.decision("did:c1").is_empty());
    }

    #[test]
    fn candidate_pending_save_recovers_without_second_mutation_and_advances() {
        let mut a = feed_with_cands();
        let now = Now::current();
        a.on_key(key(KeyCode::Tab), now);
        let tmp = break_saves(&a);
        let req = act_req(&a.on_key(key(KeyCode::Char('b')), now));
        a.on_msg(
            Msg::Act(Box::new(ok_msg(
                &req,
                "at://did:me/app.bsky.graph.block/cand0",
            ))),
            now,
        );
        assert!(a.pending.is_some());
        assert_eq!(a.idx, 0, "does not advance until saved");
        assert!(a.on_key(key(KeyCode::Tab), now).is_empty());
        assert_eq!(a.active(), TabId::Candidates);
        assert!(a.on_key(key(KeyCode::Right), now).is_empty());
        assert!(a.on_key(key(KeyCode::Char('q')), now).is_empty());

        std::fs::remove_dir(&tmp).unwrap();
        let eff = a.on_key(key(KeyCode::Char('r')), now);
        assert!(eff.iter().all(|e| !matches!(e, Effect::Act(_))));
        assert!(a.pending.is_none());
        assert_eq!(a.idx, 1);
        assert_eq!(feed_state(&a).decision("did:c0"), "blocked");
    }

    #[test]
    fn refresh_merges_new_repost_candidates_without_moving_idx() {
        let mut a = feed_with_cands();
        let now = Now::current();
        a.on_key(key(KeyCode::Tab), now);
        a.on_key(key(KeyCode::Right), now);
        assert_eq!(a.idx, 1);
        a.state
            .entries
            .insert("did:skip".into(), Entry::now("skip.test", "skipped"));

        let mut dup = item("r-c0", "r4.test");
        dup.author = cand_profile("did:c0", "c0.test");
        let mut fresh_cand = item("r-c2", "r5.test");
        fresh_cand.author = cand_profile("did:c2", "c2.test");
        let mut skipped = item("r-skip", "r6.test");
        skipped.author = cand_profile("did:skip", "skip.test");
        let mut orig = item("orig", "");
        orig.author = cand_profile("did:orig", "orig.test");

        let id = check_id(&a.on_msg(Msg::RefreshTick, now));
        a.on_msg(
            Msg::Check {
                id,
                manual: false,
                result: Ok(CheckOutcome {
                    items: vec![dup, fresh_cand, skipped, orig],
                    gap: false,
                }),
            },
            now,
        );
        assert_eq!(a.idx, 1, "selection index stays put");
        assert_eq!(
            a.list.iter().map(|p| p.did.as_str()).collect::<Vec<_>>(),
            ["did:c0", "did:c1", "did:c2"]
        );
        let ctxs = a.ctxs.as_ref().unwrap();
        assert_eq!(ctxs["did:c0"].by, ["r1.test", "r2.test", "r4.test"]);
        assert_eq!(ctxs["did:c2"].by, ["r5.test"]);

        // Backlog mode includes skipped authors on refresh.
        a.backlog = true;
        let mut skipped2 = item("r-skip2", "r6.test");
        skipped2.author = cand_profile("did:skip", "skip.test");
        let id = check_id(&a.on_msg(Msg::RefreshTick, now));
        a.on_msg(
            Msg::Check {
                id,
                manual: false,
                result: Ok(CheckOutcome {
                    items: vec![skipped2],
                    gap: false,
                }),
            },
            now,
        );
        assert_eq!(
            a.list.iter().map(|p| p.did.as_str()).collect::<Vec<_>>(),
            ["did:c0", "did:c1", "did:c2", "did:skip"]
        );

        // When ctxs is None (review mode) or loading is true, merging is a no-op.
        a.loading = true;
        let mut ignored = item("r-ign", "r7.test");
        ignored.author = cand_profile("did:ign", "ign.test");
        a.merge_candidates(&[ignored]);
        assert!(!a.list.iter().any(|p| p.did == "did:ign"));
    }

    #[test]
    fn review_mode_startup_keys_and_audit_source() {
        let mut a = review_app(false);
        let now = Now::current();
        assert_eq!(a.title, "review");
        assert_eq!(a.cand_label, "New followers");
        assert!(!a.has_timeline);
        assert!(!a.reading_top());
        assert_eq!(a.start(), [Effect::LoadCandidates]);

        a.on_msg(
            Msg::CandidatesLoaded {
                result: Ok((
                    vec![
                        cand_profile("did:f0", "f0.test"),
                        cand_profile("did:f1", "f1.test"),
                    ],
                    None,
                )),
            },
            now,
        );
        assert!(!a.loading);
        assert!(a.on_key(key(KeyCode::Tab), now).is_empty());
        assert_eq!(a.active(), TabId::Candidates);
        // Feed-only keys do nothing in review mode.
        assert!(a.on_key(key(KeyCode::Char('o')), now).is_empty());
        assert!(a.picking.is_none());
        assert!(a.on_key(key(KeyCode::Char('i')), now).is_empty());
        assert!(a.on_key(key(KeyCode::Char('R')), now).is_empty());
        assert!(a.on_key(key(KeyCode::Enter), now).is_empty());

        // h and l navigate in review mode.
        a.on_key(key(KeyCode::Char('l')), now);
        assert_eq!(a.idx, 1);
        a.on_key(key(KeyCode::Char('h')), now);
        assert_eq!(a.idx, 0);

        // Audit source is tui:review and via is empty.
        let req = act_req(&a.on_key(key(KeyCode::Char('k')), now));
        let eff = a.on_msg(Msg::Act(Box::new(ok_msg(&req, ""))), now);
        assert_eq!(a.idx, 1);
        let ev = &audits(&eff)[0];
        assert_eq!(
            (ev.action.as_str(), ev.source.as_str(), ev.via.as_str()),
            ("keep", "tui:review", "")
        );
    }

    #[test]
    fn hint_items_match_each_view_mode() {
        let mut a = feed_with_cands();
        let now = Now::current();

        // Following detail view
        a.in_post = true;
        assert_eq!(
            a.hint_items(),
            [
                "← → prev/next",
                "↑ ↓ scroll",
                "esc back",
                "o open",
                "b/f/k decide",
                "? help",
                "q quit"
            ]
        );
        a.width = 80;
        assert_eq!(a.hint_lines().len(), 1);
        a.in_post = false;
        assert_eq!(a.hint_lines().len(), 1);

        // Reposts tab
        a.on_key(key(KeyCode::Tab), now);
        assert_eq!(
            a.hint_items(),
            [
                "← → move",
                "↑ ↓ scroll",
                "b/f/k/s decide",
                "tab switch",
                "? help",
                "q quit"
            ]
        );
        assert_eq!(a.hint_lines().len(), 1);

        // Compose states
        a.start_compose(None, None);
        assert_eq!(a.hint_items(), ["enter post", "esc cancel"]);
        a.start_compose(Some(a.selected().unwrap()), None);
        assert_eq!(a.hint_items(), ["enter reply", "esc cancel"]);
        a.start_compose(None, Some(a.selected().unwrap()));
        assert_eq!(
            a.hint_items(),
            ["enter share (no comment: plain repost)", "esc cancel"]
        );
        a.composing = false;
        a.reply_to = None;
        a.quoting = None;

        // Follows browser (opened from the Reposts tab subject)
        let eff = a.on_key(key(KeyCode::Char('F')), now);
        assert!(matches!(
            eff.as_slice(),
            [Effect::LoadFollows { actor, .. }] if actor == "did:c0"
        ));
        assert_eq!(
            a.hint_items(),
            [
                "← → move",
                "↑ ↓ scroll",
                "enter open profile",
                "esc back",
                "? help"
            ]
        );
        assert_eq!(a.hint_lines().len(), 1);

        // posts mode (single-tab, with timeline and own post)
        let mut p = FeedApp::new_posts(
            Theme::named("dark", true, true),
            Duration::from_secs(30),
            "did:me",
            "me.test",
            State::new(tempfile::tempdir().unwrap().keep().join("state.json")),
        );
        p.width = 80;
        p.follow_loading = false;
        let mut own = item("own1", "");
        own.author.did = "did:me".into();
        p.items = vec![own];
        assert_eq!(
            p.hint_items(),
            [
                "↑ ↓ move",
                "→ post",
                "n new post",
                "d delete",
                "R refresh",
                "? help",
                "q quit"
            ]
        );
        assert_eq!(p.hint_lines().len(), 1);
        p.in_post = true;
        assert_eq!(
            p.hint_items(),
            [
                "← → prev/next",
                "↑ ↓ scroll",
                "esc back",
                "o open",
                "d delete",
                "? help",
                "q quit"
            ]
        );
        assert_eq!(p.hint_lines().len(), 1);

        // review mode (single-tab, no timeline)
        let mut r = review_app(false);
        r.width = 80;
        r.on_msg(
            Msg::CandidatesLoaded {
                result: Ok((vec![cand_profile("did:f0", "f0.test")], None)),
            },
            now,
        );
        assert_eq!(
            r.hint_items(),
            [
                "← → move",
                "↑ ↓ scroll",
                "b/f/k/s decide",
                "U undo",
                "F following",
                "? help",
                "q quit"
            ]
        );
        assert_eq!(r.hint_lines().len(), 1);
    }

    #[test]
    fn help_overlay_opens_blocks_actions_and_closes_on_any_key() {
        let now = Now::current();
        let shift_q = KeyEvent::new(KeyCode::Char('?'), KeyModifiers::SHIFT);

        // Opens with NONE or SHIFT in Following, detail, Reposts, follows browser, posts, review.
        let mut a = feed_with_cands();
        assert!(!a.show_help);
        assert!(a.on_key(key(KeyCode::Char('?')), now).is_empty());
        assert!(a.show_help);
        assert!(!a.reading_top(), "help overlay holds background refresh");

        // Any key closes help without acting.
        for close_key in [
            key(KeyCode::Char('q')),
            key(KeyCode::Char('b')),
            key(KeyCode::Down),
            key(KeyCode::Esc),
            key(KeyCode::Char('?')),
            key(KeyCode::Enter),
        ] {
            a.show_help = true;
            let eff = a.on_key(close_key, now);
            assert!(eff.is_empty(), "{close_key:?} should not act");
            assert!(!a.show_help, "{close_key:?} should close help");
            assert_eq!(a.cur, 0);
        }

        // Ctrl+C closes help and quits.
        a.show_help = true;
        let eff = a.on_key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            now,
        );
        assert!(!a.show_help);
        assert_eq!(eff, [Effect::Quit]);

        // Opens with SHIFT modifier in detail view, Reposts tab, and follows browser.
        a.in_post = true;
        assert!(a.on_key(shift_q, now).is_empty());
        assert!(a.show_help);
        a.on_key(key(KeyCode::Esc), now);
        assert!(!a.show_help && a.in_post);
        a.in_post = false;

        a.on_key(key(KeyCode::Tab), now);
        assert!(a.on_key(shift_q, now).is_empty());
        assert!(a.show_help);
        a.on_key(key(KeyCode::Char('s')), now);
        assert!(!a.show_help && a.idx == 0);

        a.on_key(key(KeyCode::Char('F')), now);
        assert!(a.on_key(shift_q, now).is_empty());
        assert!(a.show_help);
        a.on_key(key(KeyCode::Char('q')), now);
        assert!(!a.show_help && a.follows.is_some());
        a.on_key(key(KeyCode::Esc), now);

        // `?` types normally in composer and does not open help.
        a.start_compose(None, None);
        assert!(a.on_key(shift_q, now).is_empty());
        assert!(!a.show_help);
        assert_eq!(a.input.value, "?");
        a.composing = false;

        // `?` does not open help while busy, picking, or pending save.
        a.busy = true;
        a.on_key(key(KeyCode::Char('?')), now);
        assert!(!a.show_help);
        a.busy = false;

        a.picking = Some(vec![PickLink {
            label: "x".into(),
            url: "https://example.com".into(),
        }]);
        a.on_key(key(KeyCode::Char('?')), now);
        assert!(!a.show_help);
        a.picking = None;

        a.pending = Some(ActMsg {
            undo: UndoEntry {
                tab: TabId::Following,
                idx: 0,
                profile: a.items[0].author.clone(),
                decision: "kept".into(),
                record: String::new(),
                prev: None,
            },
            is_undo: false,
            is_unfollow: false,
            new_uri: String::new(),
            lifted: false,
            err: None,
        });
        a.on_key(key(KeyCode::Char('?')), now);
        assert!(!a.show_help);
        a.pending = None;

        // Opens in review and posts modes.
        let mut r = review_app(false);
        r.on_key(key(KeyCode::Char('?')), now);
        assert!(r.show_help);
        let mut p = FeedApp::new_posts(
            Theme::named("dark", true, true),
            Duration::from_secs(30),
            "did:me",
            "me.test",
            State::new(tempfile::tempdir().unwrap().keep().join("state.json")),
        );
        p.on_key(key(KeyCode::Char('?')), now);
        assert!(p.show_help);
    }

    // ---------------------------------------------------------------- Phase 5: request IDs, TTL & wrap cache

    #[test]
    fn stale_profile_and_posts_responses_are_ignored() {
        let mut a = with_authors(2);
        let t0 = Now::current();
        let eff = a.on_key(key(KeyCode::Right), t0);
        let Some((did, p_req, q_req)) = eff.iter().find_map(|e| match e {
            Effect::FetchProfile {
                did,
                profile_req: Some(p_req),
                posts_req: Some(q_req),
            } if did == "did:a0" => Some((did.clone(), *p_req, *q_req)),
            _ => None,
        }) else {
            panic!("expected FetchProfile for did:a0, got {eff:?}");
        };
        assert_eq!(did, "did:a0");

        // Wrong request ID and unrequested DID are ignored for both Ok and Err.
        let bogus_profile = Profile {
            did: "did:a0".into(),
            handle: "wrong.test".into(),
            ..Default::default()
        };
        a.on_msg(
            Msg::Profile {
                did: "did:a0".into(),
                req: p_req + 10,
                result: Ok(Box::new(bogus_profile)),
            },
            t0,
        );
        a.on_msg(
            Msg::Profile {
                did: "did:a0".into(),
                req: p_req + 10,
                result: Err("stale err".into()),
            },
            t0,
        );
        a.on_msg(
            Msg::Profile {
                did: "did:unknown".into(),
                req: 1,
                result: Err("unknown err".into()),
            },
            t0,
        );
        a.on_msg(
            Msg::Posts {
                did: "did:a0".into(),
                req: q_req + 10,
                result: Ok(vec![Post {
                    text: "stale".into(),
                    ..Default::default()
                }]),
            },
            t0,
        );
        a.on_msg(
            Msg::Posts {
                did: "did:a0".into(),
                req: q_req + 10,
                result: Err("stale posts err".into()),
            },
            t0,
        );
        a.on_msg(
            Msg::Posts {
                did: "did:unknown".into(),
                req: 1,
                result: Err("unknown posts err".into()),
            },
            t0,
        );
        assert!(matches!(
            a.profiles.get("did:a0"),
            Some(ProfileSlot::Loading)
        ));
        assert!(matches!(a.posts.get("did:a0"), Some(PostsSlot::Loading)));
        assert!(!a.profiles.contains_key("did:unknown"));
        assert!(!a.posts.contains_key("did:unknown"));
        assert!(a.err.is_none());

        // Matching request IDs populate the cache.
        a.on_msg(
            Msg::Profile {
                did: "did:a0".into(),
                req: p_req,
                result: Ok(Box::new(Profile {
                    did: "did:a0".into(),
                    handle: "fresh.test".into(),
                    ..Default::default()
                })),
            },
            t0,
        );
        a.on_msg(
            Msg::Posts {
                did: "did:a0".into(),
                req: q_req,
                result: Ok(vec![Post {
                    text: "fresh post".into(),
                    ..Default::default()
                }]),
            },
            t0,
        );
        assert_eq!(a.subject().unwrap().handle, "fresh.test");

        // Trigger a TTL refresh, then verify the superseded IDs are rejected.
        let t1 = t0.plus(PROFILE_CACHE_TTL);
        let eff = a.prefetch(t1);
        let Some(Effect::FetchProfile {
            profile_req: Some(p_req2),
            posts_req: Some(q_req2),
            ..
        }) = eff.first().cloned()
        else {
            panic!("expected TTL refresh, got {eff:?}");
        };
        assert_ne!(p_req2, p_req);
        assert_ne!(q_req2, q_req);

        a.on_msg(
            Msg::Profile {
                did: "did:a0".into(),
                req: p_req,
                result: Ok(Box::new(Profile {
                    did: "did:a0".into(),
                    handle: "superseded.test".into(),
                    ..Default::default()
                })),
            },
            t1,
        );
        a.on_msg(
            Msg::Posts {
                did: "did:a0".into(),
                req: q_req,
                result: Err("superseded err".into()),
            },
            t1,
        );
        assert_eq!(a.subject().unwrap().handle, "fresh.test");
        assert!(a.err.is_none());
    }

    #[test]
    fn profile_and_posts_fetch_independently_on_partial_failure() {
        let mut a = with_authors(1);
        let now = Now::current();
        a.on_key(key(KeyCode::Right), now);
        let p1 = a.profile_req_ids["did:a0"];
        let q1 = a.posts_req_ids["did:a0"];

        // Profile fails while posts is still in flight -> only profile is retried.
        a.on_msg(
            Msg::Profile {
                did: "did:a0".into(),
                req: p1,
                result: Err("profile failed".into()),
            },
            now,
        );
        let eff = a.prefetch(now);
        assert_eq!(eff.len(), 1);
        let Effect::FetchProfile {
            did,
            profile_req,
            posts_req,
        } = &eff[0]
        else {
            panic!("{eff:?}");
        };
        assert_eq!(did, "did:a0");
        assert!(profile_req.is_some() && *profile_req != Some(p1));
        assert!(posts_req.is_none(), "in-flight posts must not duplicate");

        // Now deliver profile ok and fail posts -> only posts is retried.
        a.on_msg(
            Msg::Profile {
                did: "did:a0".into(),
                req: profile_req.unwrap(),
                result: Ok(Box::new(Profile {
                    did: "did:a0".into(),
                    handle: "ok.test".into(),
                    ..Default::default()
                })),
            },
            now,
        );
        a.on_msg(
            Msg::Posts {
                did: "did:a0".into(),
                req: q1,
                result: Err("posts failed".into()),
            },
            now,
        );
        let eff = a.prefetch(now);
        assert_eq!(eff.len(), 1);
        let Effect::FetchProfile {
            profile_req,
            posts_req,
            ..
        } = &eff[0]
        else {
            panic!("{eff:?}");
        };
        assert!(profile_req.is_none(), "loaded fresh profile not refetched");
        assert!(posts_req.is_some() && *posts_req != Some(q1));
    }

    #[test]
    fn profile_and_posts_cache_refreshes_after_ttl_without_clearing_loaded_data() {
        let mut a = with_authors(1);
        let t0 = Now::current();
        a.on_key(key(KeyCode::Right), t0);
        a.on_msg(
            Msg::Profile {
                did: "did:a0".into(),
                req: a.profile_req_ids["did:a0"],
                result: Ok(Box::new(Profile {
                    did: "did:a0".into(),
                    handle: "v1.test".into(),
                    ..Default::default()
                })),
            },
            t0,
        );
        a.on_msg(
            Msg::Posts {
                did: "did:a0".into(),
                req: a.posts_req_ids["did:a0"],
                result: Ok(vec![Post {
                    text: "v1 post".into(),
                    ..Default::default()
                }]),
            },
            t0,
        );

        // Just before TTL expiry: no refresh.
        assert!(
            a.prefetch(t0.plus(Duration::from_secs(4 * 60 + 59)))
                .is_empty()
        );

        // At TTL expiry: triggers refresh while preserving existing Loaded data.
        let t1 = t0.plus(PROFILE_CACHE_TTL);
        let eff = a.prefetch(t1);
        assert_eq!(eff.len(), 1);
        let Effect::FetchProfile {
            profile_req: Some(p2),
            posts_req: Some(q2),
            ..
        } = eff[0]
        else {
            panic!("{eff:?}");
        };
        assert!(!a.needs_spin(), "loaded data stays visible, no spinner");
        assert_eq!(a.subject().unwrap().handle, "v1.test");
        assert!(
            matches!(a.posts.get("did:a0"), Some(PostsSlot::Loaded(pp)) if pp[0].text == "v1 post")
        );

        // Revisiting immediately while refresh is in flight sends no duplicate request.
        assert!(a.prefetch(t1).is_empty());

        // If the background TTL refresh fails, Loaded data stays intact and err is surfaced.
        a.on_msg(
            Msg::Profile {
                did: "did:a0".into(),
                req: p2,
                result: Err("refresh boom".into()),
            },
            t1,
        );
        a.on_msg(
            Msg::Posts {
                did: "did:a0".into(),
                req: q2,
                result: Err("posts boom".into()),
            },
            t1,
        );
        assert_eq!(a.err.as_deref(), Some("posts boom"));
        assert_eq!(a.subject().unwrap().handle, "v1.test");
        assert!(
            matches!(a.posts.get("did:a0"), Some(PostsSlot::Loaded(pp)) if pp[0].text == "v1 post")
        );

        // After another TTL interval, refresh runs again and Ok replaces Loaded data & timestamp.
        let t2 = t1.plus(PROFILE_CACHE_TTL);
        let eff = a.prefetch(t2);
        let Effect::FetchProfile {
            profile_req: Some(p3),
            posts_req: Some(q3),
            ..
        } = eff[0]
        else {
            panic!("{eff:?}");
        };
        let t3 = t2.plus(Duration::from_secs(2));
        a.on_msg(
            Msg::Profile {
                did: "did:a0".into(),
                req: p3,
                result: Ok(Box::new(Profile {
                    did: "did:a0".into(),
                    handle: "v2.test".into(),
                    ..Default::default()
                })),
            },
            t3,
        );
        a.on_msg(
            Msg::Posts {
                did: "did:a0".into(),
                req: q3,
                result: Ok(vec![Post {
                    text: "v2 post".into(),
                    ..Default::default()
                }]),
            },
            t3,
        );
        assert_eq!(a.subject().unwrap().handle, "v2.test");
        assert!(
            matches!(a.posts.get("did:a0"), Some(PostsSlot::Loaded(pp)) if pp[0].text == "v2 post")
        );
        assert_eq!(a.profile_at["did:a0"], t3.mono);
        assert_eq!(a.posts_at["did:a0"], t3.mono);
    }

    #[test]
    fn post_view_wrap_cache_reuses_lines_and_clears_on_width_change() {
        let mut a = with_authors(1);
        let now = Now::current();
        a.items[0].post.created_at = (now.wall - chrono::Duration::minutes(5)).to_rfc3339();
        a.items[0].post.text = "Current post body text that wraps cleanly".into();
        a.in_post = true;
        a.posts.insert(
            "did:a0".into(),
            PostsSlot::Loaded(vec![
                Post {
                    created_at: (now.wall - chrono::Duration::hours(2)).to_rfc3339(),
                    text: "Recent post body text".into(),
                    ..Default::default()
                },
                Post::default(), // empty post must not be cached
            ]),
        );

        let rw = a.panel_widths().1;
        let lines1 = a.post_right(rw, now);
        assert!(!lines1.is_empty());
        assert_eq!(
            a.post_clips.borrow().len(),
            2,
            "full=true and full=false cached"
        );
        assert!(
            a.post_clips
                .borrow()
                .keys()
                .any(|k| k.full && k.cw == rw - 2)
        );
        assert!(a.post_clips.borrow().keys().any(|k| !k.full && k.cw == rw));

        // Height-only resize keeps post_clips intact.
        let prev_w = a.width;
        a.on_msg(Msg::Resize(prev_w, 55), now);
        assert_eq!(a.post_clips.borrow().len(), 2);

        // Empty post directly rendered is not inserted into post_clips.
        let _ = a.render_post_cached(&Post::default(), rw, false, now);
        assert_eq!(a.post_clips.borrow().len(), 2);

        // Cached body is reused on repeat calls without growing post_clips, while the age refreshes.
        let cached = a.render_post_cached(
            &a.items[0].post,
            rw - 2,
            true,
            now.plus(Duration::from_secs(3600)),
        );
        assert_eq!(cached[0].plain(), "1h ago");
        assert_eq!(a.post_clips.borrow().len(), 2);

        // Posts sharing created_at/text/quote but differing in other rendered fields do not collide.
        let mut reply_variant = a.items[0].post.clone();
        reply_variant.reply = true;
        let reply_lines = a.render_post_cached(&reply_variant, rw - 2, true, now);
        assert!(reply_lines[0].plain().ends_with(" · reply"));
        assert_eq!(a.post_clips.borrow().len(), 3);

        let mut img_variant = a.items[0].post.clone();
        img_variant.images = vec!["https://cdn/1.jpg".into()];
        let img_lines = a.render_post_cached(&img_variant, rw - 2, true, now);
        assert!(
            img_lines
                .iter()
                .any(|l| l.plain().contains("image 1: https://cdn/1.jpg"))
        );
        assert_eq!(a.post_clips.borrow().len(), 4);

        // Width change clears old post_clips; clamp_scroll re-renders at the new panel width.
        let new_w = prev_w + 10;
        a.on_msg(Msg::Resize(new_w, 55), now);
        let new_rw = a.panel_widths().1;
        assert!(
            a.post_clips
                .borrow()
                .keys()
                .all(|k| k.cw == new_rw || k.cw == new_rw - 2),
            "old width keys cleared: {:?}",
            a.post_clips.borrow().keys().collect::<Vec<_>>()
        );
        assert_eq!(a.post_clips.borrow().len(), 2);
        let _ = a.post_right(60, now);
        assert!(a.post_clips.borrow().keys().any(|k| k.full && k.cw == 58));
        assert!(a.post_clips.borrow().keys().any(|k| !k.full && k.cw == 60));
    }

    #[test]
    fn action_invalidates_inflight_profile_refresh_and_schedules_fresh_fetch() {
        let mut a = authored(1);
        let t0 = Now::current();
        a.items[0].author.viewer.following = "at://did:me/app.bsky.graph.follow/f1".into();
        a.in_post = true;
        a.prefetch(t0);
        let loaded_profile = Profile {
            did: "did:a0".into(),
            handle: "user0.test".into(),
            viewer: crate::bsky::Viewer {
                following: "at://did:me/app.bsky.graph.follow/f1".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        a.on_msg(
            Msg::Profile {
                did: "did:a0".into(),
                req: a.profile_req_ids["did:a0"],
                result: Ok(Box::new(loaded_profile.clone())),
            },
            t0,
        );
        a.on_msg(
            Msg::Posts {
                did: "did:a0".into(),
                req: a.posts_req_ids["did:a0"],
                result: Ok(vec![]),
            },
            t0,
        );

        // Start a background TTL refresh.
        let t1 = t0.plus(PROFILE_CACHE_TTL);
        let eff = a.prefetch(t1);
        let Effect::FetchProfile {
            profile_req: Some(stale_req),
            ..
        } = eff[0]
        else {
            panic!("{eff:?}");
        };

        // Unfollow finishes while the TTL refresh is in flight.
        a.on_key(key(KeyCode::Char('u')), t1);
        let ureq = act_req(&a.on_key(key(KeyCode::Char('u')), t1));
        let eff = a.on_msg(Msg::Act(Box::new(ok_msg(&ureq, ""))), t1);
        let fresh_req = eff
            .iter()
            .find_map(|e| match e {
                Effect::FetchProfile {
                    did,
                    profile_req: Some(r),
                    ..
                } if did == "did:a0" => Some(*r),
                _ => None,
            })
            .expect("action should schedule a fresh profile fetch");
        assert_ne!(fresh_req, stale_req);
        assert!(a.subject().unwrap().viewer.following.is_empty());

        // The older in-flight response arrives with pre-action viewer state and is ignored.
        a.on_msg(
            Msg::Profile {
                did: "did:a0".into(),
                req: stale_req,
                result: Ok(Box::new(loaded_profile)),
            },
            t1,
        );
        assert!(a.subject().unwrap().viewer.following.is_empty());
    }

    #[test]
    fn follows_r_retries_failed_background_ttl_refresh() {
        let mut a = authored(2);
        let t0 = Now::current();
        let req = open_browser(&mut a, t0);
        deliver(&mut a, req, follow_page(1, ""), t0);
        let p_req1 = a.profile_req_ids["did:f0"];
        let q_req1 = a.posts_req_ids["did:f0"];
        a.on_msg(
            Msg::Profile {
                did: "did:f0".into(),
                req: p_req1,
                result: Ok(Box::new(Profile {
                    did: "did:f0".into(),
                    handle: "f0.test".into(),
                    ..Default::default()
                })),
            },
            t0,
        );
        a.on_msg(
            Msg::Posts {
                did: "did:f0".into(),
                req: q_req1,
                result: Ok(vec![]),
            },
            t0,
        );

        // Advance past TTL and trigger background refresh.
        let t1 = t0.plus(PROFILE_CACHE_TTL);
        let eff = a.prefetch(t1);
        let Effect::FetchProfile {
            profile_req: Some(p_req2),
            posts_req: Some(q_req2),
            ..
        } = eff[0]
        else {
            panic!("{eff:?}");
        };

        // Background TTL refresh fails: Loaded data stays intact, hints offer R retry.
        a.on_msg(
            Msg::Profile {
                did: "did:f0".into(),
                req: p_req2,
                result: Err("profile ttl boom".into()),
            },
            t1,
        );
        a.on_msg(
            Msg::Posts {
                did: "did:f0".into(),
                req: q_req2,
                result: Err("posts ttl boom".into()),
            },
            t1,
        );
        assert_eq!(a.err.as_deref(), Some("posts ttl boom"));
        assert_eq!(a.subject().unwrap().handle, "f0.test");
        assert_eq!(a.hint_items(), ["R retry", "esc back"]);

        // Pressing R immediately retries both failed TTL refreshes without waiting 5 minutes.
        let eff = a.on_key(key(KeyCode::Char('R')), t1);
        assert_eq!(eff.len(), 1);
        assert!(matches!(
            eff[0],
            Effect::FetchProfile {
                ref did,
                profile_req: Some(_),
                posts_req: Some(_),
            } if did == "did:f0"
        ));
        assert!(a.err.is_none());
        assert_eq!(
            a.hint_items(),
            [
                "← → move",
                "↑ ↓ scroll",
                "enter open profile",
                "esc back",
                "? help"
            ]
        );
    }

    #[test]
    fn transient_status_dims_at_3s_and_clears_at_4s() {
        let mut a = loaded(3);
        let t0 = Now::current();
        assert_eq!(a.next_status_at(t0), None, "idle app schedules no timer");

        // Trigger a transient status ("no new posts").
        let id = check_id(&a.on_key(key(KeyCode::Char('R')), t0));
        assert_eq!(a.status, "checking for new posts…");
        assert_eq!(a.status_at, None, "in-progress message is sticky");
        assert_eq!(a.next_status_at(t0), None);
        a.on_msg(
            Msg::Check {
                id,
                manual: true,
                result: Ok(outcome(&[], false)),
            },
            t0,
        );
        assert_eq!(a.status, "no new posts");
        assert!(a.status_visible(t0) && !a.status_dimmed(t0));
        assert_eq!(a.next_status_at(t0), Some(t0.mono + STATUS_DIM_AFTER));

        let t2 = t0.plus(Duration::from_secs(2));
        assert!(a.status_visible(t2) && !a.status_dimmed(t2));
        assert_eq!(a.next_status_at(t2), Some(t0.mono + STATUS_DIM_AFTER));

        // At 3s: dims, remains visible, next deadline is 4s.
        let t3 = t0.plus(STATUS_DIM_AFTER);
        a.on_msg(Msg::StatusTick, t3);
        assert_eq!(a.status, "no new posts");
        assert!(a.status_visible(t3) && a.status_dimmed(t3));
        assert_eq!(
            a.next_status_at(t3),
            Some(t0.mono + STATUS_DIM_AFTER + STATUS_CLEAR_AFTER)
        );

        // At 4s: clears and disarms timer.
        let t4 = t0.plus(STATUS_DIM_AFTER + STATUS_CLEAR_AFTER);
        a.on_msg(Msg::StatusTick, t4);
        assert!(a.status.is_empty());
        assert_eq!(a.status_at, None);
        assert!(!a.status_visible(t4) && !a.status_dimmed(t4));
        assert_eq!(a.next_status_at(t4), None);

        // Navigating clears an active transient status and disarms the timer.
        a.set_status("liked", t4);
        assert_eq!(a.next_status_at(t4), Some(t4.mono + STATUS_DIM_AFTER));
        a.on_key(key(KeyCode::Down), t4);
        assert!(a.status.is_empty());
        assert_eq!(a.status_at, None);
        assert_eq!(a.next_status_at(t4), None);
    }

    #[test]
    fn newer_status_restarts_timer_and_restores_brightness() {
        let mut a = loaded(2);
        let t0 = Now::current();
        a.set_status("liked", t0);

        let t_dim = t0.plus(STATUS_DIM_AFTER + Duration::from_millis(500));
        assert!(a.status_visible(t_dim) && a.status_dimmed(t_dim));

        // A newer message restarts the timer from t_dim and restores full brightness.
        a.set_status("deleted post", t_dim);
        assert!(a.status_visible(t_dim) && !a.status_dimmed(t_dim));
        assert_eq!(a.next_status_at(t_dim), Some(t_dim.mono + STATUS_DIM_AFTER));

        // Still visible and bright past the original message's clear deadline.
        let t_old_clear = t0.plus(STATUS_DIM_AFTER + STATUS_CLEAR_AFTER + Duration::from_millis(1));
        a.on_msg(Msg::StatusTick, t_old_clear);
        assert_eq!(a.status, "deleted post");
        assert!(a.status_visible(t_old_clear) && !a.status_dimmed(t_old_clear));

        let t_new_dim = t_dim.plus(STATUS_DIM_AFTER);
        a.on_msg(Msg::StatusTick, t_new_dim);
        assert!(a.status_visible(t_new_dim) && a.status_dimmed(t_new_dim));

        let t_new_clear = t_dim.plus(STATUS_DIM_AFTER + STATUS_CLEAR_AFTER);
        a.on_msg(Msg::StatusTick, t_new_clear);
        assert!(a.status.is_empty() && a.next_status_at(t_new_clear).is_none());
    }

    #[test]
    fn motion_off_clears_without_dimming_and_disables_animations() {
        let mut a = app();
        a.motion = false;
        let t0 = Now::current();

        // Spinner disabled even while loading.
        assert!(a.follow_loading);
        assert!(!a.needs_spin());

        let eff = a.start();
        let Effect::LoadPage { id, .. } = eff[0].clone() else {
            panic!()
        };
        a.on_msg(
            Msg::Page {
                id,
                result: Ok((vec![item("old0", "")], String::new())),
            },
            t0,
        );
        a.on_msg(
            Msg::CandidatesLoaded {
                result: Ok((Vec::new(), Some(HashMap::new()))),
            },
            t0,
        );

        // Fancy refresh does not populate `fresh` or schedule animation ticks.
        let id = check_id(&a.on_msg(Msg::RefreshTick, t0));
        let eff = a.on_msg(
            Msg::Check {
                id,
                manual: false,
                result: Ok(outcome(&["new0"], false)),
            },
            t0,
        );
        assert!(a.fresh.is_empty());
        assert!(!eff.iter().any(|e| matches!(e, Effect::ScheduleAnim)));
        assert!(!a.is_fresh(&item("new0", "").key(), t0));
        assert_eq!(a.fresh_color(&item("new0", "").key(), t0), None);
        assert_eq!(a.status, "1 new post");

        // Status never dims and clears directly at 3s.
        let t_before = t0.plus(STATUS_DIM_AFTER - Duration::from_millis(1));
        assert!(a.status_visible(t_before) && !a.status_dimmed(t_before));
        assert_eq!(a.next_status_at(t_before), Some(t0.mono + STATUS_DIM_AFTER));

        let t3 = t0.plus(STATUS_DIM_AFTER);
        assert!(!a.status_dimmed(t3));
        a.on_msg(Msg::StatusTick, t3);
        assert!(a.status.is_empty());
        assert_eq!(a.status_at, None);
        assert_eq!(a.next_status_at(t3), None);
    }

    #[test]
    fn errors_confirmations_in_progress_and_pending_save_never_timeout() {
        let t0 = Now::current();
        let t60 = t0.plus(Duration::from_secs(60));

        // In-progress: "still loading the timeline"
        let mut loading_app = app();
        loading_app.on_key(key(KeyCode::Char('R')), t0);
        assert_eq!(loading_app.status, "still loading the timeline");
        assert_eq!(loading_app.next_status_at(t0), None);
        loading_app.on_msg(Msg::StatusTick, t60);
        assert_eq!(loading_app.status, "still loading the timeline");

        // In-progress: "checking for new posts…"
        let mut a = loaded(2);
        a.items[0].author.viewer.following = "at://did:me/app.bsky.graph.follow/f1".into();
        a.items[1].author.did = "did:me".into();
        a.on_key(key(KeyCode::Char('R')), t0);
        assert_eq!(a.status, "checking for new posts…");
        assert_eq!(a.next_status_at(t0), None);
        a.on_msg(Msg::StatusTick, t60);
        assert_eq!(a.status, "checking for new posts…");
        a.checking = false;

        // Error stays untouched.
        a.err = Some("network boom".into());
        a.on_msg(Msg::StatusTick, t60);
        assert_eq!(a.err.as_deref(), Some("network boom"));

        // Confirmations: unfollow (`u`), block followed (`b`), delete own post (`d`).
        a.on_key(key(KeyCode::Char('u')), t0);
        assert!(a.status.starts_with("Unfollow "));
        assert_eq!(a.next_status_at(t0), None);
        a.on_msg(Msg::StatusTick, t60);
        assert!(a.status.starts_with("Unfollow "));

        a.on_key(key(KeyCode::Char('b')), t0);
        assert!(a.status.contains("Press b again to block them."));
        assert_eq!(a.next_status_at(t0), None);
        a.on_msg(Msg::StatusTick, t60);
        assert!(a.status.contains("Press b again to block them."));

        a.on_key(key(KeyCode::Down), t0);
        a.on_key(key(KeyCode::Char('d')), t0);
        assert_eq!(a.status, "Press d again to delete this post.");
        assert_eq!(a.next_status_at(t0), None);
        a.on_msg(Msg::StatusTick, t60);
        assert_eq!(a.status, "Press d again to delete this post.");

        // Pending-save warning (`action completed; decision has not been saved` and quit prompt).
        a.pending = Some(crate::tui::actions::ActMsg {
            undo: UndoEntry {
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
        a.set_sticky_status("action completed; decision has not been saved");
        assert_eq!(a.next_status_at(t0), None);
        a.on_msg(Msg::StatusTick, t60);
        assert_eq!(a.status, "action completed; decision has not been saved");
        a.on_key(key(KeyCode::Char('q')), t0);
        assert_eq!(
            a.status,
            "decision has not been saved; press r to retry saving before quitting"
        );
        assert_eq!(a.next_status_at(t0), None);
        a.on_msg(Msg::StatusTick, t60);
        assert_eq!(
            a.status,
            "decision has not been saved; press r to retry saving before quitting"
        );

        // In-progress quitting while busy.
        a.pending = None;
        a.busy = true;
        a.on_key(key(KeyCode::Char('q')), t0);
        assert_eq!(a.status, "finishing action before quitting…");
        assert_eq!(a.next_status_at(t0), None);
        a.on_msg(Msg::StatusTick, t60);
        assert_eq!(a.status, "finishing action before quitting…");
    }

    #[test]
    fn like_pulse_steps_and_stops_timer_on_success_only() {
        let mut a = loaded(2);
        let t0 = Now::current();
        let target = a.items[0].clone();

        // Already-liked post loaded from a page does not pulse.
        let mut preliked = item("pre", "");
        preliked.like = "at://did:me/app.bsky.feed.like/existing".into();
        a.items.push(preliked.clone());
        assert_eq!(a.like_pulse_color(&preliked.uri, t0), None);
        assert!(a.like_pulses.is_empty());

        // Failed like does not pulse.
        let eff = a.on_msg(
            Msg::Liked(Box::new(LikedMsg {
                item: target.clone(),
                like: String::new(),
                unlike: false,
                err: Some("boom".into()),
            })),
            t0,
        );
        assert!(a.like_pulses.is_empty());
        assert!(!eff.iter().any(|e| matches!(e, Effect::ScheduleAnim)));

        // Successful like starts pulse and schedules animation timer.
        let eff = a.on_msg(
            Msg::Liked(Box::new(LikedMsg {
                item: target.clone(),
                like: "at://did:me/app.bsky.feed.like/new1".into(),
                unlike: false,
                err: None,
            })),
            t0,
        );
        assert!(a.animating);
        assert!(eff.iter().any(|e| matches!(e, Effect::ScheduleAnim)));
        assert_eq!(
            a.like_pulse_color(&target.uri, t0),
            Some(a.theme.like_pulse[0])
        );
        assert_eq!(
            a.like_pulse_color(&target.uri, t0.plus(Duration::from_millis(100))),
            Some(a.theme.like_pulse[1])
        );
        assert_eq!(
            a.like_pulse_color(&target.uri, t0.plus(Duration::from_millis(200))),
            Some(a.theme.like_pulse[2])
        );

        // Mid-pulse AnimTick keeps timer running.
        let eff = a.on_msg(Msg::AnimTick, t0.plus(Duration::from_millis(160)));
        assert_eq!(eff, [Effect::ScheduleAnim]);
        assert!(a.animating);

        // End of pulse clears state and stops the timer.
        let t_end = t0.plus(LIKE_PULSE_FOR);
        let eff = a.on_msg(Msg::AnimTick, t_end);
        assert!(eff.is_empty());
        assert!(!a.animating);
        assert!(a.like_pulses.is_empty());
        assert_eq!(a.like_pulse_color(&target.uri, t_end), None);

        // Unlike never pulses and cancels any active pulse.
        a.like_pulses.insert(target.uri.clone(), t_end.mono);
        let eff = a.on_msg(
            Msg::Liked(Box::new(LikedMsg {
                item: a.items[0].clone(),
                like: String::new(),
                unlike: true,
                err: None,
            })),
            t_end,
        );
        assert!(a.like_pulses.is_empty());
        assert!(!eff.iter().any(|e| matches!(e, Effect::ScheduleAnim)));
    }

    #[test]
    fn like_pulse_disabled_by_motion_off_and_no_color() {
        let t0 = Now::current();
        for (motion, color) in [(false, true), (true, false)] {
            let mut a = loaded(1);
            a.motion = motion;
            a.theme = Theme::named("dark", true, color);
            let target = a.items[0].clone();
            let eff = a.on_msg(
                Msg::Liked(Box::new(LikedMsg {
                    item: target.clone(),
                    like: "at://did:me/app.bsky.feed.like/l1".into(),
                    unlike: false,
                    err: None,
                })),
                t0,
            );
            assert!(a.like_pulses.is_empty(), "motion={motion} color={color}");
            assert!(!a.animating, "motion={motion} color={color}");
            assert!(!eff.iter().any(|e| matches!(e, Effect::ScheduleAnim)));
            assert_eq!(a.like_pulse_color(&target.uri, t0), None);
        }
    }

    #[test]
    fn page_load_clears_still_loading_status_only() {
        let t0 = Now::current();

        // Ok page load clears "still loading the timeline".
        let mut a = app();
        let eff = a.start();
        let Effect::LoadPage { id, .. } = eff[0].clone() else {
            panic!()
        };
        a.on_key(key(KeyCode::Char('R')), t0);
        assert_eq!(a.status, "still loading the timeline");
        a.on_msg(
            Msg::Page {
                id,
                result: Ok((vec![item("p0", "")], String::new())),
            },
            t0,
        );
        assert!(!a.follow_loading);
        assert!(a.status.is_empty());

        // Err page load also clears "still loading the timeline".
        let mut b = app();
        let eff = b.start();
        let Effect::LoadPage { id, .. } = eff[0].clone() else {
            panic!()
        };
        b.on_key(key(KeyCode::Char('R')), t0);
        assert_eq!(b.status, "still loading the timeline");
        b.on_msg(
            Msg::Page {
                id,
                result: Err("page boom".into()),
            },
            t0,
        );
        assert!(!b.follow_loading);
        assert!(b.status.is_empty());
        assert_eq!(b.err.as_deref(), Some("page boom"));

        // Unrelated status is preserved when page finishes loading.
        let mut c = app();
        let eff = c.start();
        let Effect::LoadPage { id, .. } = eff[0].clone() else {
            panic!()
        };
        c.set_sticky_status("something else");
        c.on_msg(
            Msg::Page {
                id,
                result: Ok((vec![item("p0", "")], String::new())),
            },
            t0,
        );
        assert!(!c.follow_loading);
        assert_eq!(c.status, "something else");
    }

    #[test]
    fn failed_actions_clear_quitting_status_and_delete_confirm() {
        let t0 = Now::current();

        // Act failure
        let mut a = loaded(1);
        a.busy = true;
        a.on_key(key(KeyCode::Char('q')), t0);
        assert!(a.quitting && a.status == "finishing action before quitting…");
        a.on_msg(
            Msg::Act(Box::new(ActMsg {
                undo: UndoEntry {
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
                err: Some("act boom".into()),
            })),
            t0,
        );
        assert!(!a.quitting && a.status.is_empty());
        assert_eq!(a.err.as_deref(), Some("act boom"));

        // Posted failure
        let mut a = loaded(1);
        a.busy = true;
        a.on_key(key(KeyCode::Char('q')), t0);
        assert!(a.quitting && a.status == "finishing action before quitting…");
        a.on_msg(
            Msg::Posted(Box::new(PostedMsg {
                text: "draft".into(),
                uri: String::new(),
                reply: None,
                quote: None,
                repost: false,
                err: Some("post boom".into()),
            })),
            t0,
        );
        assert!(!a.quitting && a.status.is_empty());
        assert_eq!(a.err.as_deref(), Some("post boom"));

        // Liked failure
        let mut a = loaded(1);
        let target = a.items[0].clone();
        a.busy = true;
        a.on_key(key(KeyCode::Char('q')), t0);
        assert!(a.quitting && a.status == "finishing action before quitting…");
        a.on_msg(
            Msg::Liked(Box::new(LikedMsg {
                item: target,
                like: String::new(),
                unlike: false,
                err: Some("like boom".into()),
            })),
            t0,
        );
        assert!(!a.quitting && a.status.is_empty());
        assert_eq!(a.err.as_deref(), Some("like boom"));

        // Deleted failure (with q pressed while busy)
        let mut a = loaded(1);
        a.items[0].author.did = "did:me".into();
        let own = a.items[0].clone();
        a.busy = true;
        a.on_key(key(KeyCode::Char('q')), t0);
        assert!(a.quitting && a.status == "finishing action before quitting…");
        a.on_msg(
            Msg::Deleted(Box::new(DeletedMsg {
                item: own.clone(),
                err: Some("delete boom".into()),
            })),
            t0,
        );
        assert!(!a.quitting && a.status.is_empty());
        assert_eq!(a.err.as_deref(), Some("delete boom"));

        // Confirming `d` clears the confirmation prompt before the request runs.
        a.on_key(key(KeyCode::Char('d')), t0);
        assert_eq!(a.status, "Press d again to delete this post.");
        let eff = a.on_key(key(KeyCode::Char('d')), t0);
        assert!(matches!(eff.as_slice(), [Effect::DeletePost(_)]));
        assert!(a.status.is_empty());
        a.on_msg(
            Msg::Deleted(Box::new(DeletedMsg {
                item: own,
                err: Some("delete boom 2".into()),
            })),
            t0,
        );
        assert!(a.status.is_empty());
        assert_eq!(a.err.as_deref(), Some("delete boom 2"));
    }
}
