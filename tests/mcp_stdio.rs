//! End-to-end subprocess tests for `rsbsky mcp` over piped stdio against a fake PDS and
//! fake OTLP collector.

#![cfg(feature = "mcp")]

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const BIN: &str = env!("CARGO_BIN_EXE_rsbsky");
const BUDGET: usize = 64 * 1024;
const PROTOCOL_VERSION: &str = "2025-06-18";

const EXPECTED_TOOLS: [&str; 6] = [
    "get_profile",
    "get_timeline",
    "list_followers",
    "list_own_posts",
    "list_repost_candidates",
    "read_audit_log",
];

struct McpProc {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl McpProc {
    fn spawn(tmp: &TempDir, extra_env: &[(&str, &str)]) -> Self {
        let mut cmd = Command::new(BIN);
        cmd.arg("mcp")
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", tmp.path())
            .env("TZ", "UTC")
            .env("BSKYBAN_CONFIG", tmp.path().join("config.json"))
            .env("BSKYBAN_STATE", tmp.path().join("state.json"))
            .env("BSKYBAN_AUDIT", tmp.path().join("audit.jsonl"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn rsbsky mcp");
        let stdin = child.stdin.take().expect("child stdin");
        let stdout = BufReader::new(child.stdout.take().expect("child stdout"));
        Self {
            child,
            stdin: Some(stdin),
            stdout,
            next_id: 1,
        }
    }

    fn send_raw(&mut self, msg: &Value) {
        let stdin = self.stdin.as_mut().expect("stdin still open");
        let line = serde_json::to_string(msg).expect("serialize request");
        writeln!(stdin, "{line}").expect("write json-rpc line");
        stdin.flush().expect("flush stdin");
    }

    fn send_request(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.send_raw(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        id
    }

    fn recv(&mut self) -> Value {
        let mut line = String::new();
        let n = self.stdout.read_line(&mut line).expect("read stdout line");
        assert!(n > 0, "unexpected EOF waiting for JSON-RPC frame");
        let v: Value = serde_json::from_str(line.trim_end()).unwrap_or_else(|e| {
            panic!("stdout line is not valid JSON-RPC: {e}: {line:?}");
        });
        assert_eq!(v.get("jsonrpc").and_then(Value::as_str), Some("2.0"));
        v
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.send_request(method, params);
        loop {
            let msg = self.recv();
            if msg.get("id").and_then(Value::as_u64) == Some(id) {
                return msg;
            }
        }
    }

    fn initialize(&mut self) -> Value {
        let resp = self.request(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": { "name": "mcp-stdio-test", "version": "1.0.0" }
            }),
        );
        self.send_raw(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
            "params": {}
        }));
        resp
    }

    fn call_tool(&mut self, name: &str, arguments: Value) -> Value {
        self.request(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        )
    }

