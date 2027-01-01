//! Client behaviour against a scripted fake PDS (wiremock).

use rsbsky::bsky::Client;
use serde_json::json;
use wiremock::matchers::{header, method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn login_mock(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/xrpc/com.atproto.server.createSession"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"accessJwt":"JWT","did":"did:me","handle":"me.test"})),
        )
        .mount(server)
        .await;
}

async fn logged_in(server: &MockServer) -> Client {
    login_mock(server).await;
    let mut c = Client::new(&server.uri());
    c.login("me.test", "pw").await.unwrap();
    c
}

fn repost(by: &str, rkey: &str) -> serde_json::Value {
    json!({"post":{"uri":format!("at://did:x/app.bsky.feed.post/{rkey}"),"cid":"c",
        "author":{"did":"did:x","handle":"x.test"},"record":{"text":"t","createdAt":"2024-01-01T00:00:00Z"}},
        "reason":{"$type":"app.bsky.feed.defs#reasonRepost","by":{"did":"did:by","handle":by},"indexedAt":"2024-01-02T00:00:00Z"}})
}

#[tokio::test]
async fn login_posts_credentials_and_stores_identity() {
    let server = MockServer::start().await;
    let c = logged_in(&server).await;
    assert_eq!((c.did.as_str(), c.handle.as_str()), ("did:me", "me.test"));
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1);
    let body: serde_json::Value = serde_json::from_slice(&reqs[0].body).unwrap();
    assert_eq!(body, json!({"identifier":"me.test","password":"pw"}));
}

#[tokio::test]
async fn login_error_uses_nsid_message_error_format() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(401).set_body_json(
            json!({"error":"AuthenticationRequired","message":"Invalid \u{1b}[31midentifier"}),
        ))
        .mount(&server)
        .await;
    let err = Client::new(&server.uri())
        .login("a", "b")
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "com.atproto.server.createSession: Invalid identifier (AuthenticationRequired)"
    );
}

#[tokio::test]
async fn non_200_without_error_body_reports_status() {
    let server = MockServer::start().await;
    let c = logged_in(&server).await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(503).set_body_string("<html/>"))
        .mount(&server)
        .await;
    let err = c.get_profile("x").await.unwrap_err();
    assert_eq!(err.to_string(), "app.bsky.actor.getProfile: HTTP 503");
}

#[tokio::test]
async fn timeline_sends_bearer_limit_and_cursor() {
    let server = MockServer::start().await;
    let c = logged_in(&server).await;
    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.feed.getTimeline"))
        .and(header("authorization", "Bearer JWT"))
        .and(query_param("limit", "50"))
        .and(query_param("cursor", "abc"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"feed":[repost("r.test","1")],"cursor":"next"})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let (items, next) = c.get_timeline("abc", 50).await.unwrap();
    assert_eq!(next, "next");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].by, "r.test");
    assert_eq!(items[0].reposted_at, "2024-01-02T00:00:00Z");
    assert!(
        !items[0].post.repost,
        "reposts are reported as the original post plus `by`"
    );
    assert_eq!(items[0].key(), "at://did:x/app.bsky.feed.post/1|r.test");
}

#[tokio::test]
async fn repost_scan_pages_stop_at_cursor_end_and_make_no_writes() {
    let server = MockServer::start().await;
    let c = logged_in(&server).await;
    Mock::given(method("GET"))
        .and(query_param("limit", "100"))
        .and(query_param_is_missing("cursor"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"feed":[repost("a","1")],"cursor":"c2"})),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(query_param("cursor", "c2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"feed":[repost("b","2")]})))
        .mount(&server)
        .await;
    // pages = 0 still reads one page; pages = 5 stops when the cursor ends.
    assert_eq!(c.get_timeline_reposts(0).await.unwrap().len(), 1);
    let all = c.get_timeline_reposts(5).await.unwrap();
    assert_eq!(
        all.iter().map(|r| r.by.handle.as_str()).collect::<Vec<_>>(),
        ["a", "b"]
    );
    for r in server.received_requests().await.unwrap() {
        assert!(
            r.method.as_str() == "GET" || r.url.path().ends_with("createSession"),
            "unexpected {r:?}"
        );
    }
}

#[tokio::test]
async fn get_profiles_batches_of_25() {
    let server = MockServer::start().await;
    let c = logged_in(&server).await;
    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.actor.getProfiles"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"profiles":[{"did":"did:p","handle":"p"}]})),
        )
        .mount(&server)
        .await;
    let actors: Vec<String> = (0..60).map(|i| format!("did:{i}")).collect();
    let got = c.get_profiles(&actors).await.unwrap();
    assert_eq!(got.len(), 3);
    let sizes: Vec<usize> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path().ends_with("getProfiles"))
        .map(|r| r.url.query_pairs().filter(|(k, _)| k == "actors").count())
        .collect();
    assert_eq!(sizes, [25, 25, 10]);
}

