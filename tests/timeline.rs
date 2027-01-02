//! Wiremock integration tests for `rsbsky timeline`.

use std::process::{Command, Output, Stdio};

use chrono::{Duration, Utc};
use serde_json::{Value, json};
use wiremock::matchers::{method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn run_cli(pds_url: &str, args: &[&str], extra_env: &[(&str, &str)]) -> (Output, bool, bool) {
    let dir = tempfile::tempdir().unwrap();
    let state_path = dir.path().join("state.json");
    let audit_path = dir.path().join("audit.jsonl");
    let config_path = dir.path().join("config.json");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rsbsky"));
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_remove("BSKYBAN_THEME")
        .env_remove("BSKYBAN_BORING")
        .env("BSKY_HANDLE", "me.test")
        .env("BSKY_APP_PASSWORD", "pw")
        .env("BSKY_PDS", pds_url)
        .env("BSKYBAN_STATE", &state_path)
        .env("BSKYBAN_AUDIT", &audit_path)
        .env("BSKYBAN_CONFIG", &config_path);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    tokio::task::spawn_blocking(move || {
        let out = cmd.output().expect("run rsbsky");
        let state_exists = state_path.exists();
        let audit_exists = audit_path.exists();
        drop(dir);
        (out, state_exists, audit_exists)
    })
    .await
    .unwrap()
}

async fn mock_login(server: &MockServer, expected: u64) {
    Mock::given(method("POST"))
        .and(path("/xrpc/com.atproto.server.createSession"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"accessJwt":"TOKEN","did":"did:me","handle":"me.test"})),
        )
        .expect(expected)
        .mount(server)
        .await;
}

fn parse_jsonl(stdout: &[u8]) -> Vec<Value> {
    String::from_utf8_lossy(stdout)
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid JSON line"))
        .collect()
}

