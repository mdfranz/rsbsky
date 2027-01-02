//! Logic shared by the TUI and the subcommands: which repost authors still need a decision.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;

use chrono::{DateTime, Duration, Utc};

use crate::bsky::{Client, Error, FeedItem, Post, Profile};
use crate::store::audit::{AuditFilter, AuditPage, AuditReadError};
use crate::store::state::StateError;
use crate::store::{self, Audit, Entry, State};

/// One page of a bounded read, and where the next one starts ("" when there is no more).
#[derive(Debug, Clone)]
pub struct Page<T> {
    pub items: T,
    pub next: String,
}

/// Rejects a `next` cursor equal to the one just requested, which would page forever.
pub fn next_cursor(requested: &str, next: String) -> Result<String, Error> {
    if !next.is_empty() && next == requested {
        return Err(Error::RepeatedCursor);
    }
    Ok(next)
}

/// Replaces each summary in `list` with its detailed profile where the server returns one,
/// keeping the order.
pub async fn enrich(client: &Client, list: Vec<Profile>) -> Result<Vec<Profile>, Error> {
    let dids: Vec<String> = list.iter().map(|p| p.did.clone()).collect();
    let mut detailed: HashMap<String, Profile> = client
        .get_profiles(&dids)
        .await?
        .into_iter()
        .map(|p| (p.did.clone(), p))
        .collect();
    Ok(list
        .into_iter()
        .map(|p| detailed.remove(&p.did).unwrap_or(p))
        .collect())
}

/// One page of followers, filtered like [`App::followers`] and then enriched. `limit` is
/// the number examined, so a page can be empty and still have a next cursor.
pub async fn followers_page(
    client: &Client,
    entries: &BTreeMap<String, Entry>,
    cursor: &str,
    limit: usize,
    all: bool,
    backlog: bool,
) -> Result<Page<Vec<Profile>>, Error> {
    let (mut list, next) = client.get_followers_page(cursor, limit).await?;
    let next = next_cursor(cursor, next)?;
    if !all {
        list.retain(|p| is_new_entry(&client.did, entries, p, backlog));
    }
    Ok(Page {
        items: enrich(client, list).await?,
        next,
    })
}

/// Repost candidates from up to `pages` timeline pages starting at `cursor`, in first-seen
/// order.
pub async fn repost_candidates_page(
    client: &Client,
    entries: &BTreeMap<String, Entry>,
    cursor: &str,
    pages: usize,
    backlog: bool,
) -> Result<Page<(Vec<Profile>, HashMap<String, RepostCtx>)>, Error> {
    let mut list = Vec::new();
    let mut rc = HashMap::new();
    let mut seen = HashSet::from([cursor.to_string()]);
    let mut cursor = cursor.to_string();
    for _ in 0..pages.max(1) {
        let (items, next) = client.get_timeline(&cursor, 100).await?;
        merge_repost_candidates_with(&client.did, entries, &mut list, &mut rc, &items, backlog);
        if !next.is_empty() && !seen.insert(next.clone()) {
            return Err(Error::RepeatedCursor);
        }
        cursor = next;
        if cursor.is_empty() || items.is_empty() {
            break;
        }
    }
    Ok(Page {
        items: (list, rc),
        next: cursor,
    })
}

/// A fresh read of `state.json`, off the async worker threads. No lock is held afterwards.
pub async fn state_snapshot(path: PathBuf) -> Result<State, StateError> {
    tokio::task::spawn_blocking(move || State::load(path))
        .await
        .unwrap_or_else(|e| Err(StateError::Io(std::io::Error::other(e))))
}

/// [`store::audit::read_audit_page`], off the async worker threads.
pub async fn audit_page(
    path: PathBuf,
    cursor: Option<String>,
    limit: usize,
    filter: AuditFilter,
) -> Result<AuditPage, AuditReadError> {
    tokio::task::spawn_blocking(move || {
        store::audit::read_audit_page(&path, cursor.as_deref(), limit, &filter)
    })
    .await
    .unwrap_or(Err(AuditReadError::Unreadable))
}

