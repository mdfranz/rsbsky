//! Logfire telemetry against a fake OTLP collector (scripts/telemetry_check.py): inert without
//! a token, exports spans with one, never leaks credentials or identities, never changes a
//! command's output, flushes pending spans on panic unwind within a bounded budget, and never
//! hangs or draws on the TUI when the collector is unreachable.

#[cfg(unix)]
#[test]
fn logfire_export_is_opt_in_private_and_harmless() {
    use std::process::Command;

    if !Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        eprintln!("python3 not found; skipping");
        return;
    }
    let root = env!("CARGO_MANIFEST_DIR");
    let mut cmd = Command::new("python3");
    cmd.arg(format!("{root}/scripts/telemetry_check.py"))
        .args(["--bin", env!("CARGO_BIN_EXE_rsbsky")]);
    if !cfg!(feature = "logfire") {
        cmd.arg("--disabled");
    }
    let out = cmd.output().expect("run telemetry_check.py");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "telemetry checks failed:\n{text}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(feature = "logfire")]
#[tokio::test]
async fn drop_guard_flushes_spans_on_panic_and_bounds_stalled_collector() {
    use std::process::Command;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use std::time::{Duration, Instant};
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const WORKER_ENV: &str = "RSBSKY_TELEMETRY_DROP_TEST_WORKER";
    const TOKEN: &str = "pylf_v1_us_DROPGUARDTEST0123456789";
    const PANIC_MARKER: &str = "SECRET_PANIC_PAYLOAD_DO_NOT_EXPORT";

    if std::env::var_os(WORKER_ENV).is_some() {
        let _telemetry = rsbsky::telemetry::Telemetry::init();
        let span = tracing::info_span!("panic_drop_guard", logfire.msg = "panic drop guard test");
        let _entered = span.enter();
        panic!("simulated panic: {PANIC_MARKER}");
    }

    let exe = std::env::current_exe().expect("current_exe");

    // 1. Live fake OTLP collector receives the span closed during panic unwind.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/traces"))
        .and(header("authorization", format!("Bearer {TOKEN}")))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/x-protobuf")
                .set_body_bytes(Vec::new()),
        )
        .mount(&server)
        .await;

    let out = Command::new(&exe)
        .args([
            "--exact",
            "drop_guard_flushes_spans_on_panic_and_bounds_stalled_collector",
        ])
        .env(WORKER_ENV, "1")
        .env("LOGFIRE_TOKEN", TOKEN)
        .env("LOGFIRE_BASE_URL", server.uri())
        .output()
        .expect("spawn panic worker");
    assert!(
        !out.status.success(),
        "worker was expected to panic and exit non-zero"
    );

    let reqs = server.received_requests().await.expect("received_requests");
    assert!(
        reqs.iter().all(|r| !r.url.path().ends_with("/v1/logs")),
        "panic handler must be disabled so no /v1/logs export is sent; got {:?}",
        reqs.iter().map(|r| r.url.path()).collect::<Vec<_>>()
    );
    let trace_reqs: Vec<_> = reqs
        .iter()
        .filter(|r| r.url.path().ends_with("/v1/traces"))
        .collect();
    assert!(
        !trace_reqs.is_empty(),
        "expected /v1/traces export during panic unwind; got {} requests",
        reqs.len()
    );
    assert!(
        trace_reqs.iter().any(|r| !r.body.is_empty()),
        "expected non-empty trace export body"
    );
    let decode_body = |r: &wiremock::Request| -> Option<Vec<u8>> {
        let gzip = r
            .headers
            .get("content-encoding")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.eq_ignore_ascii_case("gzip"));
        if !gzip {
            return Some(r.body.clone());
        }
        use std::io::Write;
        let mut child = Command::new("gzip")
            .arg("-dc")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .ok()?;
        child.stdin.take()?.write_all(&r.body).ok()?;
        let out = child.wait_with_output().ok()?;
        out.status.success().then_some(out.stdout)
    };
    let decoded: Vec<Vec<u8>> = reqs.iter().filter_map(decode_body).collect();
    assert!(
        !decoded.is_empty(),
        "expected at least one decodable export body"
    );
    assert!(
        decoded.iter().any(|b| b
            .windows(b"panic_drop_guard".len())
            .any(|w| w == b"panic_drop_guard")),
        "expected exported trace body to contain panic_drop_guard span name"
    );
    assert!(
        decoded.iter().all(|b| !b
            .windows(PANIC_MARKER.len())
            .any(|w| w == PANIC_MARKER.as_bytes())),
        "panic marker must never be exported"
    );

    // 2. Stalled collector that accepts TCP connections and never replies must not hang unwind.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind stalled collector");
    let addr = listener.local_addr().expect("local_addr");
    listener.set_nonblocking(true).expect("set_nonblocking");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let handle = std::thread::spawn(move || {
        let mut held = Vec::new();
        while !stop_bg.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _)) => held.push(stream),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let start = Instant::now();
    let stalled = Command::new(&exe)
        .args([
            "--exact",
            "drop_guard_flushes_spans_on_panic_and_bounds_stalled_collector",
        ])
        .env(WORKER_ENV, "1")
        .env("LOGFIRE_TOKEN", TOKEN)
        .env("LOGFIRE_BASE_URL", format!("http://{addr}"))
        .output()
        .expect("spawn stalled panic worker");
    let elapsed = start.elapsed();
    stop.store(true, Ordering::Relaxed);
    let _ = handle.join();

    assert!(
        !stalled.status.success(),
        "stalled worker was expected to panic and exit non-zero"
    );
    assert!(
        elapsed < Duration::from_secs(8),
        "panic unwind against stalled collector took {elapsed:?}, expected bounded flush"
    );
}

#[cfg(not(feature = "logfire"))]
#[test]
fn drop_guard_is_inert_without_logfire_feature() {
    let res = std::panic::catch_unwind(|| {
        let t = rsbsky::telemetry::Telemetry::init();
        assert!(!t.active());
        let _t = t;
        panic!("simulated panic without logfire feature");
    });
    assert!(res.is_err());
}
