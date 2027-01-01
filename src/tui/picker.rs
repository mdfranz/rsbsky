//! The link picker (`o` / Enter) and opening links and images in the browser.

use std::process::{Command, Stdio};

use super::render::post_link;
use crate::bsky::{FeedItem, post_url};
use crate::termtext::{find_mentions, find_urls};

/// One link the picker offers for the selected post.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickLink {
    /// What the picker shows.
    pub label: String,
    pub url: String,
}

/// Everything in `it` worth opening, in a fixed order: the post on bsky.app, its link card,
/// URLs in its text, the quoted post, mentioned accounts, then the author's profile.
/// Duplicates are dropped.
pub fn post_links(it: &FeedItem) -> Vec<PickLink> {
    let mut out: Vec<PickLink> = Vec::new();
    let mut add = |label: String, url: String| {
        if !url.is_empty() && !out.iter().any(|l| l.url == url) {
            out.push(PickLink { label, url });
        }
    };
    let p = &it.post;
    if !it.uri.is_empty() {
        add("post on bsky.app".into(), post_link(it));
    }
    if let Some(c) = &p.link {
        let label = if c.title.is_empty() { &c.uri } else { &c.title };
        add(format!("↗ {label}"), c.uri.clone());
    }
    for u in find_urls(&p.text) {
        // Go trims "https://" and then "http://" in sequence, once each
        let label = u.strip_prefix("https://").unwrap_or(&u);
        let label = label.strip_prefix("http://").unwrap_or(label).to_string();
        add(label, u);
    }
    if !p.quote_uri.is_empty() {
        let who = match p.quote.split_once(':') {
            Some((h, _)) if h.starts_with('@') => format!("{h}'s quoted post"),
            _ => "quoted post".to_string(),
        };
        add(who, post_url(&p.quote_uri));
    }
    for m in find_mentions(&p.text) {
        add(format!("@{m}"), format!("https://bsky.app/profile/{m}"));
    }
    if !it.author.handle.is_empty() {
        let h = &it.author.handle;
        add(
            format!("@{h}'s profile"),
            format!("https://bsky.app/profile/{h}"),
        );
    }
    out
}

/// Splits a command line string into whitespace-separated tokens, respecting double quotes.
#[cfg(any(target_os = "windows", test))]
fn split_windows_args(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut has_token = false;
    for ch in s.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                has_token = true;
            }
            c if c.is_ascii_whitespace() && !in_quotes => {
                if has_token {
                    out.push(std::mem::take(&mut cur));
                    has_token = false;
                }
            }
            c => {
                cur.push(c);
                has_token = true;
            }
        }
    }
    if has_token {
        out.push(cur);
    }
    out
}

#[cfg(any(target_os = "windows", test))]
fn find_windows_exe_boundary(entry: &str) -> Option<usize> {
    let lower = entry.to_ascii_lowercase();
    let mut best: Option<usize> = None;
    for ext in [".exe", ".cmd", ".bat", ".com"] {
        let mut search_from = 0;
        while let Some(pos) = lower[search_from..].find(ext) {
            let end = search_from + pos + ext.len();
            let at_boundary = entry[end..]
                .chars()
                .next()
                .is_none_or(|c| c.is_ascii_whitespace());
            if at_boundary && best.is_none_or(|b| end < b) {
                best = Some(end);
                break;
            }
            search_from += pos + 1;
        }
    }
    best
}

#[cfg(any(target_os = "windows", test))]
fn is_windows_drive_or_unc(s: &str) -> bool {
    let bytes = s.as_bytes();
    (bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/'))
        || s.starts_with("\\\\")
}

/// Parses a Windows `$BROWSER` value (entries separated by `;` so drive letters like `C:\`
/// are preserved). Handles quoted executables and unquoted paths containing spaces.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn parse_windows_browser(browser: &str) -> Option<(String, Vec<String>)> {
    for raw in browser.split(';') {
        let entry = raw.trim();
        if entry.is_empty() {
            continue;
        }
        if let Some(after_open) = entry.strip_prefix('"')
            && let Some(close) = after_open.find('"')
        {
            let prog = after_open[..close].to_string();
            let args = split_windows_args(&after_open[close + 1..]);
            if !prog.is_empty() {
                return Some((prog, args));
            }
            continue;
        }
        if let Some(end) = find_windows_exe_boundary(entry) {
            let prog = entry[..end].trim().to_string();
            let args = split_windows_args(&entry[end..]);
            if !prog.is_empty() {
                return Some((prog, args));
            }
        }
        if is_windows_drive_or_unc(entry) && !entry.contains("%s") {
            let mut flag_split = None;
            let bytes = entry.as_bytes();
            for i in 1..bytes.len() {
                if bytes[i] == b'-' && bytes[i - 1].is_ascii_whitespace() {
                    flag_split = Some(i);
                    break;
                }
            }
            if let Some(i) = flag_split {
                let prog = entry[..i].trim().to_string();
                let args = split_windows_args(&entry[i..]);
                return Some((prog, args));
            }
            return Some((entry.to_string(), Vec::new()));
        }
        let mut fields = split_windows_args(entry);
        if let Some(prog) = (!fields.is_empty()).then(|| fields.remove(0)) {
            return Some((prog, fields));
        }
    }
    None
}

