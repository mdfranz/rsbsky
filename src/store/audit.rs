//! `audit.jsonl`: an append-only JSON Lines log shared with the Go tool.
//! Field names, order and omission rules follow Go's `AuditEvent` (`omitempty` fields are
//! left out; `source` and `ok` are always written).

use std::io::{Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::bsky::nz;

/// What an account looked like when it was acted on.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Snapshot {
    #[serde(
        rename = "createdAt",
        skip_serializing_if = "String::is_empty",
        deserialize_with = "nz"
    )]
    pub created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub posts: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub followers: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub following: Option<i64>,
    #[serde(deserialize_with = "nz")]
    pub avatar: bool,
    /// First 200 characters.
    #[serde(skip_serializing_if = "String::is_empty", deserialize_with = "nz")]
    pub bio: String,
}

impl Snapshot {
    /// What `p` looked like. `detailed` says whether `p` came from a full profile fetch:
    /// summaries (timeline authors) have no counts, so those are left out rather than
    /// logged as a misleading 0.
    pub fn of(p: &crate::bsky::Profile, detailed: bool) -> Snapshot {
        let bio: String = crate::termtext::collapse_ws(&p.description)
            .chars()
            .take(200)
            .collect();
        Snapshot {
            created_at: p.created_at.clone(),
            posts: detailed.then_some(p.posts_count),
            followers: detailed.then_some(p.followers_count),
            following: detailed.then_some(p.follows_count),
            avatar: !p.avatar.is_empty(),
            bio,
        }
    }
}

/// One line of the audit log.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AuditEvent {
    /// RFC 3339 UTC, filled in by [`Audit::log`] when empty.
    #[serde(deserialize_with = "nz")]
    pub ts: String,
    #[serde(deserialize_with = "nz")]
    pub action: String,
    #[serde(skip_serializing_if = "String::is_empty", deserialize_with = "nz")]
    pub did: String,
    #[serde(skip_serializing_if = "String::is_empty", deserialize_with = "nz")]
    pub handle: String,
    /// cli, tui:review, tui:following, tui:reposts
    #[serde(deserialize_with = "nz")]
    pub source: String,
    #[serde(skip_serializing_if = "String::is_empty", deserialize_with = "nz")]
    pub via: String,
    #[serde(skip_serializing_if = "String::is_empty", deserialize_with = "nz")]
    pub record: String,
    #[serde(skip_serializing_if = "String::is_empty", deserialize_with = "nz")]
    pub prev: String,
    #[serde(skip_serializing_if = "String::is_empty", deserialize_with = "nz")]
    pub detail: String,
    #[serde(
        rename = "dryRun",
        skip_serializing_if = "std::ops::Not::not",
        deserialize_with = "nz"
    )]
    pub dry_run: bool,
    #[serde(deserialize_with = "nz")]
    pub ok: bool,
    #[serde(skip_serializing_if = "String::is_empty", deserialize_with = "nz")]
    pub error: String,
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "nz")]
    pub snapshot: Option<Snapshot>,
}

/// Append-only audit log. Never rewrites or truncates the file.
#[derive(Debug, Clone)]
pub struct Audit {
    path: PathBuf,
}

impl Audit {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Audit { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Appends `e` as one line. The directory is created 0700 and the file 0600.
    pub fn log(&self, mut e: AuditEvent) -> std::io::Result<()> {
        if e.ts.is_empty() {
            e.ts = Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
        }
        let mut line = go_json(serde_json::to_string(&e).map_err(std::io::Error::other)?);
        line.push('\n');
        if let Some(dir) = self.path.parent().filter(|d| !d.as_os_str().is_empty()) {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            builder.mode(0o700);
            builder.create(dir)?;
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.append(true).create(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let mut f = opts.open(&self.path)?;
        f.write_all(line.as_bytes())
    }
}

/// Every event in the log, oldest first. A missing file is an empty log. Blank lines are
/// skipped; a line that is not a JSON object fails the read with its line number.
pub fn read_audit(path: &Path) -> Result<Vec<AuditEvent>, String> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.to_string()),
    };
    let mut out = Vec::new();
    for (i, line) in bytes.split(|b| *b == b'\n').enumerate() {
        let n = i + 1;
        let fail = |e: &dyn std::fmt::Display| format!("{} line {n}: {e}", path.display());
        if line.len() > MAX_LINE {
            return Err(fail(&"bufio.Scanner: token too long"));
        }
        out.extend(parse_line(line).map_err(|e| fail(&e))?);
    }
    Ok(out)
}

