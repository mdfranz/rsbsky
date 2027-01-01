//! Terminal UI: themes, the Following/Reposts feed view, follower review and runtime.

pub mod actions;
pub mod compose;
pub mod detail;
pub mod feed;
pub mod links;
pub mod picker;
pub mod render;
pub mod runtime;
pub mod theme;

use std::time::Duration;

use crate::app::App;
use feed::FeedApp;
use runtime::CandidateLoader;

/// Options for the feed UI.
pub struct FeedOptions {
    pub theme: &'static str,
    /// Background check interval; zero turns checking off.
    pub refresh: Duration,
    pub fancy: bool,
    pub motion: bool,
    /// Timeline pages (100 posts each) to scan for repost authors.
    pub pages: usize,
    /// Include authors you skipped earlier.
    pub backlog: bool,
    /// Optional fallback browser command from `config.json`.
    pub browser: Option<String>,
}

/// Options for the follower review UI.
pub struct ReviewOptions {
    pub theme: &'static str,
    /// Include followers you skipped earlier.
    pub backlog: bool,
    pub motion: bool,
    /// Optional fallback browser command from `config.json`.
    pub browser: Option<String>,
}

/// Options for the own-posts UI.
pub struct PostsOptions {
    pub theme: &'static str,
    /// Background check interval; zero turns checking off.
    pub refresh: Duration,
    pub fancy: bool,
    pub motion: bool,
    /// Optional fallback browser command from `config.json`.
    pub browser: Option<String>,
}

/// Shows your Following timeline and Reposts tab until the user quits.
pub async fn run_feed(app: App, opts: FeedOptions) -> std::io::Result<()> {
    let entries = app.state.entries.clone();
    let mut feed = FeedApp::new_feed(
        theme::active(opts.theme),
        opts.refresh,
        opts.fancy,
        opts.backlog,
        &app.client.did,
        &app.client.handle,
        app.state,
    );
    feed.motion = opts.motion;
    let loader = CandidateLoader::Feed {
        pages: opts.pages,
        backlog: opts.backlog,
        entries,
    };
    use tracing::Instrument;
    let span = tracing::info_span!(
        "feed session",
        logfire.msg = "feed session",
        refresh_secs = opts.refresh.as_secs()
    );
    runtime::run(feed, app.client, app.audit, loader, opts.browser)
        .instrument(span)
        .await
}

/// Walks through new followers one at a time until the user quits.
///
/// `since` limits the fetch to the newest `N` followers (`<= 0` means all), matching
/// `review --since`, `App::followers`, and Go `bskyban::RunReview`.
pub async fn run_review(app: App, since: i64, opts: ReviewOptions) -> std::io::Result<()> {
    let entries = app.state.entries.clone();
    let mut review = FeedApp::new_review(
        theme::active(opts.theme),
        opts.backlog,
        &app.client.did,
        &app.client.handle,
        app.state,
    );
    review.motion = opts.motion;
    let loader = CandidateLoader::Review {
        since,
        backlog: opts.backlog,
        entries,
    };
    use tracing::Instrument;
    let span = tracing::info_span!("review session", logfire.msg = "review session");
    runtime::run(review, app.client, app.audit, loader, opts.browser)
        .instrument(span)
        .await
}

/// Shows your own posts and replies until the user quits.
pub async fn run_posts(app: App, opts: PostsOptions) -> std::io::Result<()> {
    let mut posts = FeedApp::new_posts(
        theme::active(opts.theme),
        opts.refresh,
        opts.fancy,
        &app.client.did,
        &app.client.handle,
        app.state,
    );
    posts.motion = opts.motion;
    use tracing::Instrument;
    let span = tracing::info_span!(
        "posts session",
        logfire.msg = "posts session",
        refresh_secs = opts.refresh.as_secs()
    );
    runtime::run(
        posts,
        app.client,
        app.audit,
        CandidateLoader::Posts,
        opts.browser,
    )
    .instrument(span)
    .await
}
