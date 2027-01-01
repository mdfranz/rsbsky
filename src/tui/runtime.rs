//! The async event loop around [`FeedApp`]: terminal lifecycle, input, timers, and the
//! background requests whose results come back as messages.
//!
//! Requests run as spawned tasks, so slow HTTP never blocks input or redraws and quitting
//! is immediate: shutdown aborts every outstanding task.

use std::collections::{BTreeMap, HashSet};
use std::io::{self, Write};
use std::sync::Arc;
use std::time::Duration;

use crossterm::event::{
    DisableBracketedPaste, EnableBracketedPaste, Event, EventStream, KeyEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use futures_util::StreamExt;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use tokio::sync::{OnceCell, mpsc};
use tokio::task::JoinSet;
use tokio::time::{Instant, Interval, MissedTickBehavior, interval_at};
use tracing::Instrument;

use super::actions::run_act;
use super::compose::{run_delete_post, run_like, run_post, run_repost};
use super::feed::RECENT_POSTS;
use super::feed::{ANIM_TICK, CHECK_PAGES, CheckOutcome, Effect, FeedApp, Msg, Now, PAGE_SIZE};
use super::links::{LinkMode, LinkPass};
use super::picker::open_url_with;
use super::render::render;
use crate::app::{feed_candidates_from_client, is_new_entry};
use crate::bsky::{Client, FeedItem};
use crate::store::{Audit, Entry};

/// How the runtime loads the Candidates tab (`Reposts` in `feed`, `New followers` in `review`).
#[derive(Clone)]
pub enum CandidateLoader {
    Feed {
        pages: usize,
        backlog: bool,
        entries: BTreeMap<String, Entry>,
    },
    Review {
        /// Limit to the newest `N` followers (`<= 0` means all), matching `review --since`
        /// and `App::followers`.
        since: i64,
        backlog: bool,
        entries: BTreeMap<String, Entry>,
    },
    Posts,
}

/// Alternate scroll mode (DEC 1007): the terminal sends the wheel as Up/Down on the alternate
/// screen. Unlike mouse capture this keeps text selection and link clicks. The user's setting
/// is saved first and put back on exit, because some terminals have it on already.
const WHEEL_ON: &[u8] = b"\x1b[?1007s\x1b[?1007h";
const WHEEL_OFF: &[u8] = b"\x1b[?1007r";

/// Puts the terminal in raw mode on the alternate screen and restores it on drop, whether
/// the program ends normally, with an error, or by unwinding from a panic.
pub struct TerminalGuard;

impl TerminalGuard {
    pub fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        if let Err(e) = execute!(
            io::stdout(),
            EnterAlternateScreen,
            EnableBracketedPaste,
            crossterm::cursor::Hide
        ) {
            let _ = execute!(
                io::stdout(),
                crossterm::cursor::Show,
                DisableBracketedPaste,
                LeaveAlternateScreen
            );
            let _ = disable_raw_mode(); // partial initialization: undo what succeeded
            return Err(e);
        }
        let guard = TerminalGuard; // from here on, drop undoes the setup
        let mut out = io::stdout();
        out.write_all(WHEEL_ON)?;
        out.flush()?;
        Ok(guard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

/// Idempotent: closes any open hyperlink, resets styling, shows the cursor, leaves the
/// alternate screen and raw mode.
pub fn restore_terminal() {
    let mut out = io::stdout();
    let _ = out.write_all(b"\x1b]8;;\x1b\\\x1b[0m");
    let _ = out.write_all(WHEEL_OFF);
    let _ = execute!(
        out,
        crossterm::cursor::Show,
        DisableBracketedPaste,
        LeaveAlternateScreen
    );
    let _ = disable_raw_mode();
    let _ = out.flush();
}

/// Restores the terminal before the default panic message prints, so it is readable.
pub fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        previous(info);
    }));
}