const MAX_LINE: usize = 1 << 20;

/// One line of the log; `None` for a blank one.
fn parse_line(line: &[u8]) -> Result<Option<AuditEvent>, String> {
    if line.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(None);
    }
    // Go accepts `null` (a zero event); arrays and scalars are errors, though serde
    // would happily read an array into a struct.
    let v: serde_json::Value = serde_json::from_slice(line).map_err(|e| e.to_string())?;
    match v {
        serde_json::Value::Null => Ok(Some(AuditEvent::default())),
        serde_json::Value::Object(_) => serde_json::from_value(v)
            .map(Some)
            .map_err(|e| e.to_string()),
        _ => Err("json: cannot unmarshal into Go value of type store.AuditEvent".into()),
    }
}

/// The `rsbsky log` filters. Empty fields match everything.
#[derive(Debug, Clone, Default)]
pub struct AuditFilter {
    /// Drops events older than this. One with an unreadable `ts` is kept.
    pub since: Option<DateTime<Utc>>,
    pub action: String,
    /// Part of a handle, or a whole DID; a leading `@` is ignored.
    pub who: String,
}

impl AuditFilter {
    pub fn matches(&self, e: &AuditEvent) -> bool {
        if let (Some(cut), Ok(t)) = (self.since, DateTime::parse_from_rfc3339(&e.ts))
            && t.with_timezone(&Utc) < cut
        {
            return false;
        }
        if !self.action.is_empty() && e.action != self.action {
            return false;
        }
        let who = self.who.trim_start_matches('@');
        who.is_empty() || e.handle.contains(who) || e.did == who
    }
}

/// The fields of an event that may leave the machine: everything but the free-form
/// `detail` and `error`, which can hold text chosen by a PDS.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AuditView {
    pub ts: String,
    pub action: String,
    pub did: String,
    pub handle: String,
    pub source: String,
    pub via: String,
    pub record: String,
    pub prev: String,
    #[serde(rename = "dryRun")]
    pub dry_run: bool,
    pub ok: bool,
    pub snapshot: Option<Snapshot>,
}

impl From<AuditEvent> for AuditView {
    fn from(e: AuditEvent) -> Self {
        AuditView {
            ts: e.ts,
            action: e.action,
            did: e.did,
            handle: e.handle,
            source: e.source,
            via: e.via,
            record: e.record,
            prev: e.prev,
            dry_run: e.dry_run,
            ok: e.ok,
            snapshot: e.snapshot,
        }
    }
}

/// Matching events, newest first.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AuditPage {
    pub events: Vec<AuditView>,
    /// Where older events continue; `None` once the start of the file has been read.
    pub next_cursor: Option<String>,
}

/// Messages are fixed: none carries the path or any of the file's contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AuditReadError {
    #[error("invalid audit cursor")]
    InvalidCursor,
    #[error("the audit cursor no longer matches the log")]
    StaleCursor,
    #[error("the audit log contains a line that is too long")]
    LineTooLong,
    #[error("the audit log contains an invalid line")]
    InvalidLine,
    #[error("the audit log could not be read")]
    Unreadable,
}

impl From<std::io::Error> for AuditReadError {
    fn from(_: std::io::Error) -> Self {
        AuditReadError::Unreadable
    }
}

/// The most of the log one [`read_audit_page`] call scans.
const SCAN_WINDOW: u64 = 2 << 20;
/// How much of the log before a cursor is fingerprinted to notice a replaced file.
const FINGERPRINT: u64 = 64;

