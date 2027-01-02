//! Runs the executable compatibility matrix (scripts/compat.py) against the built binary,
//! comparing it with the golden outputs captured from the Go bskyban baseline.

use std::process::{Command, Output, Stdio};

use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn run_cli(pds_url: &str, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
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
        let _keep = dir;
        cmd.output().expect("run rsbsky")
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

// `scripts/compat.py` checks POSIX file modes and Unix PTYs.
#[cfg(unix)]
#[test]
fn matches_go_baseline() {
    if !Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        eprintln!("python3 not found; skipping compatibility matrix");
        return;
    }
    let root = env!("CARGO_MANIFEST_DIR");
    let out = Command::new("python3")
        .arg(format!("{root}/scripts/compat.py"))
        .args(["check", "--bin", env!("CARGO_BIN_EXE_rsbsky")])
        .output()
        .expect("run compat.py");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "compatibility matrix failed:\n{text}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    eprintln!("{text}");
}

#[tokio::test]
async fn review_without_terminal_logs_in_and_reports_tty_error() {
    let server = MockServer::start().await;
    mock_login(&server, 2).await;
    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.graph.getFollowers"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"followers": []})))
        .expect(0)
        .mount(&server)
        .await;

    for args in [
        &["review"][..],
        &["review", "--since", "5", "--backlog"][..],
    ] {
        let out = run_cli(&server.uri(), args, &[]).await;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "args={args:?} stderr={stderr}");
        assert!(stdout.is_empty(), "args={args:?} stdout={stdout}");
        assert!(
            stderr.contains("error: the review view needs a terminal (use list for plain output)"),
            "args={args:?} stderr={stderr}"
        );
        assert!(
            !stderr.contains("not yet implemented"),
            "args={args:?} stderr={stderr}"
        );
    }
}

#[tokio::test]
async fn review_theme_precedence_and_flag_validation() {
    let server = MockServer::start().await;
    mock_login(&server, 1).await;

    // Valid --theme overrides invalid BSKYBAN_THEME and reaches the TTY check after login.
    let out = run_cli(
        &server.uri(),
        &["review", "--theme", "DrAcUlA"],
        &[("BSKYBAN_THEME", "nope")],
    )
    .await;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stderr={stderr}");
    assert!(
        stderr.contains("error: the review view needs a terminal (use list for plain output)"),
        "stderr={stderr}"
    );

    // Invalid --theme overrides valid BSKYBAN_THEME and fails with exit 2 before login.
    let out = run_cli(
        &server.uri(),
        &["review", "--theme", "nope"],
        &[("BSKYBAN_THEME", "dark")],
    )
    .await;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "stderr={stderr}");
    assert!(stderr.contains("unknown theme"), "stderr={stderr}");

    // Invalid BSKYBAN_THEME with no --theme fails with exit 2 before login.
    let out = run_cli(&server.uri(), &["review"], &[("BSKYBAN_THEME", "nope")]).await;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "stderr={stderr}");
    assert!(stderr.contains("unknown theme"), "stderr={stderr}");

    // Invalid --since fails with exit 2 before login.
    let out = run_cli(&server.uri(), &["review", "--since", "nope"], &[]).await;
    assert_eq!(out.status.code(), Some(2));
}

#[tokio::test]
async fn posts_without_terminal_logs_in_and_reports_tty_error() {
    let server = MockServer::start().await;
    mock_login(&server, 2).await;
    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.feed.getAuthorFeed"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"feed": []})))
        .expect(0)
        .mount(&server)
        .await;

    for args in [&["posts"][..], &["posts", "--refresh", "0", "--boring"][..]] {
        let out = run_cli(&server.uri(), args, &[]).await;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "args={args:?} stderr={stderr}");
        assert!(stdout.is_empty(), "args={args:?} stdout={stdout}");
        assert!(
            stderr.contains("error: the posts view needs a terminal (use --list for plain output)"),
            "args={args:?} stderr={stderr}"
        );
        assert!(
            !stderr.contains("not yet implemented"),
            "args={args:?} stderr={stderr}"
        );
    }
}