    fn finish_eof(mut self) -> (i32, String) {
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(8);
        let status = loop {
            if let Some(st) = self.child.try_wait().expect("try_wait") {
                break st;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                panic!("rsbsky mcp did not exit within 8s after stdin EOF");
            }
            std::thread::sleep(Duration::from_millis(25));
        };
        let mut leftover = String::new();
        while self
            .stdout
            .read_line(&mut leftover)
            .expect("read trailing stdout")
            > 0
        {}
        assert!(
            leftover.is_empty(),
            "unexpected trailing stdout after EOF: {leftover:?}"
        );
        let output = self.child.wait_with_output().expect("read stderr");
        (
            status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }
}

fn tool_error_text(resp: &Value) -> &str {
    let result = resp.get("result").expect("tool call result object");
    assert_eq!(result.get("isError").and_then(Value::as_bool), Some(true));
    result["content"][0]["text"]
        .as_str()
        .expect("error content text")
}

fn tool_structured(resp: &Value) -> &Value {
    let result = resp.get("result").unwrap_or_else(|| {
        panic!("expected tool result, got: {resp}");
    });
    assert_ne!(
        result.get("isError").and_then(Value::as_bool),
        Some(true),
        "unexpected tool error: {result}"
    );
    let structured = result
        .get("structuredContent")
        .expect("structuredContent missing");
    let text = result["content"][0]["text"]
        .as_str()
        .expect("text content mirror missing");
    let parsed: Value = serde_json::from_str(text).expect("content text must be valid JSON");
    assert_eq!(
        &parsed, structured,
        "content JSON must match structuredContent"
    );
    structured
}

fn feed_entry(uri: &str, handle: &str, did: &str, text: &str, by: Option<&str>) -> Value {
    let mut entry = json!({
        "post": {
            "uri": uri,
            "cid": format!("cid-{}", uri.len()),
            "author": { "did": did, "handle": handle, "displayName": handle },
            "record": {
                "text": text,
                "createdAt": "2026-01-01T12:00:00Z"
            },
            "likeCount": 1,
            "repostCount": 2,
            "replyCount": 3,
            "quoteCount": 0,
            "viewer": {}
        }
    });
    if let Some(reposter) = by {
        entry["reason"] = json!({
            "$type": "app.bsky.feed.defs#reasonRepost",
            "by": { "did": format!("did:plc:{reposter}"), "handle": reposter },
            "indexedAt": "2026-01-01T12:05:00Z"
        });
    }
    entry
}

fn profile_json(did: &str, handle: &str, desc: &str) -> Value {
    json!({
        "did": did,
        "handle": handle,
        "displayName": format!("Display {handle}"),
        "description": desc,
        "avatar": "",
        "createdAt": "2024-01-01T00:00:00Z",
        "followersCount": 10,
        "followsCount": 5,
        "postsCount": 42,
        "viewer": {}
    })
}

fn audit_line(
    ts: &str,
    action: &str,
    did: &str,
    handle: &str,
    detail: &str,
    error: &str,
) -> String {
    serde_json::to_string(&json!({
        "ts": ts,
        "action": action,
        "did": did,
        "handle": handle,
        "source": "cli",
        "detail": detail,
        "error": error,
        "ok": error.is_empty(),
    }))
    .unwrap()
        + "\n"
}

fn query_val(req: &Request, key: &str) -> Option<String> {
    req.url
        .query_pairs()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
}

fn decode_body_bytes(req: &Request) -> Vec<u8> {
    let is_gzip = req
        .headers
        .get("content-encoding")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("gzip"));
    if !is_gzip {
        return req.body.clone();
    }
    let mut child = Command::new("python3")
        .args([
            "-c",
            "import gzip,sys; sys.stdout.buffer.write(gzip.decompress(sys.stdin.buffer.read()))",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn python3 for gzip decode");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(&req.body)
        .expect("write gzip bytes");
    let out = child.wait_with_output().expect("read gzip decode output");
    assert!(out.status.success(), "gzip decode failed");
    out.stdout
}

#[test]
fn no_credentials_handshake_list_audit_and_safe_pds_error() {
    let tmp = TempDir::new().unwrap();
    let audit_path = tmp.path().join("audit.jsonl");
    let initial = format!(
        "{}{}{}",
        audit_line(
            "2026-01-01T00:01:00Z",
            "keep",
            "did:plc:one",
            "one.test",
            "SECRET_DETAIL_ONE",
            ""
        ),
        audit_line(
            "2026-01-01T00:02:00Z",
            "block",
            "did:plc:two",
            "two.test",
            "SECRET_DETAIL_TWO",
            "SECRET_ERROR_TWO"
        ),
        audit_line(
            "2026-01-01T00:03:00Z",
            "follow",
            "did:plc:three",
            "three.test",
            "SECRET_DETAIL_THREE",
            ""
        ),
    );
    std::fs::write(&audit_path, &initial).unwrap();

    let mut proc = McpProc::spawn(&tmp, &[("BSKY_PDS", "http://127.0.0.1:1")]);
    let init = proc.initialize();
    assert_eq!(init["result"]["serverInfo"]["name"], "rsbsky");
    assert_eq!(
        init["result"]["serverInfo"]["version"],
        env!("RSBSKY_VERSION")
    );
    assert!(init["result"]["capabilities"]["tools"].is_object());

    let list = proc.request("tools/list", json!({}));
    let tools = list["result"]["tools"].as_array().expect("tools array");
    let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    names.sort_unstable();
    assert_eq!(names, EXPECTED_TOOLS);
    for tool in tools {
        assert_eq!(tool["annotations"]["readOnlyHint"], true);
        assert!(tool["inputSchema"].is_object());
        assert!(tool["outputSchema"].is_object());
    }

    // Read audit log page 1 (newest first), verifying detail and error are omitted.
    let au1 = proc.call_tool("read_audit_log", json!({ "limit": 2 }));
    let data1 = tool_structured(&au1);
    let raw1 = serde_json::to_string(data1).unwrap();
    assert!(!raw1.contains("SECRET_DETAIL"));
    assert!(!raw1.contains("SECRET_ERROR"));
    let ev1 = data1["events"].as_array().unwrap();
    assert_eq!(ev1.len(), 2);
    assert_eq!(ev1[0]["handle"], "three.test");
    assert_eq!(ev1[1]["handle"], "two.test");
    assert!(ev1[0].get("detail").is_none());
    assert!(ev1[0].get("error").is_none());
    let cur = data1["next_cursor"]
        .as_str()
        .expect("next_cursor")
        .to_string();

    // Append a new event; the existing cursor must not shift.
    std::fs::OpenOptions::new()
        .append(true)
        .open(&audit_path)
        .unwrap()
        .write_all(
            audit_line(
                "2026-01-01T00:04:00Z",
                "block",
                "did:plc:four",
                "four.test",
                "LATER",
                "",
            )
            .as_bytes(),
        )
        .unwrap();
    let au2 = proc.call_tool("read_audit_log", json!({ "limit": 2, "cursor": cur }));
    let ev2 = tool_structured(&au2)["events"].as_array().unwrap();
    assert_eq!(ev2.len(), 1);
    assert_eq!(ev2[0]["handle"], "one.test");
    assert!(tool_structured(&au2)["next_cursor"].is_null());

    // Filters work.
    let filtered = proc.call_tool(
        "read_audit_log",
        json!({ "action": "block", "who": "@two", "since": "2026-01-01T00:00:00Z" }),
    );
    let fev = tool_structured(&filtered)["events"].as_array().unwrap();
    assert_eq!(fev.len(), 1);
    assert_eq!(fev[0]["handle"], "two.test");

    // Invalid and stale audit cursors return safe errors.
    let bad = proc.call_tool(
        "read_audit_log",
        json!({ "cursor": "rsbsky-mcp:v1:au:bogus" }),
    );
    assert_eq!(tool_error_text(&bad), "invalid audit cursor");
    std::fs::write(&audit_path, "replaced\n").unwrap();
    let stale = proc.call_tool("read_audit_log", json!({ "cursor": cur }));
    assert_eq!(
        tool_error_text(&stale),
        "the audit cursor no longer matches the log"
    );

    // PDS tool fails safely without credentials.
    let tl = proc.call_tool("get_timeline", json!({}));
    assert_eq!(tool_error_text(&tl), "no usable Bluesky credentials");

    // Write tool names are not registered and are rejected directly.
    for write_name in [
        "decide_account",
        "baseline_followers",
        "create_post",
        "delete_post",
        "like_post",
        "unlike_post",
    ] {
        let resp = proc.call_tool(write_name, json!({}));
        assert!(
            resp.get("error").is_some(),
            "{write_name} must be rejected: {resp}"
        );
    }

    let (code, _) = proc.finish_eof();
    assert_eq!(code, 0);
}

#[tokio::test]
async fn lazy_login_shared_refresh_retry_and_refresh_failure_recovery() {
    let server = MockServer::start().await;
    let create_count = Arc::new(AtomicUsize::new(0));
    let refresh_count = Arc::new(AtomicUsize::new(0));
    let expire_tok1 = Arc::new(AtomicBool::new(false));
    let fail_refresh = Arc::new(AtomicBool::new(false));
    let expire_tok2 = Arc::new(AtomicBool::new(false));

    struct CreateResponder(Arc<AtomicUsize>);
    impl Respond for CreateResponder {
        fn respond(&self, _req: &Request) -> ResponseTemplate {
            let n = self.0.fetch_add(1, Ordering::SeqCst) + 1;
            ResponseTemplate::new(200).set_body_json(json!({
                "accessJwt": format!("tok-{n}"),
                "refreshJwt": format!("ref-{n}"),
                "did": "did:plc:me",
                "handle": "me.test"
            }))
        }
    }

    struct RefreshResponder {
        count: Arc<AtomicUsize>,
        fail: Arc<AtomicBool>,
    }
    impl Respond for RefreshResponder {
        fn respond(&self, _req: &Request) -> ResponseTemplate {
            self.count.fetch_add(1, Ordering::SeqCst);
            if self.fail.load(Ordering::SeqCst) {
                return ResponseTemplate::new(400).set_body_json(json!({
                    "error": "InvalidToken",
                    "message": "expired refresh"
                }));
            }
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(120))
                .set_body_json(json!({
                    "accessJwt": "tok-refreshed",
                    "refreshJwt": "ref-refreshed",
                    "did": "did:plc:me",
                    "handle": "me.test"
                }))
        }
    }

    struct ReadResponder {
        expire_tok1: Arc<AtomicBool>,
        expire_tok2: Arc<AtomicBool>,
    }
    impl Respond for ReadResponder {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let auth = req
                .headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if auth == "Bearer tok-1" && self.expire_tok1.load(Ordering::SeqCst) {
                return ResponseTemplate::new(400).set_body_json(json!({
                    "error": "ExpiredToken",
                    "message": "token expired"
                }));
            }
            if auth == "Bearer tok-refreshed" && self.expire_tok2.load(Ordering::SeqCst) {
                return ResponseTemplate::new(400).set_body_json(json!({
                    "error": "ExpiredToken",
                    "message": "token expired again"
                }));
            }
            ResponseTemplate::new(200).set_body_json(json!({
                "feed": [feed_entry(
                    "at://did:plc:a/app.bsky.feed.post/1",
                    "a.test",
                    "did:plc:a",
                    "hello",
                    None
                )]
            }))
        }
    }

