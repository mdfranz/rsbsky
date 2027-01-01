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
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rsbsky"));
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_remove("BSKYBAN_THEME")
        .env_remove("BSKYBAN_FANCY")
        .env("BSKY_HANDLE", "me.test")
        .env("BSKY_APP_PASSWORD", "pw")
        .env("BSKY_PDS", pds_url)
        .env("BSKYBAN_STATE", &state_path)
        .env("BSKYBAN_AUDIT", &audit_path);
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

#[test]
fn matches_go_baseline() {
    if Command::new("python3").arg("--version").output().is_err() {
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