/// Reads backward from `cursor` (or the end of the file), returning up to `limit` matches.
/// A page can be empty and still have a cursor. Appends never move a cursor.
pub fn read_audit_page(
    path: &Path,
    cursor: Option<&str>,
    limit: usize,
    filter: &AuditFilter,
) -> Result<AuditPage, AuditReadError> {
    let from = cursor.map(parse_cursor).transpose()?;
    let mut file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return match from {
                Some(_) => Err(AuditReadError::StaleCursor),
                None => Ok(AuditPage::default()),
            };
        }
        Err(e) => return Err(e.into()),
    };
    let len = file.metadata()?.len();
    let end = match from {
        Some((offset, print)) => {
            if offset > len
                || read_range(&mut file, offset - 1, offset)? != b"\n"
                || fingerprint(&mut file, offset)? != print
            {
                return Err(AuditReadError::StaleCursor);
            }
            offset
        }
        None => len,
    };

    let start = end.saturating_sub(SCAN_WINDOW);
    let buf = read_range(&mut file, start, end)?;
    // Only whole lines: skip a head cut off by the window...
    let head = if start == 0 {
        0
    } else {
        match buf.iter().position(|b| *b == b'\n') {
            Some(i) => i + 1,
            None => return Err(AuditReadError::LineTooLong),
        }
    };
    // ...and a tail that is still being appended.
    let mut stop = match buf.iter().rposition(|b| *b == b'\n') {
        Some(i) if i >= head => i + 1,
        _ if start == 0 => 0,
        _ => return Err(AuditReadError::LineTooLong),
    };

    let mut events = Vec::new();
    while stop > head && events.len() < limit.max(1) {
        let body = &buf[head..stop - 1];
        let begin = head + body.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        let line = &buf[begin..stop - 1];
        if line.len() > MAX_LINE {
            return Err(AuditReadError::LineTooLong);
        }
        if let Some(e) = parse_line(line).map_err(|_| AuditReadError::InvalidLine)?
            && filter.matches(&e)
        {
            events.push(AuditView::from(e));
        }
        stop = begin;
    }

    let offset = start + stop as u64;
    let next_cursor = if offset == 0 {
        None
    } else {
        Some(format!("{offset}.{:016x}", fingerprint(&mut file, offset)?))
    };
    Ok(AuditPage {
        events,
        next_cursor,
    })
}

fn parse_cursor(s: &str) -> Result<(u64, u64), AuditReadError> {
    s.split_once('.')
        .and_then(|(offset, print)| {
            Some((offset.parse().ok()?, u64::from_str_radix(print, 16).ok()?))
        })
        .filter(|(offset, _)| *offset > 0)
        .ok_or(AuditReadError::InvalidCursor)
}

fn read_range(file: &mut std::fs::File, start: u64, end: u64) -> std::io::Result<Vec<u8>> {
    let mut buf = vec![0; (end - start) as usize];
    file.seek(SeekFrom::Start(start))?;
    file.read_exact(&mut buf)?;
    Ok(buf)
}

/// FNV-1a of the file's first bytes and of those just before `offset`, both of which an
/// append leaves alone.
fn fingerprint(file: &mut std::fs::File, offset: u64) -> std::io::Result<u64> {
    let mut bytes = read_range(file, 0, offset.min(FINGERPRINT))?;
    bytes.extend(read_range(
        file,
        offset.saturating_sub(FINGERPRINT),
        offset,
    )?);
    Ok(bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x100_0000_01b3)
    }))
}