#[tokio::test]
async fn profile_text_is_sanitized_and_viewer_parsed() {
    let server = MockServer::start().await;
    let c = logged_in(&server).await;
    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.actor.getProfile"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "did":"did:p","handle":"p.test\u{1b}[1m","displayName":"Name\u{7}","description":null,
            "postsCount":7,"viewer":{"following":"at://f","blocking":null}})))
        .mount(&server)
        .await;
    let p = c.get_profile("p.test").await.unwrap();
    assert_eq!(
        (
            p.handle.as_str(),
            p.display_name.as_str(),
            p.description.as_str()
        ),
        ("p.test", "Name", "")
    );
    assert_eq!(p.posts_count, 7);
    assert_eq!(
        (p.viewer.following.as_str(), p.viewer.blocking.as_str()),
        ("at://f", "")
    );
}

// ---------------------------------------------------------------- background check (Phase 2)

use rsbsky::tui::runtime::run_check;
use std::collections::HashSet;

fn original(rkey: &str) -> serde_json::Value {
    json!({"post":{"uri":format!("at://did:x/app.bsky.feed.post/{rkey}"),"cid":"c",
        "author":{"did":"did:x","handle":"x.test"},"record":{"text":"t","createdAt":"2024-01-01T00:00:00Z"}}})
}

fn key(rkey: &str, by: &str) -> String {
    format!("at://did:x/app.bsky.feed.post/{rkey}|{by}")
}

async fn timeline_page(
    server: &MockServer,
    cursor: Option<&str>,
    feed: Vec<serde_json::Value>,
    next: Option<&str>,
) {
    let mut body = json!({ "feed": feed });
    if let Some(n) = next {
        body["cursor"] = json!(n);
    }
    let m = Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.feed.getTimeline"))
        .and(query_param("limit", "50"));
    let m = match cursor {
        Some(c) => m.and(query_param("cursor", c)),
        None => m.and(query_param_is_missing("cursor")),
    };
    m.respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(server)
        .await;
}

fn timeline_requests(reqs: &[wiremock::Request]) -> Vec<Option<String>> {
    reqs.iter()
        .filter(|r| r.url.path().ends_with("getTimeline"))
        .map(|r| {
            r.url
                .query_pairs()
                .find(|(k, _)| k == "cursor")
                .map(|(_, v)| v.into_owned())
        })
        .collect()
}

#[tokio::test]
async fn check_stops_at_the_page_that_overlaps_known_posts() {
    let server = MockServer::start().await;
    let c = logged_in(&server).await;
    timeline_page(
        &server,
        None,
        vec![original("n2"), original("n1"), original("known")],
        Some("c2"),
    )
    .await;
    let known: HashSet<String> = [key("known", "")].into();
    let out = run_check(&c, &known).await.unwrap();
    let rkeys: Vec<_> = out
        .items
        .iter()
        .map(|i| i.uri.rsplit('/').next().unwrap().to_string())
        .collect();
    assert_eq!(rkeys, ["n2", "n1"], "newest first, known post excluded");
    assert!(!out.gap);
    assert_eq!(
        timeline_requests(&server.received_requests().await.unwrap()),
        [None],
        "one page was enough"
    );
}

