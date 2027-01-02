//! Session login and refresh, and the bounded page helpers, against a fake PDS.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use rsbsky::app;
use rsbsky::bsky::{Client, Credentials, Error, Session, SessionError};
use serde_json::{Value, json};
use tokio::time::Instant;
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const LOGIN: &str = "/xrpc/com.atproto.server.createSession";
const REFRESH: &str = "/xrpc/com.atproto.server.refreshSession";
const TIMELINE: &str = "/xrpc/app.bsky.feed.getTimeline";

fn ok(body: Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(body)
}

fn fail(code: &str) -> ResponseTemplate {
    ResponseTemplate::new(400).set_body_json(json!({"error": code, "message": "no"}))
}

fn tokens(n: u8) -> ResponseTemplate {
    ok(
        json!({"accessJwt": format!("access{n}"), "refreshJwt": format!("refresh{n}"),
              "did": "did:me", "handle": "me.test"}),
    )
}

async fn on(server: &MockServer, verb: &str, route: &str, answer: ResponseTemplate, times: u64) {
    Mock::given(method(verb))
        .and(path(route))
        .respond_with(answer)
        .expect(times)
        .mount(server)
        .await;
}

async fn timeline(server: &MockServer, token: &str, answer: ResponseTemplate, times: u64) {
    Mock::given(path(TIMELINE))
        .and(header("authorization", format!("Bearer {token}")))
        .respond_with(answer)
        .expect(times)
        .mount(server)
        .await;
}

fn session(server: &MockServer) -> Session {
    Session::new(server.uri(), || {
        Some(Credentials {
            identifier: "me.test".into(),
            password: "pw".into(),
        })
    })
}

fn soon() -> Instant {
    Instant::now() + Duration::from_secs(10)
}

async fn read(s: &Session, deadline: Instant) -> Result<(), SessionError> {
    s.read(deadline, |c| async move { c.get_timeline("", 1).await })
        .await
        .map(|_| ())
}

#[tokio::test]
async fn logs_in_lazily_once_for_parallel_calls() {
    let server = MockServer::start().await;
    on(
        &server,
        "POST",
        LOGIN,
        tokens(1).set_delay(Duration::from_millis(100)),
        1,
    )
    .await;
    timeline(&server, "access1", ok(json!({"feed": []})), 3).await;
    let s = session(&server);
    assert!(server.received_requests().await.unwrap().is_empty());
    let (a, b, c) = tokio::join!(read(&s, soon()), read(&s, soon()), read(&s, soon()));
    a.and(b).and(c).unwrap();
}

#[tokio::test]
async fn parallel_expiries_share_one_refresh() {
    let server = MockServer::start().await;
    on(&server, "POST", LOGIN, tokens(1), 1).await;
    Mock::given(path(REFRESH))
        .and(header("authorization", "Bearer refresh1"))
        .respond_with(tokens(2).set_delay(Duration::from_millis(100)))
        .expect(1)
        .mount(&server)
        .await;
    timeline(&server, "access1", fail("ExpiredToken"), 3).await;
    timeline(&server, "access2", ok(json!({"feed": []})), 3).await;
    let s = session(&server);
    let (a, b, c) = tokio::join!(read(&s, soon()), read(&s, soon()), read(&s, soon()));
    a.and(b).and(c).unwrap();
}

#[tokio::test]
async fn a_late_expiry_for_a_replaced_token_does_not_refresh_again() {
    let server = MockServer::start().await;
    on(&server, "POST", LOGIN, tokens(1), 1).await;
    on(&server, "POST", REFRESH, tokens(2), 1).await;
    // The slow read's expiry arrives well after the fast read has refreshed.
    for (limit, delay) in [("1", 0), ("2", 300)] {
        Mock::given(path(TIMELINE))
            .and(query_param("limit", limit))
            .and(header("authorization", "Bearer access1"))
            .respond_with(fail("ExpiredToken").set_delay(Duration::from_millis(delay)))
            .expect(1)
            .mount(&server)
            .await;
    }
    timeline(&server, "access2", ok(json!({"feed": []})), 2).await;
    let s = session(&server);
    let slow = s.read(soon(), |c| async move { c.get_timeline("", 2).await });
    let (a, b) = tokio::join!(read(&s, soon()), slow);
    a.unwrap();
    b.unwrap();
}

#[tokio::test]
async fn a_read_is_retried_only_once() {
    let server = MockServer::start().await;
    on(&server, "POST", LOGIN, tokens(1), 1).await;
    on(&server, "POST", REFRESH, tokens(2), 1).await;
    on(&server, "GET", TIMELINE, fail("ExpiredToken"), 2).await;
    let err = read(&session(&server), soon()).await.unwrap_err();
    assert!(matches!(err, SessionError::Request(_)), "{err:?}");
}

#[tokio::test]
async fn a_rejected_refresh_is_a_stable_error_and_the_next_call_logs_in_again() {
    let server = MockServer::start().await;
    on(&server, "POST", LOGIN, tokens(1), 2).await;
    on(&server, "POST", REFRESH, fail("ExpiredToken"), 1).await;
    on(&server, "GET", TIMELINE, fail("ExpiredToken"), 1).await;
    let s = session(&server);
    let err = read(&s, soon()).await.unwrap_err();
    assert_eq!(err.to_string(), "session refresh failed (ExpiredToken)");

    server.reset().await;
    on(&server, "POST", LOGIN, tokens(3), 1).await;
    timeline(&server, "access3", ok(json!({"feed": []})), 1).await;
    read(&s, soon()).await.unwrap();
}