fn build_browser_cmd(prog: String, mut args: Vec<String>, url: &str) -> Command {
    let mut placed = false;
    for a in &mut args {
        if a.contains("%s") {
            *a = a.replace("%s", url);
            placed = true;
        }
    }
    if !placed {
        args.push(url.to_string());
    }
    let mut c = Command::new(prog);
    c.args(args);
    c
}

/// How to open `url`: `$BROWSER` when set (the first of its colon-separated commands on Unix,
/// or semicolon-separated commands on Windows preserving drive letters and spaces; `%s` marks
/// where the URL goes), otherwise `open` on macOS, `rundll32 url.dll,FileProtocolHandler` on
/// Windows, and `xdg-open` elsewhere.
pub fn browser_command(browser: &str, url: &str) -> Command {
    #[cfg(target_os = "windows")]
    if let Some((prog, args)) = parse_windows_browser(browser) {
        return build_browser_cmd(prog, args, url);
    }
    #[cfg(not(target_os = "windows"))]
    for b in browser.split(':') {
        let mut fields = b.split_whitespace();
        let Some(prog) = fields.next() else { continue };
        let args: Vec<String> = fields.map(String::from).collect();
        return build_browser_cmd(prog.to_string(), args, url);
    }
    #[cfg(target_os = "macos")]
    {
        let mut c = Command::new("open");
        c.arg(url);
        c
    }
    #[cfg(target_os = "windows")]
    {
        let mut c = Command::new("rundll32");
        c.arg("url.dll,FileProtocolHandler").arg(url);
        c
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let mut c = Command::new("xdg-open");
        c.arg(url);
        c
    }
}