#[tokio::test]
async fn timeline_json_hydrated_fields_and_pagination() {
    let server = MockServer::start().await;
    mock_login(&server, 1).await;

    let text = "check exa… now";
    let byte_start = text.find("exa…").unwrap() as i64;
    let byte_end = byte_start + "exa…".len() as i64;
    let link_url = "https://example.com/a?x=1&y=2";

    let page1 = json!({
        "cursor": "p2",
        "feed": [
            {
                "post": {
                    "uri": "at://did:alice/app.bsky.feed.post/1",
                    "cid": "cid1",
                    "likeCount": 10,
                    "repostCount": 3,
                    "replyCount": 2,
                    "quoteCount": 1,
                    "author": {
                        "did": "did:alice",
                        "handle": "alice.test",
                        "displayName": "Alice"
                    },
                    "record": {
                        "text": text,
                        "createdAt": "2026-12-31T10:00:00Z",
                        "facets": [{
                            "index": {"byteStart": byte_start, "byteEnd": byte_end},
                            "features": [{"$type": "app.bsky.richtext.facet#link", "uri": link_url}]
                        }],
                        "reply": {
                            "root": {"uri": "at://did:root/app.bsky.feed.post/0", "cid": "c0"},
                            "parent": {"uri": "at://did:bob/app.bsky.feed.post/p0", "cid": "cp0"}
                        },
                        "embed": {
                            "$type": "app.bsky.embed.recordWithMedia",
                            "media": {
                                "$type": "app.bsky.embed.external",
                                "external": {
                                    "uri": "https://card.example/post?a=1&b=2",
                                    "title": "Card Title"
                                }
                            }
                        }
                    },
                    "embed": {
                        "$type": "app.bsky.embed.recordWithMedia#view",
                        "media": {
                            "$type": "app.bsky.embed.images#view",
                            "images": [
                                {"fullsize": "https://cdn.example/img1.jpg?fmt=jpg&q=90", "alt": "cat"}
                            ]
                        },
                        "record": {
                            "record": {
                                "uri": "at://did:carol/app.bsky.feed.post/q1",
                                "author": {"did": "did:carol", "handle": "carol.test"},
                                "value": {"text": "quoted body"}
                            }
                        }
                    }
                },
                "reply": {
                    "parent": {
                        "author": {"did": "did:bob", "handle": "bob.test"},
                        "record": {"text": "parent text"}
                    }
                },
                "reason": {
                    "$type": "app.bsky.feed.defs#reasonRepost",
                    "by": {"did": "did:rep", "handle": "reposter.test"},
                    "indexedAt": "2027-01-01T08:00:00Z"
                }
            }
        ]
    });

    let page2 = json!({
        "feed": [
            {
                "post": {
                    "uri": "at://did:dave/app.bsky.feed.post/2",
                    "cid": "cid2",
                    "author": {"did": "did:dave", "handle": "dave.test"},
                    "record": {
                        "text": "plain post",
                        "createdAt": "2027-01-01T07:00:00Z"
                    }
                }
            }
        ]
    });

    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.feed.getTimeline"))
        .and(query_param("limit", "100"))
        .and(query_param_is_missing("cursor"))
        .respond_with(ResponseTemplate::new(200).set_body_json(page1))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.feed.getTimeline"))
        .and(query_param("limit", "100"))
        .and(query_param("cursor", "p2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(page2))
        .expect(1)
        .mount(&server)
        .await;

    let (out, state_exists, audit_exists) = run_cli(
        &server.uri(),
        &["timeline", "--json", "--since", "30d"],
        &[],
    )
    .await;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr={stderr}");
    assert!(!state_exists, "timeline must not write state.json");
    assert!(!audit_exists, "timeline must not write audit.jsonl");

    // Ensure `&` in URLs is not Go-escaped to `\u0026`.
    let raw_stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!raw_stdout.contains("\\u0026"), "stdout={raw_stdout}");
    assert!(raw_stdout.contains("https://example.com/a?x=1&y=2"));
    assert!(raw_stdout.contains("https://card.example/post?a=1&b=2"));

    let rows = parse_jsonl(&out.stdout);
    assert_eq!(rows.len(), 2);

    assert_eq!(
        rows[0],
        json!({
            "uri": "at://did:alice/app.bsky.feed.post/1",
            "cid": "cid1",
            "url": "https://bsky.app/profile/alice.test/post/1",
            "createdAt": "2026-12-31T10:00:00Z",
            "author": {
                "did": "did:alice",
                "handle": "alice.test",
                "displayName": "Alice"
            },
            "text": "check https://example.com/a?x=1&y=2 now",
            "repostedBy": "reposter.test",
            "repostedAt": "2027-01-01T08:00:00Z",
            "replyTo": {
                "uri": "at://did:bob/app.bsky.feed.post/p0",
                "handle": "bob.test",
                "text": "parent text"
            },
            "quote": {
                "uri": "at://did:carol/app.bsky.feed.post/q1",
                "text": "@carol.test: quoted body"
            },
            "link": {
                "uri": "https://card.example/post?a=1&b=2",
                "title": "Card Title"
            },
            "links": [
                "https://card.example/post?a=1&b=2",
                "https://example.com/a?x=1&y=2"
            ],
            "images": ["https://cdn.example/img1.jpg?fmt=jpg&q=90"],
            "stats": {
                "likes": 10,
                "reposts": 3,
                "replies": 2,
                "quotes": 1
            }
        })
    );

    // Optional empty fields are omitted on the plain post.
    assert_eq!(
        rows[1],
        json!({
            "uri": "at://did:dave/app.bsky.feed.post/2",
            "cid": "cid2",
            "url": "https://bsky.app/profile/dave.test/post/2",
            "createdAt": "2027-01-01T07:00:00Z",
            "author": {
                "did": "did:dave",
                "handle": "dave.test"
            },
            "text": "plain post",
            "stats": {
                "likes": 0,
                "reposts": 0,
                "replies": 0,
                "quotes": 0
            }
        })
    );
}

#[tokio::test]
async fn timeline_since_uses_activity_time_and_stops_pagination() {
    let server = MockServer::start().await;
    mock_login(&server, 3).await;

    let now = Utc::now();
    let recent_repost = (now - Duration::hours(2)).to_rfc3339();
    let recent_post = (now - Duration::hours(3)).to_rfc3339();
    let old_post = (now - Duration::hours(48)).to_rfc3339();
    let rfc_cutoff = (now - Duration::hours(12)).to_rfc3339();

    let page1 = json!({
        "cursor": "p2",
        "feed": [
            {
                "post": {
                    "uri": "at://did:a/app.bsky.feed.post/old-reposted",
                    "cid": "c1",
                    "author": {"did": "did:a", "handle": "a.test"},
                    "record": {"text": "old original reposted recently", "createdAt": old_post}
                },
                "reason": {
                    "$type": "app.bsky.feed.defs#reasonRepost",
                    "by": {"did": "did:r", "handle": "r.test"},
                    "indexedAt": recent_repost
                }
            },
            {
                "post": {
                    "uri": "at://did:b/app.bsky.feed.post/recent",
                    "cid": "c2",
                    "author": {"did": "did:b", "handle": "b.test"},
                    "record": {"text": "fresh post", "createdAt": recent_post}
                }
            },
            {
                "post": {
                    "uri": "at://did:c/app.bsky.feed.post/old",
                    "cid": "c3",
                    "author": {"did": "did:c", "handle": "c.test"},
                    "record": {"text": "too old", "createdAt": old_post}
                }
            }
        ]
    });

    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.feed.getTimeline"))
        .and(query_param("limit", "100"))
        .and(query_param_is_missing("cursor"))
        .respond_with(ResponseTemplate::new(200).set_body_json(page1))
        .expect(3)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.feed.getTimeline"))
        .and(query_param("cursor", "p2"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;

    // Relative --since 24h includes recent repost + recent post, excludes old, stops before p2.
    let (out, _, _) = run_cli(
        &server.uri(),
        &["timeline", "--since", "24h", "--json"],
        &[],
    )
    .await;
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rows = parse_jsonl(&out.stdout);
    let uris: Vec<&str> = rows.iter().map(|r| r["uri"].as_str().unwrap()).collect();
    assert_eq!(
        uris,
        [
            "at://did:a/app.bsky.feed.post/old-reposted",
            "at://did:b/app.bsky.feed.post/recent"
        ]
    );

    // RFC 3339 --since works the same way.
    let (out, _, _) = run_cli(
        &server.uri(),
        &["timeline", "--since", &rfc_cutoff, "--json"],
        &[],
    )
    .await;
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(parse_jsonl(&out.stdout).len(), 2);

    // --since combined with -n caps output.
    let (out, _, _) = run_cli(
        &server.uri(),
        &["timeline", "--since", "24h", "-n", "1", "--json"],
        &[],
    )
    .await;
    assert_eq!(out.status.code(), Some(0));
    let rows = parse_jsonl(&out.stdout);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["uri"], "at://did:a/app.bsky.feed.post/old-reposted");
}

#[tokio::test]
async fn timeline_filters_and_zero_count() {
    let server = MockServer::start().await;
    mock_login(&server, 4).await;

    let feed = json!({
        "feed": [
            {
                "post": {
                    "uri": "at://did:a/app.bsky.feed.post/orig",
                    "cid": "c1",
                    "author": {"did": "did:a", "handle": "a.test"},
                    "record": {"text": "original", "createdAt": "2027-01-01T10:00:00Z"}
                }
            },
            {
                "post": {
                    "uri": "at://did:b/app.bsky.feed.post/repost",
                    "cid": "c2",
                    "author": {"did": "did:b", "handle": "b.test"},
                    "record": {"text": "reposted", "createdAt": "2027-01-01T09:00:00Z"}
                },
                "reason": {
                    "$type": "app.bsky.feed.defs#reasonRepost",
                    "by": {"did": "did:r", "handle": "r.test"},
                    "indexedAt": "2027-01-01T09:30:00Z"
                }
            },
            {
                "post": {
                    "uri": "at://did:c/app.bsky.feed.post/reply",
                    "cid": "c3",
                    "author": {"did": "did:c", "handle": "c.test"},
                    "record": {
                        "text": "a reply",
                        "createdAt": "2027-01-01T08:00:00Z",
                        "reply": {
                            "root": {"uri": "at://did:a/app.bsky.feed.post/orig", "cid": "c1"},
                            "parent": {"uri": "at://did:a/app.bsky.feed.post/orig", "cid": "c1"}
                        }
                    }
                }
            }
        ]
    });

    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.feed.getTimeline"))
        .and(query_param("limit", "100"))
        .respond_with(ResponseTemplate::new(200).set_body_json(feed))
        .expect(3)
        .mount(&server)
        .await;

    // -n 0 must not call getTimeline.
    let (out, _, _) = run_cli(&server.uri(), &["timeline", "-n", "0", "--json"], &[]).await;
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stdout.is_empty());

    // --no-reposts
    let (out, _, _) = run_cli(&server.uri(), &["timeline", "--no-reposts", "--json"], &[]).await;
    assert_eq!(out.status.code(), Some(0));
    let uris: Vec<String> = parse_jsonl(&out.stdout)
        .into_iter()
        .map(|r| r["uri"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        uris,
        [
            "at://did:a/app.bsky.feed.post/orig",
            "at://did:c/app.bsky.feed.post/reply"
        ]
    );

    // --no-replies
    let (out, _, _) = run_cli(&server.uri(), &["timeline", "--no-replies", "--json"], &[]).await;
    assert_eq!(out.status.code(), Some(0));
    let uris: Vec<String> = parse_jsonl(&out.stdout)
        .into_iter()
        .map(|r| r["uri"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        uris,
        [
            "at://did:a/app.bsky.feed.post/orig",
            "at://did:b/app.bsky.feed.post/repost"
        ]
    );

    // Both filters combined
    let (out, _, _) = run_cli(
        &server.uri(),
        &["timeline", "--no-reposts", "--no-replies", "--json"],
        &[],
    )
    .await;
    assert_eq!(out.status.code(), Some(0));
    let uris: Vec<String> = parse_jsonl(&out.stdout)
        .into_iter()
        .map(|r| r["uri"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(uris, ["at://did:a/app.bsky.feed.post/orig"]);
}

#[tokio::test]
async fn timeline_plain_text_sanitizes_and_does_not_truncate_when_piped() {
    let server = MockServer::start().await;
    mock_login(&server, 1).await;

    let long_tail = "z".repeat(220);
    let post_text = format!("hello \x1b[31mworld\x1b[0m {long_tail}");
    let feed = json!({
        "feed": [
            {
                "post": {
                    "uri": "at://did:a/app.bsky.feed.post/1",
                    "cid": "c1",
                    "author": {"did": "did:a", "handle": "alice.test"},
                    "record": {
                        "text": post_text,
                        "createdAt": "2027-01-01T10:00:00Z"
                    },
                    "embed": {
                        "$type": "app.bsky.embed.record#view",
                        "record": {
                            "uri": "at://did:q/app.bsky.feed.post/2",
                            "author": {"did": "did:q", "handle": "q.test"},
                            "value": {"text": "quoted \x1b[32mtext\x1b[0m"}
                        }
                    }
                },
                "reason": {
                    "$type": "app.bsky.feed.defs#reasonRepost",
                    "by": {"did": "did:r", "handle": "bob.test"},
                    "indexedAt": "2027-01-01T10:05:00Z"
                }
            }
        ]
    });

    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.feed.getTimeline"))
        .and(query_param("limit", "50"))
        .respond_with(ResponseTemplate::new(200).set_body_json(feed))
        .expect(1)
        .mount(&server)
        .await;

    let (out, _, _) = run_cli(&server.uri(), &["timeline"], &[]).await;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr={stderr}");

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!stdout.contains('\x1b'), "ANSI escape leaked: {stdout:?}");
    assert!(stdout.contains("@alice.test (reposted by @bob.test)"));
    assert!(stdout.contains(&format!("hello world {long_tail}")));
    assert!(stdout.contains("▎ @q.test: quoted text"));
}

#[tokio::test]
async fn timeline_validates_since_before_login_and_ignores_theme() {
    let server = MockServer::start().await;
    mock_login(&server, 1).await;
    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.feed.getTimeline"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"feed": []})))
        .expect(1)
        .mount(&server)
        .await;

    // Invalid --since fails with exit 2 before login.
    let (out, _, _) = run_cli(&server.uri(), &["timeline", "--since", "nope"], &[]).await;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "stderr={stderr}");
    assert!(stderr.contains("bad --since"), "stderr={stderr}");

    // Invalid BSKYBAN_THEME is ignored for headless timeline.
    let (out, _, _) = run_cli(&server.uri(), &["timeline"], &[("BSKYBAN_THEME", "nope")]).await;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr={stderr}");
}

#[tokio::test]
async fn timeline_author_fetches_author_feed_with_filters_and_since() {
    let server = MockServer::start().await;
    mock_login(&server, 3).await;

    let now = Utc::now();
    let recent_post = (now - Duration::hours(1)).to_rfc3339();
    let recent_repost = (now - Duration::hours(2)).to_rfc3339();
    let recent_reply = (now - Duration::hours(3)).to_rfc3339();
    let old_post = (now - Duration::hours(48)).to_rfc3339();

    let page1 = json!({
        "cursor": "p2",
        "feed": [
            {
                "post": {
                    "uri": "at://did:alice/app.bsky.feed.post/pinned",
                    "cid": "cpin",
                    "author": {"did": "did:alice", "handle": "alice.test"},
                    "record": {"text": "old pinned post", "createdAt": old_post}
                },
                "reason": {
                    "$type": "app.bsky.feed.defs#reasonPin"
                }
            },
            {
                "post": {
                    "uri": "at://did:alice/app.bsky.feed.post/orig",
                    "cid": "c1",
                    "author": {"did": "did:alice", "handle": "alice.test"},
                    "record": {"text": "fresh post", "createdAt": recent_post}
                }
            },
            {
                "post": {
                    "uri": "at://did:other/app.bsky.feed.post/rep",
                    "cid": "c2",
                    "author": {"did": "did:other", "handle": "other.test"},
                    "record": {"text": "old reposted", "createdAt": old_post}
                },
                "reason": {
                    "$type": "app.bsky.feed.defs#reasonRepost",
                    "by": {"did": "did:alice", "handle": "alice.test"},
                    "indexedAt": recent_repost
                }
            },
            {
                "post": {
                    "uri": "at://did:alice/app.bsky.feed.post/reply",
                    "cid": "c3",
                    "author": {"did": "did:alice", "handle": "alice.test"},
                    "record": {
                        "text": "a reply",
                        "createdAt": recent_reply,
                        "reply": {
                            "root": {"uri": "at://did:other/app.bsky.feed.post/root", "cid": "cr"},
                            "parent": {"uri": "at://did:other/app.bsky.feed.post/root", "cid": "cr"}
                        }
                    }
                }
            },
            {
                "post": {
                    "uri": "at://did:alice/app.bsky.feed.post/old",
                    "cid": "c4",
                    "author": {"did": "did:alice", "handle": "alice.test"},
                    "record": {"text": "too old", "createdAt": old_post}
                }
            }
        ]
    });

    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.feed.getAuthorFeed"))
        .and(query_param("actor", "alice.test"))
        .and(query_param("filter", "posts_with_replies"))
        .and(query_param("limit", "100"))
        .and(query_param_is_missing("cursor"))
        .respond_with(ResponseTemplate::new(200).set_body_json(page1))
        .expect(3)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.feed.getAuthorFeed"))
        .and(query_param("cursor", "p2"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.feed.getTimeline"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;

    // Pinned old post is skipped without stopping before the newer posts; tail stops before p2.
    let (out, _, _) = run_cli(
        &server.uri(),
        &[
            "timeline",
            "--author",
            "@alice.test",
            "--since",
            "24h",
            "--json",
        ],
        &[],
    )
    .await;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr={stderr}");
    let rows = parse_jsonl(&out.stdout);
    let uris: Vec<&str> = rows.iter().map(|r| r["uri"].as_str().unwrap()).collect();
    assert_eq!(
        uris,
        [
            "at://did:alice/app.bsky.feed.post/orig",
            "at://did:other/app.bsky.feed.post/rep",
            "at://did:alice/app.bsky.feed.post/reply",
        ]
    );
    assert_eq!(rows[1]["repostedBy"], "alice.test");
    assert_eq!(rows[1]["repostedAt"], recent_repost);

    // --no-reposts excludes reposted items.
    let (out, _, _) = run_cli(
        &server.uri(),
        &[
            "timeline",
            "--author",
            "alice.test",
            "--since",
            "24h",
            "--no-reposts",
            "--json",
        ],
        &[],
    )
    .await;
    assert_eq!(out.status.code(), Some(0));
    let uris: Vec<String> = parse_jsonl(&out.stdout)
        .into_iter()
        .map(|r| r["uri"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        uris,
        [
            "at://did:alice/app.bsky.feed.post/orig",
            "at://did:alice/app.bsky.feed.post/reply",
        ]
    );

    // --no-replies excludes replies.
    let (out, _, _) = run_cli(
        &server.uri(),
        &[
            "timeline",
            "--author",
            "alice.test",
            "--since",
            "24h",
            "--no-replies",
            "--json",
        ],
        &[],
    )
    .await;
    assert_eq!(out.status.code(), Some(0));
    let uris: Vec<String> = parse_jsonl(&out.stdout)
        .into_iter()
        .map(|r| r["uri"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        uris,
        [
            "at://did:alice/app.bsky.feed.post/orig",
            "at://did:other/app.bsky.feed.post/rep",
        ]
    );
}

#[tokio::test]
async fn timeline_multiple_authors_merges_newest_first_dedups_and_caps_count() {
    let server = MockServer::start().await;
    mock_login(&server, 1).await;

    let alice_feed = json!({
        "feed": [
            {
                "post": {
                    "uri": "at://did:alice/app.bsky.feed.post/a1",
                    "cid": "ca1",
                    "author": {"did": "did:alice", "handle": "alice.test"},
                    "record": {"text": "alice newest", "createdAt": "2027-01-01T12:00:00Z"}
                }
            },
            {
                "post": {
                    "uri": "at://did:alice/app.bsky.feed.post/a2",
                    "cid": "ca2",
                    "author": {"did": "did:alice", "handle": "alice.test"},
                    "record": {"text": "alice older", "createdAt": "2027-01-01T09:00:00Z"}
                }
            }
        ]
    });
    let bob_feed = json!({
        "feed": [
            {
                "post": {
                    "uri": "at://did:orig/app.bsky.feed.post/b1",
                    "cid": "cb1",
                    "author": {"did": "did:orig", "handle": "orig.test"},
                    "record": {"text": "bob repost", "createdAt": "2026-12-01T00:00:00Z"}
                },
                "reason": {
                    "$type": "app.bsky.feed.defs#reasonRepost",
                    "by": {"did": "did:bob", "handle": "bob.test"},
                    "indexedAt": "2027-01-01T11:00:00Z"
                }
            },
            {
                "post": {
                    "uri": "at://did:bob/app.bsky.feed.post/b2",
                    "cid": "cb2",
                    "author": {"did": "did:bob", "handle": "bob.test"},
                    "record": {"text": "bob older", "createdAt": "2027-01-01T10:00:00Z"}
                }
            }
        ]
    });

    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.feed.getAuthorFeed"))
        .and(query_param("actor", "alice.test"))
        .and(query_param("filter", "posts_with_replies"))
        .and(query_param("limit", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(alice_feed))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.feed.getAuthorFeed"))
        .and(query_param("actor", "bob.test"))
        .and(query_param("filter", "posts_with_replies"))
        .and(query_param("limit", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(bob_feed))
        .expect(1)
        .mount(&server)
        .await;

    let (out, _, _) = run_cli(
        &server.uri(),
        &[
            "timeline",
            "--author",
            "@alice.test",
            "--author",
            "bob.test",
            "--author",
            "alice.test",
            "-n",
            "2",
            "--json",
        ],
        &[],
    )
    .await;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr={stderr}");

    let rows = parse_jsonl(&out.stdout);
    let uris: Vec<&str> = rows.iter().map(|r| r["uri"].as_str().unwrap()).collect();
    assert_eq!(
        uris,
        [
            "at://did:alice/app.bsky.feed.post/a1",
            "at://did:orig/app.bsky.feed.post/b1",
        ]
    );
    assert_eq!(rows[1]["repostedBy"], "bob.test");
}

#[tokio::test]
async fn timeline_empty_author_fails_before_login() {
    let server = MockServer::start().await;
    mock_login(&server, 0).await;

    for bad in ["", "@"] {
        let (out, _, _) = run_cli(&server.uri(), &["timeline", "--author", bad], &[]).await;
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "bad={bad:?} stderr={stderr}");
        assert!(
            stderr.contains("--author must not be empty"),
            "bad={bad:?} stderr={stderr}"
        );
    }
}

#[tokio::test]
async fn timeline_links_and_has_links_extract_and_dedup_article_urls() {
    let server = MockServer::start().await;
    mock_login(&server, 4).await;

    let feed = json!({
        "feed": [
            {
                "post": {
                    "uri": "at://did:a/app.bsky.feed.post/plain",
                    "cid": "c1",
                    "author": {"did": "did:a", "handle": "a.test"},
                    "record": {"text": "no links here", "createdAt": "2027-01-01T12:00:00Z"}
                }
            },
            {
                "post": {
                    "uri": "at://did:b/app.bsky.feed.post/bskyonly",
                    "cid": "c2",
                    "author": {"did": "did:b", "handle": "b.test"},
                    "record": {
                        "text": "see https://bsky.app/profile/other.test/post/99",
                        "createdAt": "2027-01-01T11:50:00Z"
                    }
                }
            },
            {
                "post": {
                    "uri": "at://did:c/app.bsky.feed.post/card",
                    "cid": "c3",
                    "author": {"did": "did:c", "handle": "c.test", "displayName": "Carol"},
                    "record": {
                        "text": "big news https://example.com/shared",
                        "createdAt": "2027-01-01T11:40:00Z",
                        "embed": {
                            "$type": "app.bsky.embed.external",
                            "external": {
                                "uri": "https://example.com/story?a=1&b=2",
                                "title": "Main Story"
                            }
                        }
                    }
                }
            },
            {
                "post": {
                    "uri": "at://did:d/app.bsky.feed.post/quote",
                    "cid": "c4",
                    "author": {"did": "did:d", "handle": "d.test"},
                    "record": {
                        "text": "interesting thread",
                        "createdAt": "2027-01-01T11:30:00Z"
                    },
                    "embed": {
                        "$type": "app.bsky.embed.record#view",
                        "record": {
                            "uri": "at://did:q/app.bsky.feed.post/q1",
                            "author": {"did": "did:q", "handle": "q.test"},
                            "value": {"text": "duplicate https://example.com/shared and https://example.com/qinline"},
                            "embeds": [{
                                "$type": "app.bsky.embed.external#view",
                                "external": {
                                    "uri": "https://example.com/quoted-article",
                                    "title": "Quoted Article"
                                }
                            }]
                        }
                    }
                }
            }
        ]
    });

    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.feed.getTimeline"))
        .and(query_param("limit", "100"))
        .respond_with(ResponseTemplate::new(200).set_body_json(feed))
        .expect(4)
        .mount(&server)
        .await;

    // --has-links --json excludes posts without external links and populates quote.link & links.
    let (out, _, _) = run_cli(&server.uri(), &["timeline", "--has-links", "--json"], &[]).await;
    assert_eq!(out.status.code(), Some(0));
    let rows = parse_jsonl(&out.stdout);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["uri"], "at://did:c/app.bsky.feed.post/card");
    assert_eq!(
        rows[0]["links"],
        json!([
            "https://example.com/story?a=1&b=2",
            "https://example.com/shared"
        ])
    );
    assert_eq!(rows[1]["uri"], "at://did:d/app.bsky.feed.post/quote");
    assert_eq!(
        rows[1]["quote"]["link"],
        json!({"uri": "https://example.com/quoted-article", "title": "Quoted Article"})
    );
    assert_eq!(
        rows[1]["links"],
        json!([
            "https://example.com/quoted-article",
            "https://example.com/shared",
            "https://example.com/qinline"
        ])
    );

    // --links plain text prints deduplicated external URLs in order.
    let (out, _, _) = run_cli(&server.uri(), &["timeline", "--links"], &[]).await;
    assert_eq!(out.status.code(), Some(0));
    let lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(String::from)
        .collect();
    assert_eq!(
        lines,
        [
            "https://example.com/story?a=1&b=2",
            "https://example.com/shared",
            "https://example.com/quoted-article",
            "https://example.com/qinline",
        ]
    );

    // --links --json emits metadata per unique URL.
    let (out, _, _) = run_cli(&server.uri(), &["timeline", "--links", "--json"], &[]).await;
    assert_eq!(out.status.code(), Some(0));
    let rows = parse_jsonl(&out.stdout);
    assert_eq!(rows.len(), 4);
    assert_eq!(
        rows[0],
        json!({
            "url": "https://example.com/story?a=1&b=2",
            "title": "Main Story",
            "postUrl": "https://bsky.app/profile/c.test/post/card",
            "author": {"did": "did:c", "handle": "c.test", "displayName": "Carol"},
            "createdAt": "2027-01-01T11:40:00Z"
        })
    );
    assert_eq!(rows[1]["url"], "https://example.com/shared");
    assert!(rows[1].get("title").is_none());
    assert_eq!(rows[2]["url"], "https://example.com/quoted-article");
    assert_eq!(rows[2]["title"], "Quoted Article");

    // --links -n 2 caps unique emitted URLs.
    let (out, _, _) = run_cli(&server.uri(), &["timeline", "--links", "-n", "2"], &[]).await;
    assert_eq!(out.status.code(), Some(0));
    let lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(String::from)
        .collect();
    assert_eq!(
        lines,
        [
            "https://example.com/story?a=1&b=2",
            "https://example.com/shared",
        ]
    );
}