#[tokio::test]
async fn check_reports_a_gap_after_four_pages_without_overlap() {
    let server = MockServer::start().await;
    let c = logged_in(&server).await;
    for (i, cur) in [None, Some("c2"), Some("c3"), Some("c4")]
        .into_iter()
        .enumerate()
    {
        let next = format!("c{}", i + 2);
        timeline_page(
            &server,
            cur,
            vec![original(&format!("a{i}")), original(&format!("b{i}"))],
            Some(&next),
        )
        .await;
    }
    let out = run_check(&c, &HashSet::new()).await.unwrap();
    assert!(out.gap);
    assert_eq!(out.items.len(), 8);
    assert_eq!(
        timeline_requests(&server.received_requests().await.unwrap()),
        [
            None,
            Some("c2".into()),
            Some("c3".into()),
            Some("c4".into())
        ],
        "exactly four pages, following the cursor"
    );
}

#[tokio::test]
async fn check_stops_when_the_cursor_ends_and_dedupes_across_pages() {
    let server = MockServer::start().await;
    let c = logged_in(&server).await;
    timeline_page(
        &server,
        None,
        vec![original("a"), original("dup")],
        Some("c2"),
    )
    .await;
    timeline_page(
        &server,
        Some("c2"),
        vec![original("dup"), original("b")],
        None,
    )
    .await;
    let out = run_check(&c, &HashSet::new()).await.unwrap();
    assert!(!out.gap);
    assert_eq!(out.items.len(), 3);
}

#[tokio::test]
async fn check_identity_is_uri_plus_reposter() {
    let server = MockServer::start().await;
    let c = logged_in(&server).await;
    timeline_page(
        &server,
        None,
        vec![
            repost("r1.test", "p"),
            repost("r2.test", "p"),
            original("p"),
        ],
        None,
    )
    .await;
    let known: HashSet<String> = [key("p", "r1.test")].into();
    let out = run_check(&c, &known).await.unwrap();
    let by: Vec<_> = out.items.iter().map(|i| i.by.as_str()).collect();
    assert_eq!(
        by,
        ["r2.test", ""],
        "the same post from another reposter is a separate entry"
    );
}

#[tokio::test]
async fn check_failure_is_reported_with_the_api_error() {
    let server = MockServer::start().await;
    let c = logged_in(&server).await;
    timeline_page(&server, None, vec![original("a")], Some("c2")).await;
    Mock::given(method("GET"))
        .and(query_param("cursor", "c2"))
        .respond_with(
            ResponseTemplate::new(500)
                .set_body_json(json!({"error":"InternalServerError","message":"oops"})),
        )
        .mount(&server)
        .await;
    let err = run_check(&c, &HashSet::new()).await.unwrap_err();
    assert_eq!(err, "app.bsky.feed.getTimeline: oops (InternalServerError)");
    for r in server.received_requests().await.unwrap() {
        assert!(
            r.method.as_str() == "GET" || r.url.path().ends_with("createSession"),
            "a check never mutates"
        );
    }
}

// ---------------------------------------------------------------- detail view (Phase 3)

#[tokio::test]
async fn recent_posts_use_the_author_feed_with_replies_and_keep_repost_flags() {
    let server = MockServer::start().await;
    let c = logged_in(&server).await;
    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.feed.getAuthorFeed"))
        .and(header("authorization", "Bearer JWT"))
        .and(query_param("actor", "did:x"))
        .and(query_param("limit", "5"))
        .and(query_param("filter", "posts_with_replies"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "feed":[original("a"), repost("r.test", "b"),
                {"post":{"uri":"at://did:x/app.bsky.feed.post/c","record":{"text":"re","createdAt":"2024-01-03T00:00:00Z","reply":{"root":{"uri":"u","cid":"c"},"parent":{"uri":"u","cid":"c"}}}},
                 "reply":{"parent":{"author":{"handle":"p.test"},"record":{"text":"parent"}}}}]
        })))
        .expect(1)
        .mount(&server)
        .await;
    let posts = c.get_recent_posts("did:x", 5).await.unwrap();
    assert_eq!(posts.len(), 3);
    assert!(!posts[0].repost && !posts[0].reply);
    assert!(
        posts[1].repost,
        "the author's own reposts are marked so the panel can label them"
    );
    assert!(posts[2].reply);
    assert_eq!(
        (
            posts[2].parent_handle.as_str(),
            posts[2].parent_text.as_str()
        ),
        ("p.test", "parent")
    );
}

