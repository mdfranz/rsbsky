//! `state.json`: `{"entries":{"<did>":{"handle":..,"decision":..,"at":..}}}`.
//! Reading has Go's leniency (null entries, missing fields); mutations serialize across
//! processes with an exclusive lock on `<state_path>.lock`, reload on-disk state under
//! the lock, write atomically via a unique temp file + rename (directory 0700, files 0600),
//! and leave in-memory state unchanged when a mutation fails.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

use chrono::{DateTime, FixedOffset, NaiveDate, TimeZone, Timelike, Utc};
use serde::{Deserialize, Serialize};

/// The decision recorded for one account.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Entry {
    pub handle: String,
    pub decision: String,
    #[serde(serialize_with = "serialize_time")]
    pub at: DateTime<FixedOffset>,
}

/// Go's `time.RFC3339Nano`: fractional seconds only when non-zero, trailing zeros trimmed,
/// `Z` for UTC.
pub fn go_time(t: &DateTime<FixedOffset>) -> String {
    let mut s = t.format("%Y-%m-%dT%H:%M:%S").to_string();
    let nanos = t.nanosecond() % 1_000_000_000;
    if nanos > 0 {
        s.push('.');
        s.push_str(format!("{nanos:09}").trim_end_matches('0'));
    }
    if t.offset().local_minus_utc() == 0 {
        s.push('Z');
    } else {
        s.push_str(&t.format("%:z").to_string());
    }
    s
}

fn serialize_time<S: serde::Serializer>(
    t: &DateTime<FixedOffset>,
    s: S,
) -> Result<S::Ok, S::Error> {
    s.serialize_str(&go_time(t))
}

impl Entry {
    /// An entry stamped with the current time.
    pub fn now(handle: &str, decision: &str) -> Entry {
        Entry {
            handle: handle.into(),
            decision: decision.into(),
            at: Utc::now().fixed_offset(),
        }
    }
}

/// Go's zero `time.Time` (0001-01-01T00:00:00Z).
fn zero_time() -> DateTime<FixedOffset> {
    let d = NaiveDate::from_ymd_opt(1, 1, 1)
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap();
    Utc.from_utc_datetime(&d).fixed_offset()
}