    Mock::given(method("POST"))
        .and(path("/xrpc/com.atproto.server.createSession"))
        .respond_with(CreateResponder(create_count.clone()))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/xrpc/com.atproto.server.refreshSession"))
        .respond_with(RefreshResponder {
            count: refresh_count.clone(),
            fail: fail_refresh.clone(),
        })
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.feed.getTimeline"))
        .respond_with(ReadResponder {
            expire_tok1: expire_tok1.clone(),
            expire_tok2: expire_tok2.clone(),
        })
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.feed.getAuthorFeed"))
        .respond_with(ReadResponder {
            expire_tok1: expire_tok1.clone(),
            expire_tok2: expire_tok2.clone(),
        })
        .mount(&server)
        .await;

    let tmp = TempDir::new().unwrap();
    let uri = server.uri();
    let mut proc = McpProc::spawn(
        &tmp,
        &[
            ("BSKY_HANDLE", "me.test"),
            ("BSKY_APP_PASSWORD", "test-pass"),
            ("BSKY_PDS", &uri),
        ],
    );

    // Phase A: initialize, tools/list, read_audit_log make zero PDS calls.
    proc.initialize();
    let _ = proc.request("tools/list", json!({}));
    let _ = proc.call_tool("read_audit_log", json!({}));
    assert_eq!(create_count.load(Ordering::SeqCst), 0);
    assert!(server.received_requests().await.unwrap().is_empty());