#[tokio::test]
async fn login_failures_hide_server_text_and_can_be_retried() {
    let server = MockServer::start().await;
    on(&server, "POST", LOGIN, fail("SneakyUserContent"), 2).await;
    let s = session(&server);
    for _ in 0..2 {
        let err = read(&s, soon()).await.unwrap_err();
        assert_eq!(err.to_string(), "login failed (other)");
    }
    let none = Session::new(server.uri(), || None);
    assert!(matches!(
        read(&none, soon()).await,
        Err(SessionError::Credentials)
    ));
}

#[tokio::test]
async fn a_caller_that_times_out_does_not_cancel_the_login() {
    let server = MockServer::start().await;
    on(
        &server,
        "POST",
        LOGIN,
        tokens(1).set_delay(Duration::from_millis(300)),
        1,
    )
    .await;
    timeline(&server, "access1", ok(json!({"feed": []})), 1).await;
    let s = Arc::new(session(&server));
    let short = Instant::now() + Duration::from_millis(50);
    assert!(matches!(read(&s, short).await, Err(SessionError::Deadline)));
    read(&s, soon()).await.unwrap();
}

async fn client(server: &MockServer) -> Client {
    on(server, "POST", LOGIN, tokens(1), 1).await;
    let mut c = Client::new(&server.uri());
    c.login("me.test", "pw").await.unwrap();
    c
}

#[tokio::test]
async fn follower_page_filters_enriches_and_rejects_a_repeated_cursor() {
    let server = MockServer::start().await;
    let c = client(&server).await;
    Mock::given(path("/xrpc/app.bsky.graph.getFollowers"))
        .and(query_param("limit", "2"))
        .respond_with(ok(json!({"cursor": "next", "followers": [
            {"did": "did:a", "handle": "a.test"},
            {"did": "did:b", "handle": "b.test", "viewer": {"following": "at://x"}}]})))
        .mount(&server)
        .await;
    Mock::given(path("/xrpc/app.bsky.actor.getProfiles"))
        .respond_with(ok(json!({"profiles": [{"did": "did:a", "postsCount": 7}]})))
        .expect(1)
        .mount(&server)
        .await;
    let none = BTreeMap::new();
    let page = app::followers_page(&c, &none, "", 2, false, false)
        .await
        .unwrap();
    assert_eq!(page.next, "next");
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].posts_count, 7);
    let err = app::followers_page(&c, &none, "next", 2, false, false)
        .await
        .unwrap_err();
    assert!(matches!(err, Error::RepeatedCursor), "{err:?}");
}

#[tokio::test]
async fn repost_pages_stop_on_a_cursor_cycle_and_continue_past_empty_pages() {
    let server = MockServer::start().await;
    let c = client(&server).await;
    let post =
        json!({"post": {"uri": "at://did:x/app.bsky.feed.post/1", "author": {"did": "did:x"}}});
    for (from, to) in [("a", "b"), ("b", "a")] {
        Mock::given(path(TIMELINE))
            .and(query_param("cursor", from))
            .respond_with(ok(json!({"cursor": to, "feed": [post]})))
            .mount(&server)
            .await;
    }
    Mock::given(path(TIMELINE))
        .and(query_param("cursor", "empty"))
        .respond_with(ok(json!({"cursor": "more", "feed": []})))
        .mount(&server)
        .await;
    let none = BTreeMap::new();
    let err = app::repost_candidates_page(&c, &none, "a", 5, false)
        .await
        .unwrap_err();
    assert!(matches!(err, Error::RepeatedCursor), "{err:?}");
    let page = app::repost_candidates_page(&c, &none, "empty", 5, false)
        .await
        .unwrap();
    assert_eq!((page.next.as_str(), page.items.0.len()), ("more", 0));
}

#[test]
fn since_cutoffs_are_checked() {
    let now = chrono::Utc::now();
    assert!(app::parse_since_cutoff("1h", now).is_ok());
    for bad in [
        "99999999999999d",
        "1e300d",
        "-1d",
        "NaNd",
        "584000000000y",
        "soon",
    ] {
        assert!(app::parse_since_cutoff(bad, now).is_err(), "{bad}");
    }
}

#[tokio::test]
async fn an_invalid_token_on_the_retry_makes_the_next_call_log_in() {
    let server = MockServer::start().await;
    on(&server, "POST", LOGIN, tokens(1), 1).await;
    on(&server, "POST", REFRESH, tokens(2), 1).await;
    timeline(&server, "access1", fail("ExpiredToken"), 1).await;
    timeline(&server, "access2", fail("InvalidToken"), 1).await;
    let s = session(&server);
    let err = read(&s, soon()).await.unwrap_err();
    assert!(matches!(err, SessionError::Request(_)), "{err:?}");

    server.reset().await;
    on(&server, "POST", LOGIN, tokens(3), 1).await;
    timeline(&server, "access3", ok(json!({"feed": []})), 1).await;
    read(&s, soon()).await.unwrap();
}