#[tokio::test]
async fn recent_posts_error_is_reported_like_other_api_errors() {
    let server = MockServer::start().await;
    let c = logged_in(&server).await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(400)
                .set_body_json(json!({"error":"BlockedActor","message":"Requester is blocked"})),
        )
        .mount(&server)
        .await;
    let err = c.get_recent_posts("did:x", 5).await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "app.bsky.feed.getAuthorFeed: Requester is blocked (BlockedActor)"
    );
}

#[tokio::test]
async fn post_and_post_with_send_expected_create_record_payloads() {
    use rsbsky::bsky::{POST_COLLECTION, PostOptions, PostRef, ReplyRef};

    let server = MockServer::start().await;
    let c = logged_in(&server).await;
    Mock::given(method("POST"))
        .and(path("/xrpc/com.atproto.repo.createRecord"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"uri": "at://did:me/app.bsky.feed.post/new1"})),
        )
        .mount(&server)
        .await;

    let text = "héllo https://example.com/a,";
    let uri = c.post(text, None).await.unwrap();
    assert_eq!(uri, "at://did:me/app.bsky.feed.post/new1");

    let reply = ReplyRef {
        root: PostRef {
            uri: "at://did:r/app.bsky.feed.post/1".into(),
            cid: "cid-root".into(),
        },
        parent: PostRef {
            uri: "at://did:p/app.bsky.feed.post/2".into(),
            cid: "cid-parent".into(),
        },
    };
    let quote = PostRef {
        uri: "at://did:q/app.bsky.feed.post/3".into(),
        cid: "cid-quote".into(),
    };
    c.post("answer", Some(reply.clone())).await.unwrap();
    c.post_with(
        "comment",
        PostOptions {
            reply: None,
            quote: Some(quote.clone()),
        },
    )
    .await
    .unwrap();
    c.post_with(
        "both",
        PostOptions {
            reply: Some(reply.clone()),
            quote: Some(quote.clone()),
        },
    )
    .await
    .unwrap();

    let bodies: Vec<serde_json::Value> = server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.url.path().ends_with("createRecord"))
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    assert_eq!(bodies.len(), 4);

    // 1. Plain post with UTF-8 link facet.
    assert_eq!(bodies[0]["repo"], "did:me");
    assert_eq!(bodies[0]["collection"], POST_COLLECTION);
    assert_eq!(bodies[0]["record"]["$type"], POST_COLLECTION);
    assert_eq!(bodies[0]["record"]["text"], text);
    assert!(
        chrono::DateTime::parse_from_rfc3339(bodies[0]["record"]["createdAt"].as_str().unwrap())
            .is_ok()
    );
    let facet = &bodies[0]["record"]["facets"][0];
    let s = facet["index"]["byteStart"].as_u64().unwrap() as usize;
    let e = facet["index"]["byteEnd"].as_u64().unwrap() as usize;
    assert_eq!(&text[s..e], "https://example.com/a");
    assert_eq!(facet["features"][0]["uri"], "https://example.com/a");

    // 2. Reply post omits facets and embed.
    assert!(bodies[1]["record"].get("facets").is_none());
    assert!(bodies[1]["record"].get("embed").is_none());
    assert_eq!(bodies[1]["record"]["reply"], json!(reply));

    // 3. Quote post omits reply and sets record embed.
    assert!(bodies[2]["record"].get("reply").is_none());
    assert_eq!(
        bodies[2]["record"]["embed"],
        json!({"$type": "app.bsky.embed.record", "record": quote})
    );

    // 4. Reply + quote combined.
    assert_eq!(bodies[3]["record"]["reply"], json!(reply));
    assert_eq!(
        bodies[3]["record"]["embed"],
        json!({"$type": "app.bsky.embed.record", "record": quote})
    );

    // Error propagation.
    let err_server = MockServer::start().await;
    let c = logged_in(&err_server).await;
    Mock::given(method("POST"))
        .and(path("/xrpc/com.atproto.repo.createRecord"))
        .respond_with(
            ResponseTemplate::new(400)
                .set_body_json(json!({"error": "InvalidRequest", "message": "bad record"})),
        )
        .mount(&err_server)
        .await;
    let err = c.post("hi", None).await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "com.atproto.repo.createRecord: bad record (InvalidRequest)"
    );
}