    // Phase B: first PDS tool triggers lazy login once.
    let tl = proc.call_tool("get_timeline", json!({}));
    assert_eq!(tool_structured(&tl)["items"].as_array().unwrap().len(), 1);
    assert_eq!(create_count.load(Ordering::SeqCst), 1);

    // Phase C: two parallel calls hit ExpiredToken on tok-1; refresh runs exactly once.
    expire_tok1.store(true, Ordering::SeqCst);
    let id1 = proc.send_request(
        "tools/call",
        json!({ "name": "get_timeline", "arguments": {} }),
    );
    let id2 = proc.send_request(
        "tools/call",
        json!({ "name": "list_own_posts", "arguments": {} }),
    );
    let (mut r1, mut r2) = (None, None);
    while r1.is_none() || r2.is_none() {
        let msg = proc.recv();
        match msg.get("id").and_then(Value::as_u64) {
            Some(i) if i == id1 => r1 = Some(msg),
            Some(i) if i == id2 => r2 = Some(msg),
            _ => {}
        }
    }
    assert_eq!(
        tool_structured(&r1.unwrap())["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        tool_structured(&r2.unwrap())["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(refresh_count.load(Ordering::SeqCst), 1);

    // Phase D: refresh failure returns safe error and clears session.
    expire_tok2.store(true, Ordering::SeqCst);
    fail_refresh.store(true, Ordering::SeqCst);
    let failed = proc.call_tool("get_timeline", json!({}));
    assert_eq!(
        tool_error_text(&failed),
        "session refresh failed (InvalidToken)"
    );

    // Phase E: next call re-authenticates with createSession and succeeds.
    let recovered = proc.call_tool("get_timeline", json!({}));
    assert_eq!(
        tool_structured(&recovered)["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(create_count.load(Ordering::SeqCst), 2);

    let (code, _) = proc.finish_eof();
    assert_eq!(code, 0);
}

#[tokio::test]
async fn all_six_tools_bounds_empty_pages_state_reload_and_repeated_cursor() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/xrpc/com.atproto.server.createSession"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "accessJwt": "tok",
            "refreshJwt": "ref",
            "did": "did:plc:me",
            "handle": "me.test"
        })))
        .mount(&server)
        .await;

    // Followers: page 1 returns only an already-followed account with cursor p2.
    // Page 2 returns f1 (new) and f2 (skipped in state).
    struct FollowersResponder;
    impl Respond for FollowersResponder {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            match query_val(req, "cursor").as_deref() {
                None => ResponseTemplate::new(200).set_body_json(json!({
                    "cursor": "p2",
                    "followers": [{
                        "did": "did:plc:already",
                        "handle": "already.test",
                        "viewer": { "following": "at://did:plc:me/app.bsky.graph.follow/1" }
                    }]
                })),
                Some("p2") => ResponseTemplate::new(200).set_body_json(json!({
                    "followers": [
                        { "did": "did:plc:f1", "handle": "f1.test", "viewer": {} },
                        { "did": "did:plc:f2", "handle": "f2.test", "viewer": {} }
                    ]
                })),
                _ => ResponseTemplate::new(400),
            }
        }
    }
    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.graph.getFollowers"))
        .respond_with(FollowersResponder)
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.actor.getProfiles"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "profiles": [
                profile_json("did:plc:f1", "f1.test", "bio\x1b[31m one"),
                profile_json("did:plc:f2", "f2.test", "bio two"),
                profile_json("did:plc:already", "already.test", "already bio")
            ]
        })))
        .mount(&server)
        .await;

    // Timeline: page 1 has two reposts (cand-a twice across pages) and a repeated-cursor test.
    struct TimelineResponder;
    impl Respond for TimelineResponder {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            match query_val(req, "cursor").as_deref() {
                None => ResponseTemplate::new(200).set_body_json(json!({
                    "cursor": "tl2",
                    "feed": [
                        feed_entry("at://did:plc:ca/app.bsky.feed.post/1", "ca.test", "did:plc:ca", "hi\x1b[32m there", Some("r1.test")),
                        feed_entry("at://did:plc:cb/app.bsky.feed.post/1", "cb.test", "did:plc:cb", "second", Some("r2.test"))
                    ]
                })),
                Some("tl2") => ResponseTemplate::new(200).set_body_json(json!({
                    "feed": [
                        feed_entry("at://did:plc:ca/app.bsky.feed.post/2", "ca.test", "did:plc:ca", "later", Some("r3.test"))
                    ]
                })),
                Some("loop") => ResponseTemplate::new(200).set_body_json(json!({
                    "cursor": "loop",
                    "feed": []
                })),
                _ => ResponseTemplate::new(400),
            }
        }
    }
    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.feed.getTimeline"))
        .respond_with(TimelineResponder)
        .mount(&server)
        .await;

    // Profile + author feed (own posts returns repost-only page with next cursor; profile's
    // optional recent_posts fails for fail.test).
    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.actor.getProfile"))
        .respond_with(|req: &Request| {
            let actor = query_val(req, "actor").unwrap_or_default();
            if actor == "fail.test" {
                ResponseTemplate::new(200).set_body_json(profile_json(
                    "did:plc:fail",
                    "fail.test",
                    "still works",
                ))
            } else {
                ResponseTemplate::new(200).set_body_json(profile_json(
                    "did:plc:ok",
                    "ok.test",
                    "clean\x1b[33m bio",
                ))
            }
        })
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.feed.getAuthorFeed"))
        .respond_with(|req: &Request| match query_val(req, "actor").as_deref() {
            Some("did:plc:fail") => ResponseTemplate::new(500).set_body_json(json!({
                "error": "InternalServerError",
                "message": "boom"
            })),
            Some("did:plc:me") => ResponseTemplate::new(200).set_body_json(json!({
                "cursor": "op2",
                "feed": [feed_entry("at://did:plc:other/app.bsky.feed.post/1", "o.test", "did:plc:other", "rt", Some("me.test"))]
            })),
            _ => ResponseTemplate::new(200).set_body_json(json!({
                "feed": [feed_entry("at://did:plc:ok/app.bsky.feed.post/1", "ok.test", "did:plc:ok", "recent post", None)]
            })),
        })
        .mount(&server)
        .await;

    let tmp = TempDir::new().unwrap();
    let state_path = tmp.path().join("state.json");
    std::fs::write(
        &state_path,
        json!({
            "entries": {
                "did:plc:f2": { "handle": "f2.test", "decision": "skipped", "at": "2026-01-01T00:00:00Z" }
            }
        })
        .to_string(),
    )
    .unwrap();

    let uri = server.uri();
    let mut proc = McpProc::spawn(
        &tmp,
        &[
            ("BSKY_HANDLE", "me.test"),
            ("BSKY_APP_PASSWORD", "test-pass"),
            ("BSKY_PDS", &uri),
        ],
    );
    proc.initialize();

    // Validation rejects out-of-bounds, unknown fields, and bad cursors before I/O.
    for (tool, args) in [
        ("list_followers", json!({ "limit": 0 })),
        ("list_followers", json!({ "limit": 101 })),
        ("list_repost_candidates", json!({ "pages": 0 })),
        ("list_repost_candidates", json!({ "pages": 6 })),
        ("get_profile", json!({ "actor": "   " })),
        (
            "get_profile",
            json!({ "actor": "ok.test", "recent_posts": 21 }),
        ),
        ("get_timeline", json!({ "extra_field": 1 })),
        (
            "get_timeline",
            json!({ "cursor": "rsbsky-mcp:v1:lf:0:50:x" }),
        ),
        ("read_audit_log", json!({ "since": "not-a-duration" })),
    ] {
        let resp = proc.call_tool(tool, args);
        let _ = tool_error_text(&resp);
    }
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "validation failures must not hit the PDS"
    );

    // list_followers: page 1 empty after filtering, still returns next_cursor.
    let f_p1 = proc.call_tool("list_followers", json!({ "limit": 1 }));
    let f_p1 = tool_structured(&f_p1);
    assert_eq!(f_p1["items"].as_array().unwrap().len(), 0);
    let f_cur = f_p1["next_cursor"]
        .as_str()
        .expect("next_cursor")
        .to_string();

    // page 2 without backlog returns only f1 (f2 is skipped) and sanitizes bio.
    let f_p2 = proc.call_tool("list_followers", json!({ "limit": 1, "cursor": f_cur }));
    let f_p2 = tool_structured(&f_p2);
    let items = f_p2["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["handle"], "f1.test");
    assert!(!items[0]["description"].as_str().unwrap().contains('\x1b'));

    // With backlog, f2 appears too.
    let f_back = proc.call_tool(
        "list_followers",
        json!({ "limit": 1, "cursor": f_cur, "backlog": true }),
    );
    assert_eq!(
        tool_structured(&f_back)["items"].as_array().unwrap().len(),
        2
    );

    // Cross-process state.json update is visible immediately on the next call.
    std::fs::write(
        &state_path,
        json!({
            "entries": {
                "did:plc:f1": { "handle": "f1.test", "decision": "kept", "at": "2026-01-01T00:01:00Z" },
                "did:plc:f2": { "handle": "f2.test", "decision": "skipped", "at": "2026-01-01T00:00:00Z" }
            }
        })
        .to_string(),
    )
    .unwrap();
    let f_after = proc.call_tool("list_followers", json!({ "limit": 1, "cursor": f_cur }));
    assert_eq!(
        tool_structured(&f_after)["items"].as_array().unwrap().len(),
        0
    );

    // list_repost_candidates preserves first-seen order and aggregates reposters across 2 pages.
    let rc = proc.call_tool("list_repost_candidates", json!({ "pages": 2 }));
    let rc_items = tool_structured(&rc)["items"].as_array().unwrap();
    assert_eq!(rc_items.len(), 2);
    assert_eq!(rc_items[0]["handle"], "ca.test");
    assert_eq!(rc_items[0]["reposted_by"], json!(["r1.test", "r3.test"]));
    assert_eq!(rc_items[1]["handle"], "cb.test");
    assert!(
        !rc_items[0]["post"]["text"]
            .as_str()
            .unwrap()
            .contains('\x1b')
    );

    // list_own_posts: repost-only page returns empty items with next_cursor.
    let op = proc.call_tool("list_own_posts", json!({ "limit": 10 }));
    let op = tool_structured(&op);
    assert_eq!(op["items"].as_array().unwrap().len(), 0);
    assert!(op["next_cursor"].is_string());

    // get_profile: recent_posts = 0 skips posts; failed recent_posts returns safe warning.
    let p0 = proc.call_tool(
        "get_profile",
        json!({ "actor": "@ok.test", "recent_posts": 0 }),
    );
    let p0 = tool_structured(&p0);
    assert_eq!(p0["recent_posts"].as_array().unwrap().len(), 0);
    assert!(
        !p0["profile"]["description"]
            .as_str()
            .unwrap()
            .contains('\x1b')
    );

    let pf = proc.call_tool(
        "get_profile",
        json!({ "actor": "fail.test", "recent_posts": 3 }),
    );
    let pf = tool_structured(&pf);
    assert_eq!(pf["profile"]["handle"], "fail.test");
    assert_eq!(pf["recent_posts"].as_array().unwrap().len(), 0);
    assert_eq!(pf["warning"], "recent posts could not be fetched");

    // Repeated PDS cursor returns bounded error.
    let loop_resp = proc.call_tool(
        "get_timeline",
        json!({ "cursor": "rsbsky-mcp:v1:tl:0:50:loop" }),
    );
    assert_eq!(
        tool_error_text(&loop_resp),
        "the server repeated a pagination cursor"
    );

    let (code, _) = proc.finish_eof();
    assert_eq!(code, 0);
}