impl Default for Entry {
    fn default() -> Self {
        Entry {
            handle: String::new(),
            decision: String::new(),
            at: zero_time(),
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawEntry {
    handle: Option<String>,
    decision: Option<String>,
    at: Option<String>,
}

fn object_or_null(
    v: serde_json::Value,
) -> Result<serde_json::Map<String, serde_json::Value>, StateError> {
    match v {
        serde_json::Value::Object(m) => Ok(m),
        serde_json::Value::Null => Ok(Default::default()),
        other => Err(StateError::Shape(match other {
            serde_json::Value::Array(_) => "array",
            serde_json::Value::String(_) => "string",
            serde_json::Value::Number(_) => "number",
            _ => "bool",
        })),
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StateError {
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Json(#[from] serde_json::Error),
    #[error("json: cannot unmarshal {0} into Go value of type object")]
    Shape(&'static str),
    #[error("parsing time {0:?} as RFC 3339")]
    Time(String),
}

/// Accounts (by DID) mapped to the decision made about them.
#[derive(Debug, Clone)]
pub struct State {
    path: PathBuf,
    pub entries: BTreeMap<String, Entry>,
}

impl State {
    /// An empty state that would save to `path`. Nothing is read or written.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        State {
            path: path.into(),
            entries: BTreeMap::new(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Loads `path`; a missing file is an empty state.
    pub fn load(path: impl Into<PathBuf>) -> Result<Self, StateError> {
        let mut s = State::new(path);
        let bytes = match std::fs::read(&s.path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(s),
            Err(e) => return Err(e.into()),
        };
        // Go accepts `null` anywhere an object is expected and treats it as empty; arrays
        // and scalars are errors (serde would otherwise accept an array for a struct).
        let root: serde_json::Value = serde_json::from_slice(&bytes)?;
        let top = object_or_null(root)?;
        let entries = match top.get("entries").cloned() {
            None | Some(serde_json::Value::Null) => Default::default(),
            Some(v) => object_or_null(v)?,
        };
        for (did, v) in entries {
            let e: RawEntry =
                serde_json::from_value(serde_json::Value::Object(object_or_null(v)?))?;
            let at = match e.at {
                None => zero_time(),
                Some(t) => DateTime::parse_from_rfc3339(&t).map_err(|_| StateError::Time(t))?,
            };
            s.entries.insert(
                did,
                Entry {
                    handle: e.handle.unwrap_or_default(),
                    decision: e.decision.unwrap_or_default(),
                    at,
                },
            );
        }
        Ok(s)
    }

    fn lock_path(&self) -> PathBuf {
        let mut p: OsString = self.path.clone().into_os_string();
        p.push(".lock");
        PathBuf::from(p)
    }

    fn ensure_dir(&self) -> std::io::Result<()> {
        if let Some(dir) = self.path.parent().filter(|d| !d.as_os_str().is_empty()) {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            builder.mode(0o700);
            builder.create(dir)?;
        }
        Ok(())
    }

    /// Writes `self.entries` to a unique temp file in the same directory and renames it
    /// into place. Temp files are removed on write or rename failure.
    fn write(&self) -> std::io::Result<()> {
        #[derive(Serialize)]
        struct File<'a> {
            entries: &'a BTreeMap<String, Entry>,
        }
        let json = serde_json::to_string_pretty(&File {
            entries: &self.entries,
        })
        .map_err(std::io::Error::other)?;
        let dir = self
            .path
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let base = self
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("state.json");
        let pid = std::process::id();
        let (tmp, mut f) = loop {
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let candidate = dir.join(format!(".{base}-{pid}-{seq}"));
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            opts.mode(0o600);
            match opts.open(&candidate) {
                Ok(file) => break (candidate, file),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        };
        let write_res = f
            .write_all(super::audit::go_json(json).as_bytes())
            .and_then(|()| f.flush());
        drop(f);
        if let Err(e) = write_res {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        if let Err(e) = std::fs::rename(&tmp, &self.path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        Ok(())
    }

    /// Serializes a state mutation against other threads and processes using an exclusive
    /// lock on `<state_path>.lock`, reloading on-disk state before applying `change`.
    /// Leaves `self.entries` unchanged if locking, loading, or writing fails.
    fn update(
        &mut self,
        change: impl FnOnce(&mut BTreeMap<String, Entry>) -> bool,
    ) -> std::io::Result<()> {
        self.ensure_dir()?;
        // Keep the lock file in place so every writer locks the same inode, even when
        // state.json is replaced by rename.
        let mut lock_opts = std::fs::OpenOptions::new();
        lock_opts
            .read(true)
            .write(true)
            .create(true)
            .truncate(false);
        #[cfg(unix)]
        lock_opts.mode(0o600);
        let lock = lock_opts
            .open(self.lock_path())
            .map_err(|e| std::io::Error::new(e.kind(), format!("open state lock: {e}")))?;
        lock.lock()
            .map_err(|e| std::io::Error::new(e.kind(), format!("lock state: {e}")))?;
        let mut current = State::load(&self.path).map_err(|e| match e {
            StateError::Io(io) => io,
            other => std::io::Error::other(other.to_string()),
        })?;
        if change(&mut current.entries) {
            current.write()?;
        }
        self.entries = current.entries;
        Ok(())
    }

    /// Records `decision` for `did` as of now.
    pub fn set(&mut self, did: &str, handle: &str, decision: &str) -> std::io::Result<()> {
        self.put(did, Entry::now(handle, decision))
    }

    /// Stores `e` as-is (used to restore a previous decision). Leaves `self.entries`
    /// unchanged if saving fails.
    pub fn put(&mut self, did: &str, e: Entry) -> std::io::Result<()> {
        self.update(|entries| {
            entries.insert(did.to_string(), e);
            true
        })
    }

    /// Forgets the decision for `did`. Leaves `self.entries` unchanged if saving fails.
    pub fn delete(&mut self, did: &str) -> std::io::Result<()> {
        self.update(|entries| entries.remove(did).is_some())
    }

    /// Adds decisions only for accounts without a saved decision; returns how many were
    /// inserted.
    pub fn put_missing(&mut self, batch: BTreeMap<String, Entry>) -> std::io::Result<usize> {
        let mut count = 0;
        self.update(|entries| {
            for (did, e) in batch {
                if let std::collections::btree_map::Entry::Vacant(slot) = entries.entry(did) {
                    slot.insert(e);
                    count += 1;
                }
            }
            count > 0
        })?;
        Ok(count)
    }

    pub fn decision(&self, did: &str) -> &str {
        self.entries.get(did).map_or("", |e| e.decision.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(json: &str) -> Result<State, StateError> {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("state.json");
        std::fs::write(&p, json).unwrap();
        State::load(p)
    }

    #[test]
    fn missing_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            State::load(dir.path().join("none.json"))
                .unwrap()
                .entries
                .is_empty()
        );
    }

    #[test]
    fn lenient_shapes() {
        assert!(load("null").unwrap().entries.is_empty());
        assert!(load("{}").unwrap().entries.is_empty());
        assert!(load(r#"{"entries":null}"#).unwrap().entries.is_empty());
        let s = load(
            r#"{"entries":{"did:a":null,"did:b":{"handle":"b","decision":"kept","at":"2024-05-01T10:00:00.123456789+02:00"},"did:c":{"decision":null}}}"#,
        )
        .unwrap();
        assert_eq!(s.entries["did:a"], Entry::default());
        assert_eq!(s.decision("did:b"), "kept");
        assert_eq!(s.entries["did:b"].at.timestamp_subsec_nanos(), 123_456_789);
        assert_eq!(s.decision("did:c"), "");
        assert_eq!(s.decision("did:zzz"), "");
    }

    #[test]
    fn go_time_formats_like_rfc3339nano() {
        let p = |s: &str| DateTime::parse_from_rfc3339(s).unwrap();
        assert_eq!(go_time(&p("2024-05-01T10:00:00Z")), "2024-05-01T10:00:00Z");
        assert_eq!(
            go_time(&p("2024-05-01T10:00:00.120Z")),
            "2024-05-01T10:00:00.12Z"
        );
        assert_eq!(
            go_time(&p("2024-05-01T10:00:00.123456789+02:00")),
            "2024-05-01T10:00:00.123456789+02:00"
        );
        assert_eq!(
            go_time(&p("2024-05-01T10:00:00-05:30")),
            "2024-05-01T10:00:00-05:30"
        );
        assert_eq!(go_time(&zero_time()), "0001-01-01T00:00:00Z");
    }

    #[test]
    fn save_round_trips_and_preserves_timestamps_and_odd_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a/b/state.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"entries":{"did:n":null,"did:z":{"handle":"z","decision":"kept"},"did:u":{"handle":"ü<&>","decision":"blocked","at":"2024-05-01T10:00:00.5+02:00"}}}"#,
        )
        .unwrap();
        let mut s = State::load(&path).unwrap();
        s.set("did:new", "new.test", "followed").unwrap();
        let again = State::load(&path).unwrap();
        assert_eq!(again.entries, s.entries);
        assert_eq!(again.entries["did:n"], Entry::default());
        assert_eq!(
            go_time(&again.entries["did:z"].at),
            "0001-01-01T00:00:00Z",
            "a missing time round-trips as Go's zero time"
        );
        assert_eq!(
            go_time(&again.entries["did:u"].at),
            "2024-05-01T10:00:00.5+02:00"
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.starts_with("{\n  \"entries\": {\n    \"did:n\""),
            "2-space indent, sorted keys: {text}"
        );
        assert!(text.contains("\\u003c\\u0026\\u003e"), "Go-style escaping");
        let mut names: Vec<String> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec!["state.json", "state.json.lock"],
            "no leftover temp files"
        );
    }

    #[test]
    fn save_creates_private_directory_and_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new/state.json");
        let mut s = State::new(&path);
        s.set("did:a", "a", "kept").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&path), 0o600);
            assert_eq!(mode(&s.lock_path()), 0o600);
            assert_eq!(mode(path.parent().unwrap()), 0o700);
        }
        #[cfg(not(unix))]
        {
            assert!(path.is_file());
            assert!(s.lock_path().is_file());
        }
    }

    #[test]
    fn failed_saves_roll_back_memory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let mut s = State::new(&path);
        s.set("did:a", "a", "kept").unwrap();
        // make the save fail: the lock file path is now a directory
        let lock = dir.path().join("state.json.lock");
        std::fs::remove_file(&lock).unwrap();
        std::fs::create_dir(&lock).unwrap();
        assert!(s.set("did:b", "b", "blocked").is_err());
        assert!(!s.entries.contains_key("did:b"), "new entry rolled back");
        let before = s.entries["did:a"].clone();
        assert!(s.set("did:a", "a", "blocked").is_err());
        assert_eq!(s.entries["did:a"], before, "replaced entry restored");
        assert!(s.delete("did:a").is_err());
        assert_eq!(s.entries["did:a"], before, "deleted entry restored");
        assert!(s.delete("did:missing").is_err() && !s.entries.contains_key("did:missing"));
        std::fs::remove_dir(&lock).unwrap();
        s.delete("did:a").unwrap();
        assert!(State::load(&path).unwrap().entries.is_empty());
    }

    #[test]
    fn interleaved_mutations_merge_without_losing_updates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let mut a = State::new(&path);
        let mut b = State::new(&path);
        a.set("did:a", "a", "kept").unwrap();
        b.set("did:b", "b", "blocked").unwrap();
        a.put(
            "did:b",
            Entry {
                decision: "followed".into(),
                ..Default::default()
            },
        )
        .unwrap();
        b.delete("did:a").unwrap();
        a.set("did:c", "c", "kept").unwrap();
        let mut batch = BTreeMap::new();
        batch.insert(
            "did:b".into(),
            Entry {
                decision: "skipped".into(),
                ..Default::default()
            },
        );
        batch.insert(
            "did:d".into(),
            Entry {
                decision: "skipped".into(),
                ..Default::default()
            },
        );
        let count = b.put_missing(batch).unwrap();
        let got = State::load(&path).unwrap();
        assert_eq!(count, 1);
        assert_eq!(got.entries.len(), 3);
        assert_eq!(got.decision("did:b"), "followed");
        assert_eq!(got.decision("did:c"), "kept");
        assert_eq!(got.decision("did:d"), "skipped");
    }

    #[test]
    fn concurrent_threads_serialize_state_saves() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let p = path.clone();
                std::thread::spawn(move || {
                    let mut s = State::load(&p).unwrap();
                    let did = format!("did:t{i}");
                    for _ in 0..20 {
                        s.set(&did, &did, "kept").unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let got = State::load(&path).unwrap();
        assert_eq!(got.entries.len(), 8);
        for i in 0..8 {
            assert_eq!(got.decision(&format!("did:t{i}")), "kept");
        }
        let mut names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, vec!["state.json", "state.json.lock"]);
    }

    #[test]
    fn concurrent_processes_serialize_state_saves() {
        const WORKER_ENV: &str = "RSBSKY_STATE_TEST_WORKER";
        const PATH_ENV: &str = "RSBSKY_STATE_TEST_PATH";
        if let Ok(did) = std::env::var(WORKER_ENV) {
            let mut s = State::load(std::env::var(PATH_ENV).unwrap()).unwrap();
            for _ in 0..20 {
                s.set(&did, &did, "kept").unwrap();
            }
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let exe = std::env::current_exe().unwrap();
        let dids = ["did:a", "did:b"];
        let handles: Vec<_> = dids
            .into_iter()
            .map(|did| {
                let exe = exe.clone();
                let path = path.clone();
                std::thread::spawn(move || {
                    let out = std::process::Command::new(exe)
                        .args([
                            "--exact",
                            "store::state::tests::concurrent_processes_serialize_state_saves",
                        ])
                        .env(WORKER_ENV, did)
                        .env(PATH_ENV, path)
                        .output()
                        .unwrap();
                    assert!(
                        out.status.success(),
                        "{did} failed:\n{}\n{}",
                        String::from_utf8_lossy(&out.stdout),
                        String::from_utf8_lossy(&out.stderr)
                    );
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let got = State::load(&path).unwrap();
        for did in dids {
            assert_eq!(got.decision(did), "kept", "missing decision for {did}");
        }
        let mut names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, vec!["state.json", "state.json.lock"]);
    }

    #[test]
    fn corrupt_state_blocks_mutations_without_overwriting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let mut s = State::new(&path);
        s.set("did:a", "a", "kept").unwrap();
        let before = s.entries.clone();
        std::fs::write(&path, b"{").unwrap();
        assert!(s.set("did:b", "b", "blocked").is_err());
        assert!(s.put("did:b", Entry::default()).is_err());
        assert!(s.delete("did:a").is_err());
        assert!(
            s.put_missing(BTreeMap::from([("did:b".into(), Entry::default())]))
                .is_err()
        );
        assert_eq!(s.entries, before);
        assert_eq!(std::fs::read(&path).unwrap(), b"{");
    }

    #[test]
    fn malformed() {
        assert!(load("").is_err());
        assert!(load("[]").is_err());
        assert!(load("{").is_err());
        assert!(load(r#"{"entries":{"d":{"at":"yesterday"}}}"#).is_err());
        assert!(load(r#"{"entries":[]}"#).is_err());
    }
}