#[tokio::test]
async fn repost_like_unlike_and_delete_post_records() {
    use rsbsky::bsky::{LIKE_COLLECTION, POST_COLLECTION, PostRef, REPOST_COLLECTION};

    let server = MockServer::start().await;
    let c = logged_in(&server).await;
    Mock::given(method("POST"))
        .and(path("/xrpc/com.atproto.repo.createRecord"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"uri": "at://did:me/collection/rk1"})),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/xrpc/com.atproto.repo.deleteRecord"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&server)
        .await;

    let target = PostRef {
        uri: "at://did:x/app.bsky.feed.post/p1".into(),
        cid: "cid-p1".into(),
    };
    assert_eq!(
        c.repost(&target).await.unwrap(),
        "at://did:me/collection/rk1"
    );
    assert_eq!(c.like(&target).await.unwrap(), "at://did:me/collection/rk1");
    c.unlike("at://did:me/app.bsky.feed.like/l1").await.unwrap();
    c.delete_post("at://did:me/app.bsky.feed.post/p9")
        .await
        .unwrap();

    // Bad URIs fail before sending any HTTP request.
    assert!(
        c.unlike("not-a-uri")
            .await
            .unwrap_err()
            .to_string()
            .contains("bad record uri")
    );
    assert!(
        c.delete_post("not-a-uri")
            .await
            .unwrap_err()
            .to_string()
            .contains("bad record uri")
    );

    let writes: Vec<(String, serde_json::Value)> = server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| !r.url.path().ends_with("createSession"))
        .map(|r| {
            (
                r.url.path().rsplit('.').next().unwrap().to_string(),
                serde_json::from_slice(&r.body).unwrap(),
            )
        })
        .collect();
    assert_eq!(writes.len(), 4);

    assert_eq!(writes[0].0, "createRecord");
    assert_eq!(writes[0].1["collection"], REPOST_COLLECTION);
    assert_eq!(writes[0].1["record"]["$type"], REPOST_COLLECTION);
    assert_eq!(writes[0].1["record"]["subject"], json!(target));

    assert_eq!(writes[1].0, "createRecord");
    assert_eq!(writes[1].1["collection"], LIKE_COLLECTION);
    assert_eq!(writes[1].1["record"]["$type"], LIKE_COLLECTION);
    assert_eq!(writes[1].1["record"]["subject"], json!(target));

    assert_eq!(writes[2].0, "deleteRecord");
    assert_eq!(
        writes[2].1,
        json!({"repo": "did:me", "collection": LIKE_COLLECTION, "rkey": "l1"})
    );

    assert_eq!(writes[3].0, "deleteRecord");
    assert_eq!(
        writes[3].1,
        json!({"repo": "did:me", "collection": POST_COLLECTION, "rkey": "p9"})
    );

    // Error propagation.
    let err_server = MockServer::start().await;
    let c = logged_in(&err_server).await;
    Mock::given(method("POST"))
        .and(path("/xrpc/com.atproto.repo.deleteRecord"))
        .respond_with(
            ResponseTemplate::new(500)
                .set_body_json(json!({"error": "InternalServerError", "message": "boom"})),
        )
        .mount(&err_server)
        .await;
    assert!(
        c.delete_post("at://did:me/app.bsky.feed.post/p9")
            .await
            .unwrap_err()
            .to_string()
            .contains("InternalServerError")
    );
}