#[tokio::test]
async fn posts_theme_precedence_and_flag_validation() {
    let server = MockServer::start().await;
    mock_login(&server, 1).await;

    // Valid --theme overrides invalid BSKYBAN_THEME and reaches the TTY check after login.
    let out = run_cli(
        &server.uri(),
        &["posts", "--theme", "DrAcUlA"],
        &[("BSKYBAN_THEME", "nope")],
    )
    .await;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stderr={stderr}");
    assert!(
        stderr.contains("error: the posts view needs a terminal (use --list for plain output)"),
        "stderr={stderr}"
    );

    // Invalid --theme overrides valid BSKYBAN_THEME and fails with exit 2 before login.
    let out = run_cli(
        &server.uri(),
        &["posts", "--theme", "nope"],
        &[("BSKYBAN_THEME", "dark")],
    )
    .await;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "stderr={stderr}");
    assert!(stderr.contains("unknown theme"), "stderr={stderr}");

    // Invalid BSKYBAN_THEME with no --theme fails with exit 2 before login.
    let out = run_cli(&server.uri(), &["posts"], &[("BSKYBAN_THEME", "nope")]).await;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "stderr={stderr}");
    assert!(stderr.contains("unknown theme"), "stderr={stderr}");
}

#[tokio::test]
async fn feed_pages_and_backlog_without_terminal() {
    let server = MockServer::start().await;
    mock_login(&server, 1).await;

    let out = run_cli(&server.uri(), &["feed", "--pages", "2", "--backlog"], &[]).await;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stderr={stderr}");
    assert!(
        stderr.contains("error: the feed view needs a terminal (use --list for plain output)"),
        "stderr={stderr}"
    );
}

async fn run_cli_stdin(
    pds_url: &str,
    args: &[&str],
    stdin_data: &str,
    extra_env: &[(&str, &str)],
) -> (Output, Vec<serde_json::Value>) {
    use std::io::Write;

    let dir = tempfile::tempdir().unwrap();
    let state_path = dir.path().join("state.json");
    let audit_path = dir.path().join("audit.jsonl");
    let config_path = dir.path().join("config.json");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rsbsky"));
    cmd.args(args)
        .stdin(Stdio::piped())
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
    let data = stdin_data.to_string();
    tokio::task::spawn_blocking(move || {
        let mut child = cmd.spawn().expect("spawn rsbsky");
        if let Some(mut sin) = child.stdin.take() {
            let _ = sin.write_all(data.as_bytes());
        }
        let out = child.wait_with_output().expect("wait rsbsky");
        let events = std::fs::read_to_string(&audit_path)
            .unwrap_or_default()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        drop(dir);
        (out, events)
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn posts_list_and_json_paginate_skip_reposts_and_ignore_bad_theme_env() {
    let server = MockServer::start().await;
    mock_login(&server, 3).await;
    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.feed.getAuthorFeed"))
        .and(wiremock::matchers::query_param("actor", "did:me"))
        .and(wiremock::matchers::query_param(
            "filter",
            "posts_with_replies",
        ))
        .and(wiremock::matchers::query_param_is_missing("cursor"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "cursor": "p2",
            "feed": [
                {"post": {"uri": "at://did:me/app.bsky.feed.post/rk1", "cid": "c1",
                          "author": {"did": "did:me", "handle": "me.test"},
                          "record": {"text": "first post", "createdAt": "2026-01-02T00:00:00Z"}}},
                {"post": {"uri": "at://did:other/app.bsky.feed.post/rp", "cid": "crp",
                          "author": {"did": "did:other", "handle": "other.test"},
                          "record": {"text": "reposted", "createdAt": "2026-01-02T00:00:00Z"}},
                 "reason": {"$type": "app.bsky.feed.defs#reasonRepost",
                            "by": {"did": "did:me", "handle": "me.test"},
                            "indexedAt": "2026-01-02T01:00:00Z"}}
            ]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.feed.getAuthorFeed"))
        .and(wiremock::matchers::query_param("cursor", "p2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "feed": [
                {"post": {"uri": "at://did:me/app.bsky.feed.post/rk2", "cid": "c2",
                          "author": {"did": "did:me", "handle": "me.test"},
                          "record": {"text": "second post", "createdAt": "2026-01-01T00:00:00Z"}}}
            ]
        })))
        .mount(&server)
        .await;

    let (out, _) = run_cli_stdin(
        &server.uri(),
        &["posts", "--json", "-n", "2"],
        "",
        &[("BSKYBAN_THEME", "nope")],
    )
    .await;
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rows: Vec<serde_json::Value> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["rkey"], "rk1");
    assert_eq!(rows[0]["text"], "first post");
    assert_eq!(rows[1]["rkey"], "rk2");

    let (out, _) = run_cli_stdin(
        &server.uri(),
        &["posts", "--list", "-n", "2"],
        "",
        &[("BSKYBAN_THEME", "nope")],
    )
    .await;
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("rk1")
            && stdout.contains("first post")
            && stdout.contains("rk2")
            && !stdout.contains("reposted"),
        "{stdout}"
    );

    // Plain `posts` without a terminal reports the TTY error instead of a stub.
    let (out, _) = run_cli_stdin(&server.uri(), &["posts"], "", &[]).await;
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("error: the posts view needs a terminal (use --list for plain output)")
    );
}