#[tokio::test]
async fn response_budget_mid_page_continuation_and_oversized_item() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/xrpc/com.atproto.server.createSession"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "accessJwt": "tok",
            "refreshJwt": "ref",
            "did": "did:plc:me",
            "handle": "me.test"
        })))
        .mount(&server)
        .await;

    let big_page: Vec<Value> = (0..60)
        .map(|i| {
            feed_entry(
                &format!("at://did:plc:u{i}/app.bsky.feed.post/{i}"),
                &format!("u{i}.test"),
                &format!("did:plc:u{i}"),
                &format!("post-{i:02}-{}", "a".repeat(1600)),
                None,
            )
        })
        .collect();
    let oversized_page = vec![
        feed_entry(
            "at://did:plc:n0/app.bsky.feed.post/0",
            "n0.test",
            "did:plc:n0",
            "normal-zero",
            None,
        ),
        feed_entry(
            "at://did:plc:huge/app.bsky.feed.post/1",
            "huge.test",
            "did:plc:huge",
            &"H".repeat(70 * 1024),
            None,
        ),
        feed_entry(
            "at://did:plc:n1/app.bsky.feed.post/2",
            "n1.test",
            "did:plc:n1",
            "normal-one",
            None,
        ),
    ];

    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.feed.getTimeline"))
        .respond_with(
            move |req: &Request| match query_val(req, "cursor").as_deref() {
                None => ResponseTemplate::new(200).set_body_json(json!({
                    "cursor": "oversized-page",
                    "feed": big_page,
                })),
                Some("oversized-page") => ResponseTemplate::new(200).set_body_json(json!({
                    "feed": oversized_page,
                })),
                _ => ResponseTemplate::new(400),
            },
        )
        .mount(&server)
        .await;

    let tmp = TempDir::new().unwrap();
    let uri = server.uri();
    let mut proc = McpProc::spawn(
        &tmp,
        &[
            ("BSKY_HANDLE", "me.test"),
            ("BSKY_APP_PASSWORD", "test-pass"),
            ("BSKY_PDS", &uri),
        ],
    );
    proc.initialize();

    let mut uris = Vec::new();
    let mut total_omitted = 0u64;
    let mut saw_warning = false;
    let mut saw_truncated = false;
    let mut cursor: Option<String> = None;

    for _ in 0..20 {
        let args = match &cursor {
            Some(c) => json!({ "limit": 60, "cursor": c }),
            None => json!({ "limit": 60 }),
        };
        let resp = proc.call_tool("get_timeline", args);
        let data = tool_structured(&resp);
        let serialized_len = serde_json::to_vec(data).unwrap().len();
        assert!(
            serialized_len <= BUDGET,
            "structuredContent exceeded budget: {serialized_len} > {BUDGET}"
        );
        if data["truncated"].as_bool() == Some(true) {
            saw_truncated = true;
        }
        total_omitted += data["omitted_oversized"].as_u64().unwrap_or(0);
        if data["warning"].is_string() {
            saw_warning = true;
        }
        for item in data["items"].as_array().unwrap() {
            uris.push(item["uri"].as_str().unwrap().to_string());
        }
        cursor = data["next_cursor"].as_str().map(str::to_string);
        if cursor.is_none() {
            break;
        }
    }

    let mut expected: Vec<String> = (0..60)
        .map(|i| format!("at://did:plc:u{i}/app.bsky.feed.post/{i}"))
        .collect();
    expected.push("at://did:plc:n0/app.bsky.feed.post/0".into());
    expected.push("at://did:plc:n1/app.bsky.feed.post/2".into());
    assert_eq!(uris, expected);
    assert!(saw_truncated);
    assert_eq!(total_omitted, 1);
    assert!(saw_warning);

    let (code, _) = proc.finish_eof();
    assert_eq!(code, 0);
}