#[tokio::test]
async fn get_post_returns_ref_and_like_or_not_found() {
    use rsbsky::bsky::PostRef;

    let server = MockServer::start().await;
    let c = logged_in(&server).await;
    let target_uri = "at://did:x/app.bsky.feed.post/p1";
    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.feed.getPosts"))
        .and(query_param("uris", target_uri))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "posts": [{
                "uri": target_uri,
                "cid": "cid-p1",
                "viewer": {"like": "at://did:me/app.bsky.feed.like/l1"}
            }]
        })))
        .mount(&server)
        .await;

    let (r, like) = c.get_post(target_uri).await.unwrap();
    assert_eq!(
        r,
        PostRef {
            uri: target_uri.into(),
            cid: "cid-p1".into(),
        }
    );
    assert_eq!(like, "at://did:me/app.bsky.feed.like/l1");

    // Empty posts array maps to "post not found".
    let missing_server = MockServer::start().await;
    let c = logged_in(&missing_server).await;
    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.feed.getPosts"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"posts": []})))
        .mount(&missing_server)
        .await;
    assert_eq!(
        c.get_post(target_uri).await.unwrap_err().to_string(),
        "post not found"
    );

    // API error propagation.
    let err_server = MockServer::start().await;
    let c = logged_in(&err_server).await;
    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.feed.getPosts"))
        .respond_with(
            ResponseTemplate::new(502)
                .set_body_json(json!({"error": "UpstreamFailure", "message": "down"})),
        )
        .mount(&err_server)
        .await;
    assert_eq!(
        c.get_post(target_uri).await.unwrap_err().to_string(),
        "app.bsky.feed.getPosts: down (UpstreamFailure)"
    );
}

#[tokio::test]
async fn get_own_posts_fetches_author_feed_and_skips_reposts() {
    let server = MockServer::start().await;
    let c = logged_in(&server).await;
    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.feed.getAuthorFeed"))
        .and(query_param("actor", "did:me"))
        .and(query_param("limit", "50"))
        .and(query_param("filter", "posts_with_replies"))
        .and(query_param("cursor", "c1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "cursor": "c2",
            "feed": [
                {
                    "post": {
                        "uri": "at://did:me/app.bsky.feed.post/1",
                        "cid": "cid1",
                        "author": {"did": "did:me", "handle": "me.test"},
                        "record": {"text": "my post", "createdAt": "2026-01-01T00:00:00Z"},
                        "viewer": {
                            "like": "at://did:me/app.bsky.feed.like/l1",
                            "repost": "at://did:me/app.bsky.feed.repost/r1"
                        }
                    }
                },
                repost("other.test", "2"),
                {
                    "post": {
                        "uri": "at://did:me/app.bsky.feed.post/3",
                        "cid": "cid3",
                        "author": {"did": "did:me", "handle": "me.test"},
                        "record": {
                            "text": "my reply",
                            "createdAt": "2026-01-01T00:01:00Z",
                            "reply": {
                                "root": {"uri": "at://did:r/app.bsky.feed.post/0", "cid": "c0"},
                                "parent": {"uri": "at://did:r/app.bsky.feed.post/0", "cid": "c0"}
                            }
                        }
                    }
                }
            ]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let (items, next) = c.get_own_posts("c1", 50).await.unwrap();
    assert_eq!(next, "c2");
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].uri, "at://did:me/app.bsky.feed.post/1");
    assert_eq!(items[0].like, "at://did:me/app.bsky.feed.like/l1");
    assert_eq!(items[0].repost, "at://did:me/app.bsky.feed.repost/r1");
    assert_eq!(items[1].uri, "at://did:me/app.bsky.feed.post/3");
    assert!(items[1].post.reply);

    // API error propagation.
    let err_server = MockServer::start().await;
    let c = logged_in(&err_server).await;
    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.feed.getAuthorFeed"))
        .respond_with(
            ResponseTemplate::new(500)
                .set_body_json(json!({"error": "InternalServerError", "message": "oops"})),
        )
        .mount(&err_server)
        .await;
    assert_eq!(
        c.get_own_posts("", 50).await.unwrap_err().to_string(),
        "app.bsky.feed.getAuthorFeed: oops (InternalServerError)"
    );
}