/// Parses a `--since` cutoff as either an RFC 3339 timestamp, a relative day suffix (`7d`,
/// `1.5d`), or a `humantime` duration (`24h`, `30m`).
pub fn parse_since_cutoff(s: &str, now: DateTime<Utc>) -> Result<DateTime<Utc>, String> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Ok(dt.with_timezone(&Utc));
    }
    let bad = || format!("bad --since {s:?} (try 24h, 7d, or an RFC 3339 timestamp)");
    let age = if let Some(days) = s.strip_suffix('d') {
        let n: f64 = days.parse().map_err(|_| bad())?;
        if !n.is_finite() || n < 0.0 {
            return Err(bad());
        }
        Duration::try_milliseconds((n * 24.0 * 3_600_000.0) as i64)
    } else {
        humantime::parse_duration(s)
            .ok()
            .and_then(|d| Duration::from_std(d).ok())
    };
    age.and_then(|d| now.checked_sub_signed(d)).ok_or_else(bad)
}

/// A logged-in client with the local decisions it works against.
pub struct App {
    pub client: Client,
    pub state: State,
    pub audit: Audit,
}

/// How a candidate reached your timeline.
#[derive(Debug, Clone)]
pub struct RepostCtx {
    pub post: Post,
    /// The reposted post, for liking or replying to it.
    pub item: FeedItem,
    /// Handles of people you follow who reposted them, in first-seen order.
    pub by: Vec<String>,
}

impl App {
    /// Followers (newest first) you don't follow back and have no recorded decision for;
    /// plus skipped ones when `backlog`, or every follower when `all`. `since > 0` limits it
    /// to the newest N followers.
    pub async fn followers(
        &self,
        since: i64,
        all: bool,
        backlog: bool,
    ) -> Result<Vec<Profile>, Error> {
        let fs = self.client.get_followers(since).await?;
        if all {
            return Ok(fs);
        }
        Ok(fs.into_iter().filter(|f| self.is_new(f, backlog)).collect())
    }

    /// Whether `p` is someone you don't follow, haven't blocked, and have no recorded
    /// decision for (skipped ones count when `backlog` is true).
    pub fn is_new(&self, p: &Profile, backlog: bool) -> bool {
        is_new_entry(&self.client.did, &self.state.entries, p, backlog)
    }

    /// Adds the authors of reposts in `items` that are new to you to `list` (each once,
    /// appended at the end so an account being reviewed does not move) and records in `rc`
    /// who reposted them, in first-seen order.
    pub fn merge_repost_candidates(
        &self,
        list: &mut Vec<Profile>,
        rc: &mut HashMap<String, RepostCtx>,
        items: &[FeedItem],
        backlog: bool,
    ) {
        merge_repost_candidates_with(
            &self.client.did,
            &self.state.entries,
            list,
            rc,
            items,
            backlog,
        );
    }

    /// The original authors of reposts in your timeline that are new to you, in order of
    /// first appearance (newest first), each once.
    pub async fn feed_candidates(
        &self,
        pages: usize,
        backlog: bool,
    ) -> Result<(Vec<Profile>, HashMap<String, RepostCtx>), Error> {
        feed_candidates_inner(&self.client, &self.state.entries, pages, backlog, None).await
    }

    /// Like [`App::feed_candidates`], reusing an already-fetched first timeline page (and
    /// its next cursor) instead of requesting page 1 again.
    pub async fn feed_candidates_from(
        &self,
        first: Vec<FeedItem>,
        next: String,
        pages: usize,
        backlog: bool,
    ) -> Result<(Vec<Profile>, HashMap<String, RepostCtx>), Error> {
        feed_candidates_from_client(
            &self.client,
            &self.state.entries,
            first,
            next,
            pages,
            backlog,
        )
        .await
    }
}