#[tokio::test]
async fn logfire_telemetry_allowlist_privacy_eof_flush_and_unreachable_collector() {
    const TOKEN: &str = "pylf_v1_us_MCPTELEMETRYTESTSECRET9876543210";
    const SENTINEL_PW: &str = "SENTINEL_APP_PASSWORD_9F8E7D6C";
    const SENTINEL_HANDLE: &str = "sentinel-user.example";
    const SENTINEL_DID: &str = "did:plc:sentineluser999";
    const SENTINEL_TEXT: &str = "SENTINEL_POST_TEXT_XYZ123";
    const SENTINEL_BIO: &str = "SENTINEL_PROFILE_BIO_XYZ123";
    const SENTINEL_ERR_CODE: &str = "SENTINEL_PDS_ERR_CODE_XYZ";
    const SENTINEL_ERR_MSG: &str = "SENTINEL_PDS_ERR_MSG_XYZ";
    const SENTINEL_DETAIL: &str = "SENTINEL_AUDIT_DETAIL_XYZ";
    const SENTINEL_AUDIT_ERR: &str = "SENTINEL_AUDIT_ERROR_XYZ";
    const SENTINEL_BAD_ARG: &str = "SENTINEL_BAD_ARG_VALUE_XYZ";
    const SENTINEL_CURSOR: &str = "SENTINEL_CURSOR_VALUE_XYZ";

    let pds = MockServer::start().await;
    let col = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/v1/traces"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&col)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/logs"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&col)
        .await;

    Mock::given(method("POST"))
        .and(path("/xrpc/com.atproto.server.createSession"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "accessJwt": "SENTINEL_ACCESS_JWT_XYZ",
            "refreshJwt": "SENTINEL_REFRESH_JWT_XYZ",
            "did": SENTINEL_DID,
            "handle": SENTINEL_HANDLE
        })))
        .mount(&pds)
        .await;
    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.feed.getTimeline"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "cursor": SENTINEL_CURSOR,
            "feed": [feed_entry(
                &format!("at://{SENTINEL_DID}/app.bsky.feed.post/1"),
                SENTINEL_HANDLE,
                SENTINEL_DID,
                SENTINEL_TEXT,
                None
            )]
        })))
        .mount(&pds)
        .await;
    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.actor.getProfile"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": SENTINEL_ERR_CODE,
            "message": SENTINEL_ERR_MSG
        })))
        .mount(&pds)
        .await;

    let tmp_off = TempDir::new().unwrap();
    let audit_content = audit_line(
        "2026-01-01T00:00:00Z",
        "block",
        SENTINEL_DID,
        SENTINEL_HANDLE,
        SENTINEL_DETAIL,
        SENTINEL_AUDIT_ERR,
    );
    std::fs::write(tmp_off.path().join("audit.jsonl"), &audit_content).unwrap();

    let pds_uri = pds.uri();
    let col_uri = col.uri();
    let run_session = |tmp: &TempDir, extra: &[(&str, &str)]| -> (Vec<Value>, i32) {
        let mut env = vec![
            ("BSKY_HANDLE", SENTINEL_HANDLE),
            ("BSKY_APP_PASSWORD", SENTINEL_PW),
            ("BSKY_PDS", pds_uri.as_str()),
            (
                "RUST_LOG",
                "trace,rmcp=trace,hyper=trace,reqwest=trace,rsbsky=trace",
            ),
        ];
        env.extend_from_slice(extra);
        let mut proc = McpProc::spawn(tmp, &env);
        let init = proc.initialize();
        let list = proc.request("tools/list", json!({}));
        let tl = proc.call_tool("get_timeline", json!({}));
        let au = proc.call_tool("read_audit_log", json!({}));
        let bad = proc.call_tool("get_profile", json!({ "actor": SENTINEL_BAD_ARG }));
        let bad_cur = proc.call_tool("get_timeline", json!({ "cursor": SENTINEL_CURSOR }));
        let (code, _) = proc.finish_eof();
        (vec![init, list, tl, au, bad, bad_cur], code)
    };

    // Baseline without token: zero export.
    let (off_out, off_code) = run_session(&tmp_off, &[("LOGFIRE_BASE_URL", &col_uri)]);
    assert_eq!(off_code, 0);
    assert_eq!(tool_error_text(&off_out[4]), "PDS request failed (other)");
    assert_eq!(tool_error_text(&off_out[5]), "invalid cursor");
    assert!(col.received_requests().await.unwrap().is_empty());

    // Blank token / send disabled: zero export.
    let tmp_blank = TempDir::new().unwrap();
    let _ = run_session(
        &tmp_blank,
        &[("LOGFIRE_TOKEN", "   "), ("LOGFIRE_BASE_URL", &col_uri)],
    );
    let tmp_no = TempDir::new().unwrap();
    let _ = run_session(
        &tmp_no,
        &[
            ("LOGFIRE_TOKEN", TOKEN),
            ("LOGFIRE_SEND_TO_LOGFIRE", "no"),
            ("LOGFIRE_BASE_URL", &col_uri),
        ],
    );
    assert!(col.received_requests().await.unwrap().is_empty());

    // With token enabled.
    let tmp_on = TempDir::new().unwrap();
    std::fs::write(tmp_on.path().join("audit.jsonl"), &audit_content).unwrap();
    let (on_out, on_code) = run_session(
        &tmp_on,
        &[("LOGFIRE_TOKEN", TOKEN), ("LOGFIRE_BASE_URL", &col_uri)],
    );
    assert_eq!(on_code, 0);
    assert_eq!(on_out, off_out, "telemetry must not alter protocol output");

    let reqs = col.received_requests().await.unwrap();
    if !cfg!(feature = "logfire") {
        assert!(reqs.is_empty(), "logfire feature off must never export");
        return;
    }

    let trace_reqs: Vec<&Request> = reqs
        .iter()
        .filter(|r| r.url.path().ends_with("/v1/traces"))
        .collect();
    assert!(
        !trace_reqs.is_empty(),
        "expected exported spans in /v1/traces"
    );
    for r in &trace_reqs {
        assert_eq!(
            r.headers.get("authorization").and_then(|v| v.to_str().ok()),
            Some(format!("Bearer {TOKEN}").as_str())
        );
    }

    let mut all_bytes = Vec::new();
    for r in &reqs {
        all_bytes.extend_from_slice(&decode_body_bytes(r));
    }
    let payload = String::from_utf8_lossy(&all_bytes);

    for expected in [
        "service.name",
        "rsbsky",
        "command",
        "mcp.session",
        "mcp.tool",
        "xrpc",
        "get_timeline",
        "app.bsky.feed.getTimeline",
    ] {
        assert!(
            payload.contains(expected),
            "missing expected telemetry field/span {expected:?}"
        );
    }

    for secret in [
        TOKEN,
        SENTINEL_PW,
        SENTINEL_HANDLE,
        SENTINEL_DID,
        SENTINEL_TEXT,
        SENTINEL_BIO,
        SENTINEL_ERR_CODE,
        SENTINEL_ERR_MSG,
        SENTINEL_DETAIL,
        SENTINEL_AUDIT_ERR,
        SENTINEL_BAD_ARG,
        SENTINEL_CURSOR,
        "SENTINEL_ACCESS_JWT_XYZ",
        "SENTINEL_REFRESH_JWT_XYZ",
        "127.0.0.1",
        "rmcp::",
        "hyper_util",
        "rustls",
    ] {
        assert!(
            !payload.contains(secret),
            "telemetry leaked forbidden value {secret:?}"
        );
    }

    // Unreachable collector and invalid LOGFIRE_SEND_TO_LOGFIRE leave tools usable and stdout clean.
    let tmp_dead = TempDir::new().unwrap();
    let (dead_out, dead_code) = run_session(
        &tmp_dead,
        &[
            ("LOGFIRE_TOKEN", TOKEN),
            ("LOGFIRE_BASE_URL", "http://127.0.0.1:1"),
        ],
    );
    assert_eq!(dead_code, 0);
    assert_eq!(dead_out[0], off_out[0]);
    assert_eq!(dead_out[2], off_out[2]);

    let tmp_bad_cfg = TempDir::new().unwrap();
    let mut proc = McpProc::spawn(
        &tmp_bad_cfg,
        &[
            ("LOGFIRE_TOKEN", TOKEN),
            ("LOGFIRE_SEND_TO_LOGFIRE", "sometimes"),
            ("LOGFIRE_BASE_URL", &col_uri),
        ],
    );
    let init = proc.initialize();
    assert_eq!(init["result"]["serverInfo"]["name"], "rsbsky");
    let (code, stderr) = proc.finish_eof();
    assert_eq!(code, 0);
    assert!(stderr.contains("warning: logfire disabled"));
}