#[tokio::test]
async fn post_command_publishes_with_utf8_facets_supports_dry_run_and_stdin_and_validates_length() {
    let server = MockServer::start().await;
    mock_login(&server, 5).await;
    Mock::given(method("POST"))
        .and(path("/xrpc/com.atproto.repo.createRecord"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"uri": "at://did:me/app.bsky.feed.post/new1"})),
        )
        .mount(&server)
        .await;

    // Normal post with multibyte UTF-8 text and link facet.
    let (out, evs) = run_cli_stdin(
        &server.uri(),
        &["post", "héllo", "https://example.com/a,"],
        "",
        &[],
    )
    .await;
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "posted https://bsky.app/profile/did:me/post/new1\n"
    );
    assert_eq!(evs.len(), 1);
    assert_eq!(
        (
            evs[0]["action"].as_str(),
            evs[0]["ok"].as_bool(),
            evs[0]["record"].as_str()
        ),
        (
            Some("post"),
            Some(true),
            Some("at://did:me/app.bsky.feed.post/new1")
        )
    );

    // Dry run with ZWJ family emoji counts 1 grapheme cluster.
    let (out, evs) = run_cli_stdin(&server.uri(), &["post", "--dry-run", "👨‍👩‍👧‍👦 ok"], "", &[]).await;
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "[dry-run] would post (4 characters):\n👨‍👩‍👧‍👦 ok\n"
    );
    assert_eq!(evs[0]["dryRun"], true);

    // Stdin `-` publishes trimmed content.
    let (out, evs) = run_cli_stdin(&server.uri(), &["post", "-"], "  from stdin  \n", &[]).await;
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(evs[0]["detail"], "from stdin");

    // Empty stdin is usage exit 2.
    let (out, _) = run_cli_stdin(&server.uri(), &["post", "-"], "   \n", &[]).await;
    assert_eq!(out.status.code(), Some(2));

    // Over-length post rejected before calling createRecord.
    let too_long = "x".repeat(301);
    let (out, _) = run_cli_stdin(&server.uri(), &["post", &too_long], "", &[]).await;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("301 characters"));

    // Only 2 createRecord calls happened (normal + stdin).
    let reqs = server.received_requests().await.unwrap();
    let creates: Vec<serde_json::Value> = reqs
        .into_iter()
        .filter(|r| r.url.path().ends_with("createRecord"))
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    assert_eq!(creates.len(), 2);
    let text = creates[0]["record"]["text"].as_str().unwrap();
    let f = &creates[0]["record"]["facets"][0];
    let s = f["index"]["byteStart"].as_u64().unwrap() as usize;
    let e = f["index"]["byteEnd"].as_u64().unwrap() as usize;
    assert_eq!(&text[s..e], "https://example.com/a");
    assert_eq!(creates[1]["record"]["text"], "from stdin");
}