/// Whether `p` is someone you don't follow, haven't blocked, and have no recorded decision
/// for (skipped ones count when `backlog` is true).
pub fn is_new_entry(
    me_did: &str,
    entries: &BTreeMap<String, Entry>,
    p: &Profile,
    backlog: bool,
) -> bool {
    if !p.viewer.following.is_empty() || !p.viewer.blocking.is_empty() || p.did == me_did {
        return false;
    }
    match entries.get(&p.did) {
        None => true,
        Some(e) => backlog && e.decision == store::SKIPPED,
    }
}

/// Adds the authors of reposts in `items` that are new to you to `list` (each once,
/// appended at the end so an account being reviewed does not move) and records in `rc`
/// who reposted them, in first-seen order.
pub fn merge_repost_candidates_with(
    me_did: &str,
    entries: &BTreeMap<String, Entry>,
    list: &mut Vec<Profile>,
    rc: &mut HashMap<String, RepostCtx>,
    items: &[FeedItem],
    backlog: bool,
) {
    for it in items {
        if it.by.is_empty() || !is_new_entry(me_did, entries, &it.author, backlog) {
            continue;
        }
        let cur = rc.entry(it.author.did.clone()).or_insert_with(|| {
            list.push(it.author.clone());
            let mut post = it.post.clone();
            post.repost = false; // shown as the original post, under "Reposted by"
            let mut item = it.clone();
            item.by.clear();
            item.post.repost = false;
            RepostCtx {
                post,
                item,
                by: Vec::new(),
            }
        });
        if !cur.by.contains(&it.by) {
            cur.by.push(it.by.clone());
        }
    }
}

/// Like [`App::feed_candidates_from`], operating directly on a client and a snapshot of
/// saved entries so async TUI tasks do not need to borrow `App`.
pub async fn feed_candidates_from_client(
    client: &Client,
    entries: &BTreeMap<String, Entry>,
    first: Vec<FeedItem>,
    next: String,
    pages: usize,
    backlog: bool,
) -> Result<(Vec<Profile>, HashMap<String, RepostCtx>), Error> {
    feed_candidates_inner(client, entries, pages, backlog, Some((first, next))).await
}

async fn feed_candidates_inner(
    client: &Client,
    entries: &BTreeMap<String, Entry>,
    pages: usize,
    backlog: bool,
    mut first: Option<(Vec<FeedItem>, String)>,
) -> Result<(Vec<Profile>, HashMap<String, RepostCtx>), Error> {
    let mut list = Vec::new();
    let mut rc: HashMap<String, RepostCtx> = HashMap::new();
    let mut cursor = String::new();
    for _ in 0..pages.max(1) {
        let (items, next) = match first.take() {
            Some(page) => page,
            None => client.get_timeline(&cursor, 100).await?,
        };
        merge_repost_candidates_with(&client.did, entries, &mut list, &mut rc, &items, backlog);
        if next.is_empty() || items.is_empty() {
            break;
        }
        cursor = next;
    }
    Ok((list, rc))
}

/// Whether a decision leaves a record on your account (so that changing it later means
/// deleting that record).
pub fn is_remote(decision: &str) -> bool {
    decision == store::BLOCKED || decision == store::FOLLOWED
}

/// Performs the remote side of a block or follow decision; returns the new record's URI.
pub async fn create_for(c: &Client, decision: &str, did: &str) -> Result<String, Error> {
    if decision == store::FOLLOWED {
        c.follow(did).await
    } else {
        c.block(did).await
    }
}

/// Undoes the remote side of a block or follow decision.
pub async fn delete_for(c: &Client, decision: &str, uri: &str) -> Result<(), Error> {
    if decision == store::FOLLOWED {
        c.unfollow(uri).await
    } else {
        c.unblock(uri).await
    }
}