/// Go's `json.Marshal` escapes these characters even though JSON does not require it.
pub fn go_json(s: String) -> String {
    s.replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn reads_what_it_writes_and_tolerates_gaps() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        assert!(
            read_audit(&path).unwrap().is_empty(),
            "a missing file is an empty log"
        );
        let a = Audit::new(&path);
        let ev = AuditEvent {
            action: "block".into(),
            did: "did:x".into(),
            handle: "x.test".into(),
            source: "tui:following".into(),
            via: "v.test".into(),
            record: "at://r".into(),
            prev: "kept".into(),
            detail: "d".into(),
            dry_run: true,
            ok: true,
            error: "e".into(),
            snapshot: Some(Snapshot {
                created_at: "2024".into(),
                posts: Some(0),
                followers: None,
                following: Some(3),
                avatar: true,
                bio: "b".into(),
            }),
            ..Default::default()
        };
        a.log(ev.clone()).unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"\n  \nnull\n{\"action\":null,\"ok\":null,\"future\":1}\n")
            .unwrap();
        let got = read_audit(&path).unwrap();
        assert_eq!(got.len(), 3);
        assert_eq!(got[0].snapshot, ev.snapshot);
        assert_eq!(
            AuditEvent {
                ts: String::new(),
                ..got[0].clone()
            },
            ev
        );
        assert_eq!(
            got[1],
            AuditEvent::default(),
            "null is a zero event, as in Go"
        );
        assert_eq!(got[2].action, "");
        std::fs::write(&path, "{\"action\":\"a\"}\n[]\n").unwrap();
        let err = read_audit(&path).unwrap_err();
        assert!(err.contains("audit.jsonl line 2:"), "{err}");
        std::fs::write(&path, "{\"action\":\"a\"}\n{oops\n").unwrap();
        assert!(read_audit(&path).unwrap_err().contains("line 2:"));
    }

    #[test]
    fn snapshot_leaves_counts_out_for_summaries() {
        let p = crate::bsky::Profile {
            description: "  hello   there ".into(),
            posts_count: 4,
            avatar: "x".into(),
            ..Default::default()
        };
        let full = Snapshot::of(&p, true);
        assert_eq!(
            (full.posts, full.bio.as_str(), full.avatar),
            (Some(4), "hello there", true)
        );
        let summary = Snapshot::of(&p, false);
        assert!(summary.posts.is_none() && summary.followers.is_none());
        let json = serde_json::to_string(&summary).unwrap();
        assert!(!json.contains("posts") && json.contains("\"avatar\":true"));
        let long = crate::bsky::Profile {
            description: "é".repeat(300),
            ..Default::default()
        };
        assert_eq!(Snapshot::of(&long, false).bio.chars().count(), 200);
    }

    #[test]
    fn writes_go_compatible_lines_with_private_modes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new/dir/audit.jsonl");
        let a = Audit::new(&path);
        a.log(AuditEvent {
            action: "refresh".into(),
            did: "did:me".into(),
            handle: "me.test".into(),
            source: "tui:following".into(),
            detail: "background check".into(),
            error: "boom <&>".into(),
            ..Default::default()
        })
        .unwrap();
        a.log(AuditEvent {
            action: "x".into(),
            source: "cli".into(),
            ok: true,
            ..Default::default()
        })
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        let v: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(v["action"], "refresh");
        assert_eq!(v["ok"], false, "ok is always written");
        assert_eq!(v["error"], "boom <&>");
        assert!(v.get("via").is_none() && v.get("dryRun").is_none() && v.get("snapshot").is_none());
        assert!(
            lines[0].starts_with("{\"ts\":\""),
            "ts comes first: {}",
            lines[0]
        );
        assert!(lines[0].contains("\\u003c"), "Go-style escaping");
        let ts = v["ts"].as_str().unwrap();
        assert!(
            chrono::DateTime::parse_from_rfc3339(ts).is_ok()
                && ts.ends_with('Z')
                && !ts.contains('.')
        );
        #[cfg(unix)]
        {
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                std::fs::metadata(path.parent().unwrap())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
        }
    }

    fn event(n: usize, action: &str) -> String {
        format!(
            "{{\"ts\":\"2026-01-01T00:00:00Z\",\"action\":\"{action}\",\"handle\":\"u{n}.test\",\
             \"detail\":\"SECRET\",\"error\":\"SECRET\"}}\n"
        )
    }

    fn handles(page: &AuditPage) -> Vec<&str> {
        page.events.iter().map(|e| e.handle.as_str()).collect()
    }

    #[test]
    fn pages_backward_and_appends_do_not_move_the_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        let all = AuditFilter::default();
        assert_eq!(
            read_audit_page(&path, None, 2, &all).unwrap(),
            AuditPage::default()
        );
        let mut text: String = (0..5).map(|n| event(n, "block")).collect();
        text.push_str("\n{\"half");
        std::fs::write(&path, &text).unwrap();

        let first = read_audit_page(&path, None, 2, &all).unwrap();
        assert_eq!(handles(&first), ["u4.test", "u3.test"], "newest first");
        assert!(
            !serde_json::to_string(&first.events)
                .unwrap()
                .contains("SECRET")
        );
        let cursor = first.next_cursor.unwrap();

        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(format!("\":1}}\n{}", event(9, "block")).as_bytes())
            .unwrap();
        let second = read_audit_page(&path, Some(&cursor), 2, &all).unwrap();
        assert_eq!(handles(&second), ["u2.test", "u1.test"]);
        let last = read_audit_page(&path, second.next_cursor.as_deref(), 2, &all).unwrap();
        assert_eq!(handles(&last), ["u0.test"]);
        assert_eq!(last.next_cursor, None);
    }

    #[test]
    fn rejects_bad_and_stale_cursors_and_bad_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        let all = AuditFilter::default();
        std::fs::write(&path, event(1, "a") + &event(2, "a")).unwrap();
        let cursor = read_audit_page(&path, None, 1, &all)
            .unwrap()
            .next_cursor
            .unwrap();
        for bad in ["", "x", "12", "0.0", "-1.ff", "5.zz"] {
            assert_eq!(
                read_audit_page(&path, Some(bad), 1, &all),
                Err(AuditReadError::InvalidCursor),
                "{bad:?}"
            );
        }
        let stale = Err(AuditReadError::StaleCursor);
        std::fs::write(&path, event(7, "a") + &event(8, "a")).unwrap();
        assert_eq!(read_audit_page(&path, Some(&cursor), 1, &all), stale);
        std::fs::write(&path, "").unwrap();
        assert_eq!(read_audit_page(&path, Some(&cursor), 1, &all), stale);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(read_audit_page(&path, Some(&cursor), 1, &all), stale);

        std::fs::write(&path, "[]\n").unwrap();
        assert_eq!(
            read_audit_page(&path, None, 1, &all),
            Err(AuditReadError::InvalidLine)
        );
        std::fs::write(&path, "x".repeat(MAX_LINE + 1) + "\n").unwrap();
        assert_eq!(
            read_audit_page(&path, None, 1, &all),
            Err(AuditReadError::LineTooLong)
        );
        std::fs::write(&path, "x".repeat(SCAN_WINDOW as usize + 5) + "\n").unwrap();
        assert_eq!(
            read_audit_page(&path, None, 1, &all),
            Err(AuditReadError::LineTooLong)
        );
    }

    #[test]
    fn a_window_without_matches_still_continues_and_reaches_the_start() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        let mut text = event(0, "keep");
        let mut n = 1;
        while text.len() < SCAN_WINDOW as usize * 3 / 2 {
            text.push_str(&event(n, "block"));
            n += 1;
        }
        std::fs::write(&path, &text).unwrap();
        let keep = AuditFilter {
            action: "keep".into(),
            ..Default::default()
        };
        let mut cursor = None;
        let mut found = Vec::new();
        let mut calls = 0;
        loop {
            let page = read_audit_page(&path, cursor.as_deref(), 10, &keep).unwrap();
            calls += 1;
            found.extend(page.events.into_iter().map(|e| e.handle));
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
            assert!(found.is_empty() && calls < 10);
        }
        assert_eq!((found, calls), (vec!["u0.test".to_string()], 2));
    }

    #[test]
    fn filter_matches_like_rsbsky_log() {
        let e = AuditEvent {
            ts: "2026-01-02T00:00:00Z".into(),
            action: "block".into(),
            handle: "alice.test".into(),
            did: "did:a".into(),
            ..Default::default()
        };
        let f = |since: Option<&str>, action: &str, who: &str| AuditFilter {
            since: since.map(|s| s.parse().unwrap()),
            action: action.into(),
            who: who.into(),
        };
        assert!(f(None, "", "").matches(&e));
        assert!(f(Some("2026-01-01T00:00:00Z"), "block", "@alice").matches(&e));
        assert!(f(None, "", "did:a").matches(&e));
        assert!(!f(Some("2026-01-03T00:00:00Z"), "", "").matches(&e));
        assert!(!f(None, "keep", "").matches(&e));
        assert!(!f(None, "", "did:").matches(&e));
    }
}
