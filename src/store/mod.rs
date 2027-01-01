//! Local files written by bskyban: `state.json` (decisions), `audit.jsonl`, and
//! `config.json` (non-secret preferences). Passwords live in [`credentials`].
//! The state and audit formats are shared with the Go tool.

pub mod audit;
pub mod config;
pub mod credentials;
pub mod state;

use std::path::{Path, PathBuf};

pub use audit::{Audit, AuditEvent, Snapshot, read_audit};
pub use config::Config;
pub use state::{Entry, State};

pub const BLOCKED: &str = "blocked";
pub const KEPT: &str = "kept";
pub const FOLLOWED: &str = "followed";
/// Deferred or baselined; hidden unless `--backlog`.
pub const SKIPPED: &str = "skipped";

/// `$XDG_STATE_HOME/bskyban` (only if absolute), else on Windows
/// `%LOCALAPPDATA%\bskyban` (if absolute), `%USERPROFILE%\.local\state\bskyban`, or
/// `$HOME/.local/state/bskyban`; elsewhere `~/.local/state/bskyban`.
pub fn state_dir() -> Result<PathBuf, String> {
    state_dir_from_env(|k| std::env::var_os(k))
}

fn state_dir_from_env(get: impl Fn(&str) -> Option<std::ffi::OsString>) -> Result<PathBuf, String> {
    if let Some(d) = get("XDG_STATE_HOME") {
        let d = PathBuf::from(d);
        if d.is_absolute() {
            return Ok(d.join("bskyban"));
        }
    }
    #[cfg(windows)]
    {
        if let Some(d) = get("LOCALAPPDATA") {
            let d = PathBuf::from(d);
            if d.is_absolute() {
                return Ok(d.join("bskyban"));
            }
        }
        if let Some(h) = get("USERPROFILE").filter(|h| !h.is_empty()) {
            return Ok(Path::new(&h).join(".local").join("state").join("bskyban"));
        }
        if let Some(h) = get("HOME").filter(|h| !h.is_empty()) {
            return Ok(Path::new(&h).join(".local").join("state").join("bskyban"));
        }
        Err("neither LOCALAPPDATA, USERPROFILE, nor HOME is defined".into())
    }
    #[cfg(not(windows))]
    {
        match get("HOME") {
            Some(h) if !h.is_empty() => Ok(Path::new(&h).join(".local/state/bskyban")),
            _ => Err("$HOME is not defined".into()),
        }
    }
}

pub fn default_state_path() -> Result<PathBuf, String> {
    state_dir().map(|d| d.join("state.json"))
}

pub fn default_audit_path() -> Result<PathBuf, String> {
    state_dir().map(|d| d.join("audit.jsonl"))
}

pub fn default_config_path() -> Result<PathBuf, String> {
    state_dir().map(|d| d.join("config.json"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn env_of<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |k| {
            vars.iter()
                .find(|(name, _)| *name == k)
                .map(|(_, val)| OsString::from(val))
        }
    }

    #[test]
    fn state_dir_respects_xdg_and_platform_fallbacks() {
        #[cfg(windows)]
        {
            let xdg = r"C:\xdg\state";
            let local = r"C:\Users\me\AppData\Local";
            let profile = r"C:\Users\me";
            let home = r"C:\home\me";

            assert_eq!(
                state_dir_from_env(env_of(&[
                    ("XDG_STATE_HOME", xdg),
                    ("LOCALAPPDATA", local),
                    ("USERPROFILE", profile),
                ]))
                .unwrap(),
                PathBuf::from(xdg).join("bskyban")
            );
            assert_eq!(
                state_dir_from_env(env_of(&[
                    ("XDG_STATE_HOME", "relative/path"),
                    ("LOCALAPPDATA", local),
                    ("USERPROFILE", profile),
                ]))
                .unwrap(),
                PathBuf::from(local).join("bskyban")
            );
            assert_eq!(
                state_dir_from_env(env_of(&[("USERPROFILE", profile)])).unwrap(),
                PathBuf::from(profile)
                    .join(".local")
                    .join("state")
                    .join("bskyban")
            );
            assert_eq!(
                state_dir_from_env(env_of(&[("HOME", home)])).unwrap(),
                PathBuf::from(home)
                    .join(".local")
                    .join("state")
                    .join("bskyban")
            );
            assert!(state_dir_from_env(env_of(&[])).is_err());
        }
        #[cfg(not(windows))]
        {
            assert_eq!(
                state_dir_from_env(env_of(&[
                    ("XDG_STATE_HOME", "/xdg/state"),
                    ("HOME", "/home/me"),
                ]))
                .unwrap(),
                PathBuf::from("/xdg/state/bskyban")
            );
            assert_eq!(
                state_dir_from_env(env_of(&[
                    ("XDG_STATE_HOME", "relative/path"),
                    ("HOME", "/home/me"),
                ]))
                .unwrap(),
                PathBuf::from("/home/me/.local/state/bskyban")
            );
            assert!(state_dir_from_env(env_of(&[])).is_err());
        }
    }
}