#[tokio::test]
async fn delete_post_resolves_uri_url_rkey_stdin_dry_run_and_rejects_others_posts() {
    let server = MockServer::start().await;
    mock_login(&server, 3).await;
    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.actor.getProfile"))
        .and(wiremock::matchers::query_param("actor", "me.test"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"did": "did:me", "handle": "me.test"})),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/xrpc/com.atproto.repo.deleteRecord"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&server)
        .await;

    // Delete via bare rkey, at:// URI, bsky.app handle URL, and stdin `-`.
    let (out, evs) = run_cli_stdin(
        &server.uri(),
        &[
            "delete-post",
            "rk1",
            "at://did:me/app.bsky.feed.post/rk2",
            "https://bsky.app/profile/me.test/post/rk3",
            "-",
        ],
        "rk4 extra\n",
        &[],
    )
    .await;
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(evs.len(), 4);
    assert!(
        evs.iter()
            .all(|e| e["action"] == "delete-post" && e["ok"] == true)
    );

    // Dry-run does not send deleteRecord.
    let (out, evs) =
        run_cli_stdin(&server.uri(), &["delete-post", "--dry-run", "rk5"], "", &[]).await;
    assert_eq!(out.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&out.stdout)
            .contains("[dry-run] would delete post https://bsky.app/profile/did:me/post/rk5")
    );
    assert_eq!(evs[0]["dryRun"], true);

    // Rejects another account's post and audits failure.
    let (out, evs) = run_cli_stdin(
        &server.uri(),
        &["delete-post", "at://did:other/app.bsky.feed.post/rk9"],
        "",
        &[],
    )
    .await;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("that post isn't yours"));
    assert_eq!(evs[0]["ok"], false);

    let deletes: Vec<serde_json::Value> = server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.url.path().ends_with("deleteRecord"))
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    assert_eq!(
        deletes
            .iter()
            .map(|d| d["rkey"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["rk1", "rk2", "rk3", "rk4"]
    );
}

#[tokio::test]
async fn like_and_unlike_handle_normal_dry_run_already_liked_and_not_liked() {
    let server = MockServer::start().await;
    mock_login(&server, 4).await;
    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.feed.getPosts"))
        .and(wiremock::matchers::query_param(
            "uris",
            "at://did:x/app.bsky.feed.post/unliked",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "posts": [{"uri": "at://did:x/app.bsky.feed.post/unliked", "cid": "c1", "viewer": {}}]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.feed.getPosts"))
        .and(wiremock::matchers::query_param("uris", "at://did:x/app.bsky.feed.post/liked"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "posts": [{"uri": "at://did:x/app.bsky.feed.post/liked", "cid": "c2", "viewer": {"like": "at://did:me/app.bsky.feed.like/l2"}}]
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/xrpc/com.atproto.repo.createRecord"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"uri": "at://did:me/app.bsky.feed.like/l1"})),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/xrpc/com.atproto.repo.deleteRecord"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&server)
        .await;

    let (out, evs) = run_cli_stdin(
        &server.uri(),
        &[
            "like",
            "at://did:x/app.bsky.feed.post/unliked",
            "at://did:x/app.bsky.feed.post/liked",
        ],
        "",
        &[],
    )
    .await;
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("like https://bsky.app/profile/did:x/post/unliked"));
    assert!(stdout.contains("already liked https://bsky.app/profile/did:x/post/liked"));
    assert_eq!(evs[0]["record"], "at://did:me/app.bsky.feed.like/l1");
    assert_eq!(evs[1]["detail"], "already liked");

    let (out, evs) = run_cli_stdin(
        &server.uri(),
        &["like", "--dry-run", "at://did:x/app.bsky.feed.post/unliked"],
        "",
        &[],
    )
    .await;
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stdout).contains("[dry-run] would like"));
    assert_eq!(evs[0]["dryRun"], true);

    let (out, evs) = run_cli_stdin(
        &server.uri(),
        &[
            "unlike",
            "at://did:x/app.bsky.feed.post/liked",
            "at://did:x/app.bsky.feed.post/unliked",
        ],
        "",
        &[],
    )
    .await;
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("unlike https://bsky.app/profile/did:x/post/liked"));
    assert!(stdout.contains("you haven't liked https://bsky.app/profile/did:x/post/unliked"));
    assert_eq!(evs[0]["record"], "at://did:me/app.bsky.feed.like/l2");
    assert_eq!(evs[1]["detail"], "not liked");

    let (out, evs) = run_cli_stdin(
        &server.uri(),
        &["unlike", "--dry-run", "at://did:x/app.bsky.feed.post/liked"],
        "",
        &[],
    )
    .await;
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stdout).contains("[dry-run] would unlike"));
    assert_eq!(evs[0]["dryRun"], true);
}