/// The record behind `decision`, as the server reports it for `p`.
pub fn viewer_uri<'a>(p: &'a Profile, decision: &str) -> &'a str {
    if decision == store::FOLLOWED {
        &p.viewer.following
    } else {
        &p.viewer.blocking
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Entry;

    fn app() -> App {
        let mut client = Client::new("http://unused");
        client.did = "did:me".into();
        let mut state = State::new("/nonexistent/state.json");
        for (did, d) in [("did:kept", "kept"), ("did:skip", "skipped")] {
            state.entries.insert(
                did.into(),
                Entry {
                    decision: d.into(),
                    ..Default::default()
                },
            );
        }
        App {
            client,
            state,
            audit: Audit::new("/nonexistent/audit.jsonl"),
        }
    }

    fn p(did: &str) -> Profile {
        Profile {
            did: did.into(),
            ..Default::default()
        }
    }

    #[test]
    fn is_new_rules() {
        let a = app();
        assert!(a.is_new(&p("did:fresh"), false));
        assert!(!a.is_new(&p("did:me"), false));
        assert!(!a.is_new(&p("did:kept"), true));
        assert!(!a.is_new(&p("did:skip"), false));
        assert!(a.is_new(&p("did:skip"), true));
        let mut f = p("did:f");
        f.viewer.following = "at://x".into();
        assert!(!a.is_new(&f, false));
        let mut b = p("did:b");
        b.viewer.blocking = "at://x".into();
        assert!(!a.is_new(&b, true));
    }

    fn repost_item(author_did: &str, author_handle: &str, by: &str, text: &str) -> FeedItem {
        FeedItem {
            uri: format!("at://{author_did}/app.bsky.feed.post/1"),
            by: by.into(),
            author: Profile {
                did: author_did.into(),
                handle: author_handle.into(),
                ..Default::default()
            },
            post: Post {
                text: text.into(),
                repost: true,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn merge_repost_candidates_appends_new_authors_preserves_order_and_dedupes_reposters() {
        let a = app();
        let mut followed = p("did:followed");
        followed.viewer.following = "at://x".into();
        let mut blocked = p("did:blocked");
        blocked.viewer.blocking = "at://x".into();

        let batch1 = vec![
            repost_item("did:a", "a.test", "", "not a repost"),
            repost_item("did:me", "me.test", "r1.test", "self"),
            FeedItem {
                author: followed,
                by: "r1.test".into(),
                ..Default::default()
            },
            FeedItem {
                author: blocked,
                by: "r1.test".into(),
                ..Default::default()
            },
            repost_item("did:kept", "kept.test", "r1.test", "kept"),
            repost_item("did:skip", "skip.test", "r1.test", "skipped"),
            repost_item("did:a", "a.test", "r1.test", "first post by A"),
            repost_item("did:a", "a.test", "r1.test", "duplicate reposter"),
            repost_item("did:a", "a.test", "r2.test", "second post by A"),
        ];

        let mut list = Vec::new();
        let mut rc = HashMap::new();
        a.merge_repost_candidates(&mut list, &mut rc, &batch1, false);
        assert_eq!(
            list.iter().map(|p| p.did.as_str()).collect::<Vec<_>>(),
            ["did:a"]
        );
        assert_eq!(rc["did:a"].by, vec!["r1.test", "r2.test"]);
        assert_eq!(rc["did:a"].post.text, "first post by A");
        assert!(!rc["did:a"].post.repost);
        assert_eq!(rc["did:a"].item.by, "");
        assert!(!rc["did:a"].item.post.repost);

        // Second batch appends new authors at the end without moving existing indices,
        // accumulates distinct reposters, and includes skipped authors when backlog=true.
        let batch2 = vec![
            repost_item("did:b", "b.test", "r2.test", "post by B"),
            repost_item("did:a", "a.test", "r3.test", "third post by A"),
            repost_item("did:a", "a.test", "r2.test", "repeat r2"),
            repost_item("did:skip", "skip.test", "r1.test", "skipped"),
        ];
        a.merge_repost_candidates(&mut list, &mut rc, &batch2, true);
        assert_eq!(
            list.iter().map(|p| p.did.as_str()).collect::<Vec<_>>(),
            ["did:a", "did:b", "did:skip"]
        );
        assert_eq!(rc["did:a"].by, vec!["r1.test", "r2.test", "r3.test"]);
        assert_eq!(rc["did:a"].post.text, "first post by A");
        assert_eq!(rc["did:b"].by, vec!["r2.test"]);
        assert_eq!(rc["did:skip"].by, vec!["r1.test"]);
    }

    fn feed_entry_json(did: &str, handle: &str, by: &str, text: &str) -> serde_json::Value {
        serde_json::json!({
            "post": {
                "uri": format!("at://{did}/app.bsky.feed.post/1"),
                "cid": "c1",
                "author": { "did": did, "handle": handle },
                "record": { "text": text, "createdAt": "2026-01-01T00:00:00Z" }
            },
            "reason": {
                "$type": "app.bsky.feed.defs#reasonRepost",
                "by": { "did": format!("did:{by}"), "handle": by },
                "indexedAt": "2026-01-01T00:01:00Z"
            }
        })
    }

    #[tokio::test]
    async fn feed_candidates_from_reuses_page_one_and_fetches_remaining_pages() {
        use wiremock::matchers::{method, path, query_param, query_param_is_missing};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/xrpc/app.bsky.feed.getTimeline"))
            .and(query_param("limit", "100"))
            .and(query_param("cursor", "p2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "cursor": "p3",
                "feed": [
                    feed_entry_json("did:a", "a.test", "r2.test", "later A"),
                    feed_entry_json("did:b", "b.test", "r3.test", "post B"),
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/xrpc/app.bsky.feed.getTimeline"))
            .and(query_param_is_missing("cursor"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;

        let mut a = app();
        a.client = Client::new(&server.uri());
        a.client.did = "did:me".into();

        let first = vec![repost_item("did:a", "a.test", "r1.test", "first A")];
        let (list, rc) = a
            .feed_candidates_from(first.clone(), "p2".into(), 2, false)
            .await
            .unwrap();
        assert_eq!(
            list.iter().map(|p| p.did.as_str()).collect::<Vec<_>>(),
            ["did:a", "did:b"]
        );
        assert_eq!(rc["did:a"].by, vec!["r1.test", "r2.test"]);
        assert_eq!(rc["did:b"].by, vec!["r3.test"]);

        // pages = 0 or 1, empty cursor, or empty first page never fetch page 2.
        for (items, next, pages) in [
            (first.clone(), "p2", 0),
            (first.clone(), "p2", 1),
            (first.clone(), "", 3),
            (Vec::new(), "p2", 3),
        ] {
            let (got, _) = a
                .feed_candidates_from(items, next.into(), pages, false)
                .await
                .unwrap();
            let expected = if next == "p2" && pages == 3 { 0 } else { 1 };
            assert_eq!(got.len(), expected);
        }
    }

    #[tokio::test]
    async fn feed_candidates_fetches_from_page_one_and_stops_on_empty_or_no_cursor() {
        use wiremock::matchers::{method, path, query_param, query_param_is_missing};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/xrpc/app.bsky.feed.getTimeline"))
            .and(query_param("limit", "100"))
            .and(query_param_is_missing("cursor"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "feed": [feed_entry_json("did:a", "a.test", "r1.test", "first A")]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let mut a = app();
        a.client = Client::new(&server.uri());
        a.client.did = "did:me".into();
        let (list, rc) = a.feed_candidates(3, false).await.unwrap();
        assert_eq!(
            list.iter().map(|p| p.did.as_str()).collect::<Vec<_>>(),
            ["did:a"]
        );
        assert_eq!(rc["did:a"].by, vec!["r1.test"]);

        // Empty page with a cursor stops immediately without fetching page 2.
        let server2 = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/xrpc/app.bsky.feed.getTimeline"))
            .and(query_param("limit", "100"))
            .and(query_param_is_missing("cursor"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "cursor": "p2",
                "feed": []
            })))
            .expect(1)
            .mount(&server2)
            .await;
        a.client = Client::new(&server2.uri());
        a.client.did = "did:me".into();
        let (list, rc) = a.feed_candidates(3, false).await.unwrap();
        assert!(list.is_empty() && rc.is_empty());
    }
}