/// Reads up to [`CHECK_PAGES`] pages of the timeline (or your own posts when `own_posts`
/// is true) and returns the posts that are not in `known`, stopping at the first page that
/// overlaps it or when the cursor ends. Reports a gap when the limit is reached without any overlap.
pub async fn run_check_with(
    client: &Client,
    known: &HashSet<String>,
    own_posts: bool,
) -> Result<CheckOutcome, String> {
    let mut fresh = Vec::new();
    let mut got = HashSet::new();
    let mut cursor = String::new();
    for _ in 0..CHECK_PAGES {
        let (items, next) = if own_posts {
            client.get_own_posts(&cursor, PAGE_SIZE).await
        } else {
            client.get_timeline(&cursor, PAGE_SIZE).await
        }
        .map_err(|e| e.to_string())?;
        let mut overlap = false;
        for it in items {
            let key = it.key();
            if known.contains(&key) {
                overlap = true;
            } else if got.insert(key) {
                fresh.push(it);
            }
        }
        if overlap || next.is_empty() {
            return Ok(CheckOutcome {
                items: fresh,
                gap: false,
            });
        }
        cursor = next;
    }
    Ok(CheckOutcome {
        items: fresh,
        gap: true,
    })
}

/// Reads up to [`CHECK_PAGES`] pages of the home timeline for refresh checks.
pub async fn run_check(client: &Client, known: &HashSet<String>) -> Result<CheckOutcome, String> {
    run_check_with(client, known, false).await
}

async fn tick_or_pending(i: &mut Option<Interval>) {
    match i {
        Some(i) => {
            i.tick().await;
        }
        None => std::future::pending().await,
    }
}

type FirstPage = (Vec<FeedItem>, String);

/// Fetches the shared startup timeline page (`limit=100`) and caches only `Ok` results so
/// transient startup errors are not pinned for the whole session.
///
/// Page 1 fetches 100 items (matching Go `bskyban` commit `4e32a71`) so Following and the
/// Reposts candidate scan share one startup request; subsequent Following pages and refresh
/// checks use [`PAGE_SIZE`] (50).
async fn load_first_page(cell: &OnceCell<FirstPage>, c: &Client) -> Result<FirstPage, String> {
    cell.get_or_try_init(|| async { c.get_timeline("", 100).await.map_err(|e| e.to_string()) })
        .await
        .cloned()
}

struct ShutdownSignals {
    #[cfg(unix)]
    sigterm: tokio::signal::unix::Signal,
    #[cfg(unix)]
    sighup: tokio::signal::unix::Signal,
    #[cfg(windows)]
    ctrl_close: tokio::signal::windows::CtrlClose,
    #[cfg(windows)]
    ctrl_shutdown: tokio::signal::windows::CtrlShutdown,
}

impl ShutdownSignals {
    fn new() -> io::Result<Self> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            Ok(Self {
                sigterm: signal(SignalKind::terminate())?,
                sighup: signal(SignalKind::hangup())?,
            })
        }
        #[cfg(windows)]
        {
            Ok(Self {
                ctrl_close: tokio::signal::windows::ctrl_close()?,
                ctrl_shutdown: tokio::signal::windows::ctrl_shutdown()?,
            })
        }
        #[cfg(not(any(unix, windows)))]
        {
            Ok(Self {})
        }
    }

    async fn recv(&mut self) {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = self.sigterm.recv() => {}
                _ = self.sighup.recv() => {}
            }
        }
        #[cfg(windows)]
        {
            tokio::select! {
                _ = self.ctrl_close.recv() => {}
                _ = self.ctrl_shutdown.recv() => {}
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            std::future::pending::<()>().await;
        }
    }
}