#[tokio::test]
async fn posts_list_follows_cursor_past_repost_only_first_page() {
    let server = MockServer::start().await;
    mock_login(&server, 1).await;
    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.feed.getAuthorFeed"))
        .and(wiremock::matchers::query_param("actor", "did:me"))
        .and(wiremock::matchers::query_param("limit", "1"))
        .and(wiremock::matchers::query_param(
            "filter",
            "posts_with_replies",
        ))
        .and(wiremock::matchers::query_param_is_missing("cursor"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "cursor": "p2",
            "feed": [
                {"post": {"uri": "at://did:other/app.bsky.feed.post/rp", "cid": "crp",
                          "author": {"did": "did:other", "handle": "other.test"},
                          "record": {"text": "reposted", "createdAt": "2026-01-02T00:00:00Z"}},
                 "reason": {"$type": "app.bsky.feed.defs#reasonRepost",
                            "by": {"did": "did:me", "handle": "me.test"},
                            "indexedAt": "2026-01-02T01:00:00Z"}}
            ]
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.feed.getAuthorFeed"))
        .and(wiremock::matchers::query_param("actor", "did:me"))
        .and(wiremock::matchers::query_param("limit", "1"))
        .and(wiremock::matchers::query_param("cursor", "p2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "feed": [
                {"post": {"uri": "at://did:me/app.bsky.feed.post/rk_after_repost", "cid": "c1",
                          "author": {"did": "did:me", "handle": "me.test"},
                          "record": {"text": "after repost", "createdAt": "2026-01-01T00:00:00Z"}}}
            ]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let (out, _) = run_cli_stdin(&server.uri(), &["posts", "--json", "-n", "1"], "", &[]).await;
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rows: Vec<serde_json::Value> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["rkey"], "rk_after_repost");
    assert_eq!(rows[0]["text"], "after repost");
}

#[tokio::test]
async fn config_command_and_precedence_work_end_to_end() {
    use std::io::Write;

    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("config.json");
    let state_path = dir.path().join("state.json");
    let audit_path = dir.path().join("audit.jsonl");
    let handle = format!("cfg-test-{}.test", std::process::id());

    struct Cleanup {
        cfg_path: std::path::PathBuf,
    }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = Command::new(env!("CARGO_BIN_EXE_rsbsky"))
                .args(["config", "clear"])
                .env("BSKYBAN_CONFIG", &self.cfg_path)
                .output();
        }
    }
    let _cleanup = Cleanup {
        cfg_path: cfg_path.clone(),
    };

    let run_cfg = |args: &[&str], stdin_data: &str, extra_env: &[(&str, &str)]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rsbsky"));
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env_remove("BSKY_HANDLE")
            .env_remove("BSKY_APP_PASSWORD")
            .env_remove("BSKY_PDS")
            .env_remove("BSKYBAN_THEME")
            .env_remove("BSKYBAN_BORING")
            .env_remove("BSKYBAN_MOTION")
            .env("BSKYBAN_CONFIG", &cfg_path)
            .env("BSKYBAN_STATE", &state_path)
            .env("BSKYBAN_AUDIT", &audit_path);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn rsbsky");
        if !stdin_data.is_empty()
            && let Some(mut sin) = child.stdin.take()
        {
            let _ = sin.write_all(stdin_data.as_bytes());
        }
        child.wait_with_output().expect("wait rsbsky")
    };

    let out = run_cfg(&["config", "path"], "", &[]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        cfg_path.display().to_string()
    );

    let out = run_cfg(
        &[
            "config",
            "set",
            "--handle",
            &handle,
            "--pds",
            &server.uri(),
            "--theme",
            "dracula",
            "--boring",
            "true",
            "--motion",
            "false",
        ],
        "",
        &[],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(cfg_path.is_file());

    // Env overrides config theme before login.
    let out = run_cfg(&["feed"], "", &[("BSKYBAN_THEME", "nope")]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown theme"));

    #[cfg(windows)]
    {
        Mock::given(method("POST"))
            .and(path("/xrpc/com.atproto.server.createSession"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "accessJwt": "TOKEN",
                "did": "did:cfg",
                "handle": handle
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/xrpc/app.bsky.feed.getAuthorFeed"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "feed": [{
                    "post": {
                        "uri": "at://did:cfg/app.bsky.feed.post/p1",
                        "cid": "c1",
                        "author": {"did": "did:cfg", "handle": handle},
                        "record": {"text": "via cred mgr", "createdAt": "2026-01-01T00:00:00Z"}
                    }
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let out = run_cfg(&["config", "set", "--password-stdin"], "test-pw\n", &[]);
        assert_eq!(
            out.status.code(),
            Some(0),
            "stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let out = run_cfg(&["config", "show"], "", &[]);
        assert_eq!(out.status.code(), Some(0));
        let shown = String::from_utf8_lossy(&out.stdout);
        assert!(shown.contains(&handle), "{shown}");
        assert!(shown.contains("dracula"), "{shown}");
        assert!(
            shown.contains("stored (Windows Credential Manager)"),
            "{shown}"
        );
        assert!(!shown.contains("test-pw"), "password must never be printed");

        let out = run_cfg(&["posts", "--json", "-n", "1"], "", &[]);
        assert_eq!(
            out.status.code(),
            Some(0),
            "stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("via cred mgr"));

        // Overriding BSKY_PDS to a different server must NOT send the saved credential there.
        let other_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/xrpc/com.atproto.server.createSession"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(0)
            .mount(&other_server)
            .await;
        let out = run_cfg(
            &["posts", "--json", "-n", "1"],
            "",
            &[("BSKY_PDS", &other_server.uri())],
        );
        assert_eq!(
            out.status.code(),
            Some(1),
            "stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stderr)
                .contains("BSKY_HANDLE and BSKY_APP_PASSWORD must be set")
        );
        assert!(other_server.received_requests().await.unwrap().is_empty());
    }

    let out = run_cfg(&["config", "clear"], "", &[]);
    assert_eq!(out.status.code(), Some(0));
    assert!(!cfg_path.exists());
}

#[cfg(windows)]
#[test]
fn config_set_validation_and_save_failure_do_not_mutate_credentials() {
    use std::io::Write;

    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("config.json");
    let cfg_dir = dir.path().join("config-is-a-dir");
    std::fs::create_dir(&cfg_dir).unwrap();
    let handle = format!("cfg-validate-{}.test", std::process::id());
    let pds = "https://pds.validation.example";

    struct Cleanup {
        handle: String,
        pds: String,
    }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = rsbsky::store::credentials::delete_password(&self.handle, &self.pds);
        }
    }
    let _cleanup = Cleanup {
        handle: handle.clone(),
        pds: pds.to_string(),
    };
    let _ = rsbsky::store::credentials::delete_password(&handle, pds);

    let run_set = |cfg: &std::path::Path, args: &[&str], stdin_data: &str| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rsbsky"));
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("BSKYBAN_CONFIG", cfg);
        let mut child = cmd.spawn().expect("spawn rsbsky");
        if let Some(mut sin) = child.stdin.take() {
            let _ = sin.write_all(stdin_data.as_bytes());
        }
        child.wait_with_output().expect("wait rsbsky")
    };

    // Invalid theme alongside --password-stdin must fail before touching Credential Manager.
    let out = run_set(
        &cfg_path,
        &[
            "config",
            "set",
            "--handle",
            &handle,
            "--pds",
            pds,
            "--theme",
            "nope",
            "--password-stdin",
        ],
        "should-not-save\n",
    );
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(
        rsbsky::store::credentials::get_password(&handle, pds).unwrap(),
        None
    );
    assert!(!cfg_path.exists());

    // Save failure (config path is an existing directory) must not touch Credential Manager.
    let out = run_set(
        &cfg_dir,
        &[
            "config",
            "set",
            "--handle",
            &handle,
            "--pds",
            pds,
            "--password-stdin",
        ],
        "should-not-save\n",
    );
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        rsbsky::store::credentials::get_password(&handle, pds).unwrap(),
        None
    );
}