/// Opens `url` without waiting for the browser, preferring `$BROWSER` over
/// `fallback_browser` and the platform default. The launcher's stdio is detached so it
/// cannot scribble over the TUI, and it is reaped on a background thread.
pub fn open_url_with(url: &str, fallback_browser: Option<&str>) -> std::io::Result<()> {
    let env_browser = std::env::var("BROWSER").unwrap_or_default();
    let browser = if env_browser.trim().is_empty() {
        fallback_browser.unwrap_or("")
    } else {
        env_browser.as_str()
    };
    let mut cmd = browser_command(browser, url);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = cmd.spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// Opens `url` without waiting for the browser. The launcher's stdio is detached so it
/// cannot scribble over the TUI, and it is reaped on a background thread.
pub fn open_url(url: &str) -> std::io::Result<()> {
    open_url_with(url, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bsky::{LinkCard, Profile};

    fn item() -> FeedItem {
        let mut it = FeedItem {
            uri: "at://did:a/app.bsky.feed.post/3k".into(),
            author: Profile {
                did: "did:a".into(),
                handle: "a.test".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        it.post.text =
            "see https://example.com/x. and https://example.com/x again, cc @bob.test @a.test"
                .into();
        it.post.link = Some(LinkCard {
            uri: "https://card.example/z".into(),
            title: "Card".into(),
        });
        it.post.quote = "@q.test: quoted".into();
        it.post.quote_uri = "at://did:q/app.bsky.feed.post/9".into();
        it
    }

    #[test]
    fn links_in_fixed_order_without_duplicates() {
        let got: Vec<(String, String)> = post_links(&item())
            .into_iter()
            .map(|l| (l.label, l.url))
            .collect();
        let want = [
            (
                "post on bsky.app",
                "https://bsky.app/profile/a.test/post/3k",
            ),
            ("↗ Card", "https://card.example/z"),
            ("example.com/x", "https://example.com/x"),
            (
                "@q.test's quoted post",
                "https://bsky.app/profile/did:q/post/9",
            ),
            ("@bob.test", "https://bsky.app/profile/bob.test"),
            ("@a.test", "https://bsky.app/profile/a.test"),
        ];
        assert_eq!(got, want.map(|(a, b)| (a.to_string(), b.to_string())));
        // the author's profile URL equals the @a.test mention's, so it is listed once
        assert!(!got.iter().any(|(l, _)| l == "@a.test's profile"));
    }

    #[test]
    fn card_without_title_uses_its_url_and_unknown_quote_author_is_generic() {
        let mut it = item();
        it.post.link = Some(LinkCard {
            uri: "https://c.example".into(),
            title: String::new(),
        });
        it.post.quote = "no colon".into();
        let links = post_links(&it);
        assert_eq!(links[1].label, "↗ https://c.example");
        assert!(links.iter().any(|l| l.label == "quoted post"));
        assert!(post_links(&FeedItem::default()).is_empty());
    }

    fn argv(c: &Command) -> Vec<String> {
        std::iter::once(c.get_program())
            .chain(c.get_args())
            .map(|s| s.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn browser_env_wins_and_percent_s_marks_the_url() {
        assert_eq!(
            argv(&browser_command("firefox", "http://u")),
            ["firefox", "http://u"]
        );
        assert_eq!(
            argv(&browser_command("my-open --new %s --flag", "http://u")),
            ["my-open", "--new", "http://u", "--flag"]
        );
        #[cfg(not(target_os = "windows"))]
        assert_eq!(
            argv(&browser_command(":  :first-real:second", "http://u")),
            ["first-real", "http://u"]
        );
        let default = argv(&browser_command("", "http://u"));
        #[cfg(target_os = "windows")]
        assert_eq!(
            default,
            ["rundll32", "url.dll,FileProtocolHandler", "http://u"]
        );
        #[cfg(not(target_os = "windows"))]
        {
            assert_eq!(default[1], "http://u");
            assert!(default[0] == "xdg-open" || default[0] == "open");
        }
    }

    #[test]
    fn windows_browser_preserves_drive_letters_spaces_and_quotes() {
        let p = |s: &str| parse_windows_browser(s).unwrap();
        assert_eq!(
            p(r"C:\Program Files\Mozilla Firefox\firefox.exe"),
            (
                r"C:\Program Files\Mozilla Firefox\firefox.exe".to_string(),
                Vec::<String>::new()
            )
        );
        assert_eq!(
            p(r"C:\Program Files\Mozilla Firefox\firefox.exe --new-tab %s --private"),
            (
                r"C:\Program Files\Mozilla Firefox\firefox.exe".to_string(),
                vec!["--new-tab", "%s", "--private"]
                    .into_iter()
                    .map(String::from)
                    .collect::<Vec<_>>()
            )
        );
        assert_eq!(
            p(r#""C:\Program Files\Mozilla Firefox\firefox.exe" --new-tab %s"#),
            (
                r"C:\Program Files\Mozilla Firefox\firefox.exe".to_string(),
                vec!["--new-tab", "%s"]
                    .into_iter()
                    .map(String::from)
                    .collect::<Vec<_>>()
            )
        );
        assert_eq!(
            p(r#""C:\Program Files\App\open.exe" "--profile=My Profile" %s"#),
            (
                r"C:\Program Files\App\open.exe".to_string(),
                vec!["--profile=My Profile", "%s"]
                    .into_iter()
                    .map(String::from)
                    .collect::<Vec<_>>()
            )
        );
        assert_eq!(
            p(r";  ;C:\Program Files\Mozilla Firefox\firefox.exe;D:\Other\chrome.exe"),
            (
                r"C:\Program Files\Mozilla Firefox\firefox.exe".to_string(),
                Vec::<String>::new()
            )
        );
        assert_eq!(p("firefox"), ("firefox".to_string(), Vec::<String>::new()));
        assert_eq!(
            p("my-open --new %s --flag"),
            (
                "my-open".to_string(),
                vec!["--new", "%s", "--flag"]
                    .into_iter()
                    .map(String::from)
                    .collect::<Vec<_>>()
            )
        );
        #[cfg(target_os = "windows")]
        assert_eq!(
            argv(&browser_command(
                r"C:\Program Files\Mozilla Firefox\firefox.exe --new-tab %s",
                "https://bsky.app"
            )),
            [
                r"C:\Program Files\Mozilla Firefox\firefox.exe",
                "--new-tab",
                "https://bsky.app"
            ]
        );
    }
}