/// Runs the feed or review UI until the user quits.
pub async fn run(
    mut app: FeedApp,
    client: Client,
    audit: Audit,
    loader: CandidateLoader,
    browser: Option<String>,
) -> io::Result<()> {
    app.commit = env!("RSBSKY_COMMIT");
    let client = Arc::new(client);
    let first_page: Arc<OnceCell<FirstPage>> = Arc::new(OnceCell::new());
    let mut first_page_used = false;
    let loader = Arc::new(loader);
    install_panic_hook();
    let _guard = TerminalGuard::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    // No terminal.clear(): it asks the terminal for the cursor position (ESC[6n) and fails
    // when the terminal does not answer. The alternate screen is already blank.
    let size = terminal.size()?;
    app.on_msg(Msg::Resize(size.width, size.height), Now::current());

    let (tx, mut rx) = mpsc::unbounded_channel::<Msg>();
    let mut tasks: JoinSet<()> = JoinSet::new();
    let mut events = EventStream::new();
    let mut refresh = (!app.refresh.is_zero()).then(|| {
        let mut i = interval_at(Instant::now() + app.refresh, app.refresh);
        i.set_missed_tick_behavior(MissedTickBehavior::Delay);
        i
    });
    let mut spin = tokio::time::interval(Duration::from_millis(100));
    let mut anim_at: Option<Instant> = None;
    let mut shutdown = ShutdownSignals::new()?;
    let mut links = LinkPass::new(LinkMode::detect());

    let mut pending = app.start();
    let mut quit = false;
    loop {
        // perform effects
        for effect in std::mem::take(&mut pending) {
            match effect {
                Effect::Quit => quit = true,
                Effect::ScheduleAnim => anim_at = Some(Instant::now() + ANIM_TICK),
                Effect::Audit(ev) => {
                    if let Err(e) = audit.log(*ev) {
                        pending.extend(app.on_msg(Msg::AuditFailed(e.to_string()), Now::current()));
                    }
                }
                Effect::FetchProfile {
                    did,
                    profile_req,
                    posts_req,
                } => {
                    if let Some(req) = profile_req {
                        let (c1, tx1, d1) = (client.clone(), tx.clone(), did.clone());
                        let span =
                            tracing::info_span!("fetch profile", logfire.msg = "fetch profile");
                        tasks.spawn(
                            async move {
                                let result = c1
                                    .get_profile(&d1)
                                    .await
                                    .map(Box::new)
                                    .map_err(|e| e.to_string());
                                let _ = tx1.send(Msg::Profile {
                                    did: d1,
                                    req,
                                    result,
                                });
                            }
                            .instrument(span),
                        );
                    }
                    if let Some(req) = posts_req {
                        let (c, tx) = (client.clone(), tx.clone());
                        let span = tracing::info_span!(
                            "fetch recent posts",
                            logfire.msg = "fetch recent posts"
                        );
                        tasks.spawn(
                            async move {
                                let result = c
                                    .get_recent_posts(&did, RECENT_POSTS)
                                    .await
                                    .map_err(|e| e.to_string());
                                let _ = tx.send(Msg::Posts { did, req, result });
                            }
                            .instrument(span),
                        );
                    }
                }
                Effect::Open {
                    urls,
                    status,
                    err_prefix,
                } => {
                    // launching is non-blocking; stop at the first failure like Go does
                    let result = urls
                        .iter()
                        .try_for_each(|u| open_url_with(u, browser.as_deref()))
                        .map_err(|e| e.to_string());
                    pending.extend(app.on_msg(
                        Msg::OpenDone {
                            result,
                            status,
                            err_prefix,
                        },
                        Now::current(),
                    ));
                }
                Effect::Act(req) => {
                    // Not aborted on quit while busy: the loop keeps running until the result
                    // arrives, so the action is always saved and audited.
                    let (c, tx) = (client.clone(), tx.clone());
                    let kind = req.kind();
                    let span = tracing::info_span!(
                        "moderation action",
                        logfire.msg = %format_args!("moderation action: {kind}"),
                        kind,
                        outcome = tracing::field::Empty,
                        lifted = tracing::field::Empty,
                    );
                    tasks.spawn(
                        async move {
                            let msg = run_act(&c, *req).await;
                            let span = tracing::Span::current();
                            span.record("outcome", if msg.err.is_none() { "ok" } else { "error" });
                            span.record("lifted", msg.lifted);
                            let _ = tx.send(Msg::Act(Box::new(msg)));
                        }
                        .instrument(span),
                    );
                }
                Effect::LoadFollows { req, actor, cursor } => {
                    let (c, tx) = (client.clone(), tx.clone());
                    let span = tracing::info_span!(
                        "load follows page",
                        logfire.msg = "load follows page",
                        first = cursor.is_empty()
                    );
                    tasks.spawn(
                        async move {
                            let result = c
                                .get_follows_page(&actor, &cursor)
                                .await
                                .map_err(|e| e.to_string());
                            let _ = tx.send(Msg::FollowsPage { req, result });
                        }
                        .instrument(span),
                    );
                }
                Effect::Post { text, reply, quote } => {
                    let (c, tx) = (client.clone(), tx.clone());
                    let span = tracing::info_span!(
                        "post action",
                        logfire.msg = "post action",
                        outcome = tracing::field::Empty,
                    );
                    tasks.spawn(
                        async move {
                            let msg = run_post(&c, text, reply, quote).await;
                            tracing::Span::current()
                                .record("outcome", if msg.err.is_none() { "ok" } else { "error" });
                            let _ = tx.send(Msg::Posted(Box::new(msg)));
                        }
                        .instrument(span),
                    );
                }
                Effect::Repost { quote } => {
                    let (c, tx) = (client.clone(), tx.clone());
                    let span = tracing::info_span!(
                        "repost action",
                        logfire.msg = "repost action",
                        outcome = tracing::field::Empty,
                    );
                    tasks.spawn(
                        async move {
                            let msg = run_repost(&c, quote).await;
                            tracing::Span::current()
                                .record("outcome", if msg.err.is_none() { "ok" } else { "error" });
                            let _ = tx.send(Msg::Posted(Box::new(msg)));
                        }
                        .instrument(span),
                    );
                }
                Effect::Like(item) => {
                    let (c, tx) = (client.clone(), tx.clone());
                    let kind = if item.like.is_empty() {
                        "like"
                    } else {
                        "unlike"
                    };
                    let span = tracing::info_span!(
                        "like action",
                        logfire.msg = %format_args!("{kind} action"),
                        kind,
                        outcome = tracing::field::Empty,
                    );
                    tasks.spawn(
                        async move {
                            let msg = run_like(&c, *item).await;
                            tracing::Span::current()
                                .record("outcome", if msg.err.is_none() { "ok" } else { "error" });
                            let _ = tx.send(Msg::Liked(Box::new(msg)));
                        }
                        .instrument(span),
                    );
                }
                Effect::DeletePost(item) => {
                    let (c, tx) = (client.clone(), tx.clone());
                    let span = tracing::info_span!(
                        "delete post action",
                        logfire.msg = "delete post action",
                        outcome = tracing::field::Empty,
                    );
                    tasks.spawn(
                        async move {
                            let msg = run_delete_post(&c, *item).await;
                            tracing::Span::current()
                                .record("outcome", if msg.err.is_none() { "ok" } else { "error" });
                            let _ = tx.send(Msg::Deleted(Box::new(msg)));
                        }
                        .instrument(span),
                    );
                }
                Effect::LoadCandidates => {
                    let (c, tx, loader, fp) = (
                        client.clone(),
                        tx.clone(),
                        loader.clone(),
                        first_page.clone(),
                    );
                    let kind = match loader.as_ref() {
                        CandidateLoader::Feed { .. } => "feed",
                        CandidateLoader::Review { .. } => "review",
                        CandidateLoader::Posts => "posts",
                    };
                    let span = tracing::info_span!(
                        "load candidates",
                        logfire.msg = "load candidates",
                        kind
                    );
                    tasks.spawn(
                        async move {
                            let result = match loader.as_ref() {
                                CandidateLoader::Feed {
                                    pages,
                                    backlog,
                                    entries,
                                } => {
                                    let first = load_first_page(&fp, &c).await;
                                    match first {
                                        Ok((items, next)) => feed_candidates_from_client(
                                            &c, entries, items, next, *pages, *backlog,
                                        )
                                        .await
                                        .map(|(list, rc)| (list, Some(rc)))
                                        .map_err(|e| e.to_string()),
                                        Err(e) => Err(e),
                                    }
                                }
                                CandidateLoader::Review {
                                    since,
                                    backlog,
                                    entries,
                                } => c
                                    .get_followers(*since)
                                    .await
                                    .map(|fs| {
                                        let list = fs
                                            .into_iter()
                                            .filter(|f| is_new_entry(&c.did, entries, f, *backlog))
                                            .collect();
                                        (list, None)
                                    })
                                    .map_err(|e| e.to_string()),
                                CandidateLoader::Posts => Ok((Vec::new(), None)),
                            };
                            let _ = tx.send(Msg::CandidatesLoaded { result });
                        }
                        .instrument(span),
                    );
                }
                Effect::LoadPage { id, cursor } => {
                    let (c, tx) = (client.clone(), tx.clone());
                    let own_posts = matches!(loader.as_ref(), CandidateLoader::Posts);
                    let use_shared = cursor.is_empty()
                        && !first_page_used
                        && matches!(loader.as_ref(), CandidateLoader::Feed { .. });
                    if use_shared {
                        first_page_used = true;
                    }
                    let fp = first_page.clone();
                    let span = tracing::info_span!(
                        "load timeline page",
                        logfire.msg = "load timeline page",
                        first = cursor.is_empty(),
                        items = tracing::field::Empty,
                    );
                    tasks.spawn(
                        async move {
                            let result = if use_shared {
                                load_first_page(&fp, &c).await
                            } else if own_posts {
                                c.get_own_posts(&cursor, PAGE_SIZE)
                                    .await
                                    .map_err(|e| e.to_string())
                            } else {
                                c.get_timeline(&cursor, PAGE_SIZE)
                                    .await
                                    .map_err(|e| e.to_string())
                            };
                            if let Ok((items, _)) = &result {
                                tracing::Span::current().record("items", items.len());
                            }
                            let _ = tx.send(Msg::Page { id, result });
                        }
                        .instrument(span),
                    );
                }
                Effect::Check { id, manual, known } => {
                    let (c, tx) = (client.clone(), tx.clone());
                    let own_posts = matches!(loader.as_ref(), CandidateLoader::Posts);
                    let span = tracing::info_span!(
                        "refresh check",
                        logfire.msg = "refresh check",
                        manual,
                        outcome = tracing::field::Empty,
                        new_posts = tracing::field::Empty,
                        gap = tracing::field::Empty,
                    );
                    tasks.spawn(
                        async move {
                            let result = run_check_with(&c, &known, own_posts).await;
                            let span = tracing::Span::current();
                            match &result {
                                Ok(o) => {
                                    span.record("outcome", "ok");
                                    span.record("new_posts", o.items.len());
                                    span.record("gap", o.gap);
                                }
                                Err(_) => {
                                    span.record("outcome", "error");
                                }
                            }
                            let _ = tx.send(Msg::Check { id, manual, result });
                        }
                        .instrument(span),
                    );
                }
            }
        }
        if quit {
            break;
        }

        // draw, then lay hyperlinks over the flushed frame
        let now = Now::current();
        let mut regions = Vec::new();
        let frame = terminal.draw(|f| regions = render(&app, f.buffer_mut(), now))?;
        let bytes = links.bytes(frame.buffer, regions);
        if !bytes.is_empty() {
            let w = terminal.backend_mut();
            w.write_all(&bytes)?;
            w.flush()?;
        }

        let anim_sleep = async {
            match anim_at {
                Some(t) => tokio::time::sleep_until(t).await,
                None => std::future::pending().await,
            }
        };
        let status_deadline = app.next_status_at(now).map(Instant::from_std);
        let status_sleep = async {
            match status_deadline {
                Some(t) => tokio::time::sleep_until(t).await,
                None => std::future::pending().await,
            }
        };
        let msgs: Vec<Msg> = tokio::select! {
            ev = events.next() => match ev {
                Some(Ok(Event::Key(k))) if k.kind != KeyEventKind::Release => {
                    pending.extend(app.on_key(k, Now::current()));
                    Vec::new()
                }
                Some(Ok(Event::Paste(text))) => vec![Msg::Paste(text)],
                Some(Ok(Event::Resize(w, h))) => vec![Msg::Resize(w, h)],
                Some(Ok(_)) => Vec::new(),
                Some(Err(e)) => return Err(e),
                None => break, // input closed
            },
            Some(m) = rx.recv() => vec![m],
            _ = tick_or_pending(&mut refresh) => vec![Msg::RefreshTick],
            _ = spin.tick(), if app.needs_spin() => vec![Msg::SpinTick],
            _ = anim_sleep => { anim_at = None; vec![Msg::AnimTick] },
            _ = status_sleep => vec![Msg::StatusTick],
            _ = shutdown.recv() => { quit = true; Vec::new() },
        };
        for m in msgs {
            pending.extend(app.on_msg(m, Now::current()));
        }
        if quit {
            break;
        }
    }

    // Outstanding requests must not keep the process alive or the terminal busy.
    tasks.abort_all();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn load_first_page_does_not_cache_errors_and_caches_ok() {
        let server = MockServer::start().await;
        // First request fails with HTTP 500; second request succeeds.
        Mock::given(method("GET"))
            .and(path("/xrpc/app.bsky.feed.getTimeline"))
            .and(query_param("limit", "100"))
            .respond_with(ResponseTemplate::new(500))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/xrpc/app.bsky.feed.getTimeline"))
            .and(query_param("limit", "100"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "cursor": "p2",
                "feed": [{
                    "post": {
                        "uri": "at://did:a/app.bsky.feed.post/1",
                        "cid": "c1",
                        "author": { "did": "did:a", "handle": "a.test" },
                        "record": { "text": "hello", "createdAt": "2026-01-01T00:00:00Z" }
                    }
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = Client::new(&server.uri());
        let cell: OnceCell<FirstPage> = OnceCell::new();

        assert!(load_first_page(&cell, &client).await.is_err());
        let (items, next) = load_first_page(&cell, &client).await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(next, "p2");
        // Third call reuses the cached Ok result without another HTTP request.
        let (items2, next2) = load_first_page(&cell, &client).await.unwrap();
        assert_eq!(items2.len(), 1);
        assert_eq!(next2, "p2");
    }

    #[tokio::test]
    async fn run_check_with_own_posts_skips_reposts_and_runners_hit_expected_endpoints() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/xrpc/app.bsky.feed.getAuthorFeed"))
            .and(query_param("filter", "posts_with_replies"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "feed": [
                    {
                        "post": {
                            "uri": "at://did:me/app.bsky.feed.post/mine",
                            "cid": "c1",
                            "author": { "did": "did:me", "handle": "me.test" },
                            "record": { "text": "mine", "createdAt": "2026-01-01T00:00:00Z" }
                        }
                    },
                    {
                        "post": {
                            "uri": "at://did:other/app.bsky.feed.post/rp",
                            "cid": "crp",
                            "author": { "did": "did:other", "handle": "other.test" },
                            "record": { "text": "repost", "createdAt": "2026-01-01T00:00:00Z" }
                        },
                        "reason": {
                            "$type": "app.bsky.feed.defs#reasonRepost",
                            "by": { "did": "did:me", "handle": "me.test" },
                            "indexedAt": "2026-01-01T00:01:00Z"
                        }
                    }
                ]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/xrpc/com.atproto.repo.createRecord"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "uri": "at://did:me/app.bsky.feed.post/created"
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/xrpc/com.atproto.repo.deleteRecord"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;

        let mut c = Client::new(&server.uri());
        c.did = "did:me".into();
        let out = run_check_with(&c, &HashSet::new(), true).await.unwrap();
        assert_eq!(out.items.len(), 1);
        assert_eq!(out.items[0].uri, "at://did:me/app.bsky.feed.post/mine");

        let posted = run_post(&c, "hi".into(), None, None).await;
        assert!(posted.err.is_none() && posted.uri == "at://did:me/app.bsky.feed.post/created");
        let target = posted_item(&out.items[0]);
        let reposted = run_repost(&c, target.ref_()).await;
        assert!(reposted.err.is_none() && reposted.repost);
        let liked = run_like(&c, target.clone()).await;
        assert!(liked.err.is_none() && !liked.unlike && !liked.like.is_empty());
        let mut already = target.clone();
        already.like = "at://did:me/app.bsky.feed.like/l1".into();
        let unliked = run_like(&c, already).await;
        assert!(unliked.err.is_none() && unliked.unlike && unliked.like.is_empty());
        let deleted = run_delete_post(&c, target).await;
        assert!(deleted.err.is_none());
    }

    fn posted_item(it: &FeedItem) -> FeedItem {
        it.clone()
    }
}
