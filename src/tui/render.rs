//! Drawing the Following view into a ratatui buffer.
//!
//! The layout follows the Go view: a title row, a blank row, the list, a blank row, then
//! the error / status / key-hint rows pinned to the bottom. Hyperlink targets are not put
//! in the buffer: [`render`] returns them as [`LinkRegion`]s and the link pass in
//! `links.rs` wraps those cells in OSC 8 after each draw.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::detail::PLine;
use super::feed::{FeedApp, LIST_INDENT as INDENT, Now, TabId};
use crate::bsky::{self, FeedItem};
use crate::termtext::{collapse_ws, human_age, sanitize, truncate_width, width};
use unicode_segmentation::UnicodeSegmentation;

/// A run of cells that should be a hyperlink.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkRegion {
    pub x: u16,
    pub y: u16,
    /// Width in cells.
    pub len: u16,
    pub url: String,
}

/// How long ago `s` (RFC 3339) was, or `?`.
pub fn age_of(s: &str, now: Now) -> String {
    chrono::DateTime::parse_from_rfc3339(s)
        .map(|t| human_age(now.wall.signed_duration_since(t)))
        .unwrap_or_else(|_| "?".into())
}

/// The post's page on bsky.app.
pub fn post_link(it: &FeedItem) -> String {
    if it.author.handle.is_empty() {
        return bsky::post_url(&it.uri);
    }
    let rkey = it.uri.rsplit('/').next().unwrap_or("");
    format!(
        "https://bsky.app/profile/{}/post/{}",
        it.author.handle, rkey
    )
}

struct Row {
    line: Line<'static>,
    /// Column, width and target of the age link.
    link: Option<(u16, u16, String)>,
    /// Fill the whole row with the selection style.
    selected: bool,
}

pub(super) struct HeaderTag {
    text: String,
    style: Style,
    context: bool,
    written: bool,
    heart: bool,
}

pub(super) struct HeaderLayout {
    pub age: String,
    pub gw: usize,
    pub gutter: &'static str,
    pub name_part: String,
    pub handle_part: String,
    pub line1_tags: Vec<HeaderTag>,
    pub ctx_tags: Vec<HeaderTag>,
    pub split_ctx: bool,
    pub like_pulse: Option<ratatui::style::Color>,
    pub fresh: bool,
    pub fresh_style: Style,
}

fn span(text: impl Into<String>, style: Style) -> Span<'static> {
    Span::styled(text.into(), style)
}

fn pad(s: &str, n: usize) -> String {
    format!("{s}{}", " ".repeat(n.saturating_sub(width(s))))
}

const APP_TITLE: &str = "🦀 rsbsky 🦋";

impl FeedApp {
    /// Computes the list-view header layout for item `i` at width `w`.
    pub(super) fn header_layout(&self, i: usize, w: i64, now: Now) -> HeaderLayout {
        let th = &self.theme;
        let it = &self.items[i];
        let mut age = age_of(&it.post.created_at, now);
        if !it.by.is_empty() && !it.reposted_at.is_empty() {
            // when it reached your timeline; the post's own age becomes a tag
            age = age_of(&it.reposted_at, now);
        }
        let threaded = self.in_thread(i);
        let (gutter, gw) = if threaded { ("    ", 4) } else { ("", 0) };
        let name = if it.author.display_name.is_empty() {
            &it.author.handle
        } else {
            &it.author.display_name
        };
        let who = format!("{} (@{})", name, it.author.handle);

        let heading_plain = th.heading_style().remove_modifier(Modifier::BOLD);
        let mut tags: Vec<HeaderTag> = Vec::new();
        if !it.by.is_empty() {
            tags.push(HeaderTag {
                text: format!("↻ reposted by @{}", it.by),
                style: th.accent_style(),
                context: true,
                written: false,
                heart: false,
            });
            let posted = age_of(&it.post.created_at, now);
            if !it.reposted_at.is_empty() && posted != age {
                tags.push(HeaderTag {
                    text: format!("· written {posted} ago"),
                    style: heading_plain.add_modifier(Modifier::ITALIC),
                    context: true,
                    written: true,
                    heart: false,
                });
            }
        }
        if it.post.reply {
            let text = if it.post.parent_handle.is_empty() {
                "reply".into()
            } else {
                format!("↳ replying to @{}", it.post.parent_handle)
            };
            tags.push(HeaderTag {
                text,
                style: th.dim_style(),
                context: true,
                written: false,
                heart: false,
            });
        }
        let like_pulse = self.like_pulse_color(&it.uri, now);
        if !it.like.is_empty() {
            let heart_style = like_pulse.map_or_else(
                || th.err_style(),
                |c| Style::new().fg(c).add_modifier(Modifier::BOLD),
            );
            tags.push(HeaderTag {
                text: "♥".into(),
                style: heart_style,
                context: false,
                written: false,
                heart: true,
            });
        }
        let key = it.key();
        let fresh = self.is_fresh(&key, now);
        let fresh_style = Style::new().add_modifier(Modifier::BOLD).patch(
            self.fresh_color(&key, now)
                .map_or_else(Style::new, |c| Style::new().fg(c)),
        );
        if fresh {
            tags.push(HeaderTag {
                text: "new".into(),
                style: fresh_style,
                context: false,
                written: false,
                heart: false,
            });
        }
        if let Some((text, style)) = self.decision_tag(&it.author.did, th) {
            tags.push(HeaderTag {
                text: text.into(),
                style,
                context: false,
                written: false,
                heart: false,
            });
        }
        let join_width = |items: &[&HeaderTag]| -> usize {
            items
                .iter()
                .enumerate()
                .map(|(idx, t)| usize::from(idx > 0) + width(&t.text))
                .sum()
        };
        let has_ctx = tags.iter().any(|t| t.context);
        let all_refs: Vec<&HeaderTag> = tags.iter().collect();
        let status_refs: Vec<&HeaderTag> = tags.iter().filter(|t| !t.context).collect();
        let prefix_w = 2 + gw as i64 + 5 + 1;
        let all_tail_w = if all_refs.is_empty() {
            0
        } else {
            1 + join_width(&all_refs) as i64
        };
        // Split repost/reply context onto a second indented line when keeping it inline would
        // truncate the author name/handle.
        let split_ctx = has_ctx && prefix_w + width(&who) as i64 + all_tail_w > w;
        let line1_tail_w = if split_ctx {
            if status_refs.is_empty() {
                0
            } else {
                1 + join_width(&status_refs) as i64
            }
        } else {
            all_tail_w
        };
        let who_room = (w - prefix_w - line1_tail_w).max(10) as usize;
        let who = truncate_width(&who, who_room);
        let (name_part, handle_part) = match who.strip_prefix(&format!("{name} (@")) {
            Some(_) => (who[..name.len()].to_string(), who[name.len()..].to_string()),
            None => (who.clone(), String::new()),
        };

        let (line1_tags, ctx_tags) = if split_ctx {
            tags.into_iter().partition(|t| !t.context)
        } else {
            (tags, Vec::new())
        };

        HeaderLayout {
            age,
            gw,
            gutter,
            name_part,
            handle_part,
            line1_tags,
            ctx_tags,
            split_ctx,
            like_pulse,
            fresh,
            fresh_style,
        }
    }

    /// Renders timeline item `i` at width `w`: header, text, quote, blank separator.
    fn item_rows(&self, i: usize, w: i64, now: Now) -> Vec<Row> {
        let th = &self.theme;
        let it = &self.items[i];
        let hdr = self.header_layout(i, w, now);
        let heading_plain = th.heading_style().remove_modifier(Modifier::BOLD);

        let bw = FeedApp::list_body_width(w, hdr.gw);
        let meta_w = (w - 2 - hdr.gw as i64 - INDENT.len() as i64).max(1) as usize;
        let mut body = self.body_lines(it, bw);
        let no_text = body.text.is_empty() && body.extras.is_empty() && body.quote.is_empty();
        if no_text {
            body.text = vec!["(no text)".into()];
        }
        let link = (!it.uri.is_empty())
            .then(|| (2 + hdr.gw as u16, width(&hdr.age) as u16, post_link(it)));
        let age_padded = pad(&hdr.age, 5);
        let mut rows = Vec::new();

        let fit_ctx = |ctx: &[HeaderTag], max_w: usize| -> Vec<(String, Style, bool)> {
            let mut out = Vec::new();
            let mut rem = max_w;
            for (idx, t) in ctx.iter().enumerate() {
                if idx > 0 {
                    if rem == 0 {
                        break;
                    }
                    rem -= 1;
                }
                if rem == 0 {
                    break;
                }
                let tw = width(&t.text);
                if tw <= rem {
                    out.push((t.text.clone(), t.style, t.written));
                    rem -= tw;
                } else {
                    out.push((truncate_width(&t.text, rem), t.style, t.written));
                    break;
                }
            }
            out
        };

        if i == self.cur {
            let sel = th.sel_style();
            let selected_detail = if th.sel_fg.is_none() && th.sel_bg.is_some() {
                th.heading.map_or(sel, |c| sel.fg(c))
            } else {
                sel
            };
            let mut spans = vec![
                span(format!("▸ {}{age_padded} ", hdr.gutter), sel),
                span(hdr.name_part, sel.add_modifier(Modifier::BOLD)),
                span(hdr.handle_part, selected_detail),
            ];
            for t in &hdr.line1_tags {
                let style = if t.written {
                    selected_detail.add_modifier(Modifier::ITALIC)
                } else if t.heart {
                    hdr.like_pulse
                        .map_or(sel, |c| sel.fg(c).add_modifier(Modifier::BOLD))
                } else {
                    sel
                };
                spans.push(span(" ", sel));
                spans.push(span(t.text.clone(), style));
            }
            rows.push(Row {
                line: Line::from(spans),
                link,
                selected: true,
            });
            if hdr.split_ctx {
                let mut ctx_spans = vec![span(format!("  {}{INDENT}", hdr.gutter), sel)];
                for (idx, (text, _, written)) in
                    fit_ctx(&hdr.ctx_tags, meta_w).into_iter().enumerate()
                {
                    if idx > 0 {
                        ctx_spans.push(span(" ", sel));
                    }
                    let style = if written {
                        selected_detail.add_modifier(Modifier::ITALIC)
                    } else {
                        selected_detail
                    };
                    ctx_spans.push(span(text, style));
                }
                rows.push(Row {
                    line: Line::from(ctx_spans),
                    link: None,
                    selected: true,
                });
            }
            for l in &body.text {
                rows.push(Row {
                    line: Line::from(span(format!("  {}{INDENT}{l}", hdr.gutter), sel)),
                    link: None,
                    selected: true,
                });
            }
            for l in &body.extras {
                rows.push(Row {
                    line: Line::from(vec![
                        span(format!("  {}{INDENT}", hdr.gutter), sel),
                        span(l.clone(), sel.add_modifier(Modifier::ITALIC)),
                    ]),
                    link: None,
                    selected: true,
                });
            }
            for l in &body.quote {
                rows.push(Row {
                    line: Line::from(span(format!("  {}{INDENT}▎ {l}", hdr.gutter), sel)),
                    link: None,
                    selected: true,
                });
            }
        } else {
            let mut lead = vec![
                if hdr.fresh {
                    span("┃", hdr.fresh_style)
                } else {
                    span(" ", Style::new())
                },
                span(" ", Style::new()),
            ];
            lead.push(span(hdr.gutter, Style::new()));
            let mut header = lead.clone();
            header.push(span(age_padded, th.dim_style()));
            header.push(span(" ", Style::new()));
            header.push(span(hdr.name_part, th.title()));
            header.push(span(hdr.handle_part, heading_plain));
            for t in &hdr.line1_tags {
                header.push(span(" ", Style::new()));
                header.push(span(t.text.clone(), t.style));
            }
            rows.push(Row {
                line: Line::from(header),
                link,
                selected: false,
            });
            if hdr.split_ctx {
                let mut ctx_spans = lead.clone();
                ctx_spans.push(span(INDENT, Style::new()));
                for (idx, (text, style, _)) in
                    fit_ctx(&hdr.ctx_tags, meta_w).into_iter().enumerate()
                {
                    if idx > 0 {
                        ctx_spans.push(span(" ", Style::new()));
                    }
                    ctx_spans.push(span(text, style));
                }
                rows.push(Row {
                    line: Line::from(ctx_spans),
                    link: None,
                    selected: false,
                });
            }
            let body_style = if no_text { th.dim_style() } else { th.base() };
            for l in &body.text {
                let mut spans = lead.clone();
                spans.push(span(format!("{INDENT}{l}"), body_style));
                rows.push(Row {
                    line: Line::from(spans),
                    link: None,
                    selected: false,
                });
            }
            for l in &body.extras {
                let mut spans = lead.clone();
                spans.push(span(INDENT, Style::new()));
                spans.push(span(l.clone(), th.attach_style()));
                rows.push(Row {
                    line: Line::from(spans),
                    link: None,
                    selected: false,
                });
            }
            for l in &body.quote {
                let mut spans = lead.clone();
                spans.push(span(INDENT, Style::new()));
                spans.push(span("▎ ", th.accent_style()));
                spans.push(span(l.clone(), th.dim_style()));
                rows.push(Row {
                    line: Line::from(spans),
                    link: None,
                    selected: false,
                });
            }
        }
        rows.push(Row {
            line: Line::default(),
            link: None,
            selected: false,
        });
        rows
    }

    fn tab_bar(&self) -> Line<'static> {
        let th = &self.theme;
        if let Some(b) = &self.follows {
            let spans = vec![
                span(APP_TITLE, th.title()),
                span("   ", Style::new()),
                span(
                    format!("Accounts followed by @{}", sanitize(&b.actor.handle)),
                    th.heading_style(),
                ),
            ];
            return Line::from(spans);
        }
        if self.tabs.len() == 1 {
            let mut spans = vec![span(format!("{APP_TITLE} {}", self.title), th.title())];
            if !self.new_posts.is_empty() {
                spans.push(span(format!(" (+{} new)", self.new_posts.len()), th.base()));
            }
            if self.refresh_err.is_some() {
                spans.push(span("   ⚠ refresh failed", th.warn_style()));
            }
            return Line::from(spans);
        }
        let mut spans = vec![span(APP_TITLE, th.title())];
        for (i, &t) in self.tabs.iter().enumerate() {
            spans.push(span("   ", Style::new()));
            let label = match t {
                TabId::Following => {
                    let mut s = "Following".to_string();
                    if !self.new_posts.is_empty() {
                        s.push_str(&format!(" (+{} new)", self.new_posts.len()));
                    }
                    s
                }
                TabId::Candidates if !self.loading => {
                    format!("{} ({})", self.cand_label, self.list.len())
                }
                TabId::Candidates => self.cand_label.to_string(),
            };
            let style = if i == self.tab {
                th.heading_style().add_modifier(Modifier::UNDERLINED)
            } else {
                th.dim_style()
            };
            spans.push(span(label, style));
        }
        if self.refresh_err.is_some() {
            spans.push(span("   ⚠ refresh failed", th.warn_style()));
        }
        Line::from(spans)
    }
}

/// Draws the whole view into `buf` (whose area is the terminal) and returns the hyperlinks.
pub fn render(app: &FeedApp, buf: &mut Buffer, now: Now) -> Vec<LinkRegion> {
    let area = buf.area;
    let th = &app.theme;
    buf.set_style(area, th.base());
    let mut links = Vec::new();
    let rl = if app.composing {
        Vec::new()
    } else {
        app.right_lines(now)
    };

    let title = app.tab_bar();
    buf.set_line(area.x, area.y, &title, area.width);
    // the commit sits at the right edge, and gives way to the title on narrow terminals
    let commit_width = width(app.commit);
    if commit_width > 0 && title.width() + 2 + commit_width <= area.width as usize {
        let x = area.right() - commit_width as u16;
        buf.set_string(x, area.y, app.commit, th.dim_style());
    }

    // bottom block: error, one of loading-more / status, then the hints
    let mut bottom: Vec<Line<'static>> = Vec::new();
    if let Some(e) = &app.err {
        bottom.push(Line::from(span(
            format!("error: {}", sanitize(e)),
            th.err_style(),
        )));
    }
    if app.busy && app.composing {
        bottom.push(Line::from(span(
            format!("{} posting…", app.spinner()),
            th.base(),
        )));
    } else if app.busy {
        bottom.push(Line::from(span(
            format!("{} working…", app.spinner()),
            th.base(),
        )));
    } else if app.more_busy {
        bottom.push(Line::from(span("loading more…", th.dim_style())));
    } else if let Some(links) = &app.picking {
        let limit = links
            .len()
            .min((app.height as usize).saturating_sub(4).clamp(1, 5));
        let start = (app.pick_index + 1).saturating_sub(limit);
        bottom.push(Line::from(span("open:", th.warn_style())));
        for (i, l) in links.iter().enumerate().skip(start).take(limit) {
            let label = truncate_width(
                &sanitize(&l.label),
                (app.width as usize).saturating_sub(2).max(1),
            );
            if i == app.pick_index {
                bottom.push(Line::from(span(format!("▸ {label}"), th.sel_style())));
            } else {
                bottom.push(Line::from(span(format!("  {label}"), Style::new())));
            }
        }
    } else if app.status_visible(now) && !app.composing {
        let style = if app.status_dimmed(now) {
            th.dim_style()
        } else {
            th.warn_style()
        };
        bottom.push(Line::from(span(app.status.clone(), style)));
    }
    for h in app.hint_lines() {
        bottom.push(Line::from(span(h, th.dim_style())));
    }
    let room = (area.height as usize)
        .saturating_sub(bottom.len() + 1)
        .max(1); // one blank row above the footer
    let content_top = 2usize;
    let content_rows = room.saturating_sub(content_top);

    let mut y = content_top;
    let put = |buf: &mut Buffer, y: usize, line: &Line<'static>| {
        if y < content_top + content_rows {
            buf.set_line(area.x, area.y + y as u16, line, area.width);
        }
    };
    if app.composing {
        draw_compose(app, buf, area, content_top, content_rows);
    } else if let Some(b) = &app.follows {
        if b.accounts.is_empty() {
            if b.loading {
                put(
                    buf,
                    y,
                    &Line::from(span(format!("{} loading…", app.spinner()), th.base())),
                );
            } else if b.loaded {
                put(
                    buf,
                    y,
                    &Line::from(span("No accounts found.", th.dim_style())),
                );
            }
        } else {
            let mut pos = format!("{} of {}", b.selected + 1, b.accounts.len());
            if !b.cursor.is_empty() {
                pos.push('+');
            }
            draw_panels(
                app,
                &pos,
                &rl,
                buf,
                area,
                content_top,
                content_rows,
                now,
                &mut links,
            );
        }
    } else if app.active() == TabId::Candidates {
        if app.loading {
            put(
                buf,
                y,
                &Line::from(span(format!("{} loading…", app.spinner()), th.base())),
            );
        } else if app.idx >= app.list.len() {
            put(
                buf,
                y,
                &Line::from(vec![
                    span("All caught up — nothing new.", th.ok_style()),
                    span(" (← to go back)", th.base()),
                ]),
            );
        } else {
            let pos = format!("{} of {}", app.idx + 1, app.list.len());
            draw_panels(
                app,
                &pos,
                &rl,
                buf,
                area,
                content_top,
                content_rows,
                now,
                &mut links,
            );
        }
    } else if app.follow_loading {
        let l = Line::from(span(
            format!("{} loading timeline…", app.spinner()),
            th.base(),
        ));
        put(buf, y, &l);
    } else if app.items.is_empty() {
        put(
            buf,
            y,
            &Line::from(span("Your timeline is empty.", th.dim_style())),
        );
    } else if app.in_post {
        let pos = format!("{} of {}", app.cur + 1, app.items.len());
        draw_panels(
            app,
            &pos,
            &rl,
            buf,
            area,
            content_top,
            content_rows,
            now,
            &mut links,
        );
    } else {
        let w = app.list_width();
        let mut used = 0;
        'items: for i in app.list_top..app.items.len() {
            let rows = app.item_rows(i, w, now);
            if used > 0 && used + rows.len() > app.avail() {
                break;
            }
            used += rows.len();
            for row in rows {
                if y >= content_top + content_rows {
                    break 'items;
                }
                if row.selected {
                    buf.set_style(
                        Rect::new(area.x, area.y + y as u16, (w as u16).min(area.width), 1),
                        th.sel_style(),
                    );
                }
                put(buf, y, &row.line);
                if let Some((col, len, url)) = row.link {
                    let x = area.x + col;
                    if x + len <= area.x + area.width {
                        links.push(LinkRegion {
                            x,
                            y: area.y + y as u16,
                            len,
                            url,
                        });
                    }
                }
                y += 1;
            }
        }
    }

    let footer_top = area.height as usize - bottom.len().min(area.height as usize);
    for (k, line) in bottom.iter().enumerate() {
        if footer_top + k < area.height as usize {
            buf.set_line(area.x, area.y + (footer_top + k) as u16, line, area.width);
        }
    }
    if app.show_help {
        draw_help(app, buf, area);
        links.clear();
    }
    links
}

/// Computes `(thumb_start, thumb_len)` in rows for a scrollbar with `total > view`.
pub(crate) fn scrollbar_thumb(total: usize, view: usize, offset: usize) -> (usize, usize) {
    if view == 0 || total <= view {
        return (0, 0);
    }
    let thumb_len = ((view * view) / total).clamp(1, view.saturating_sub(1).max(1));
    let max_off = total - view;
    let clamped = offset.min(max_off);
    let travel = view - thumb_len;
    let start = if clamped == 0 {
        0
    } else if clamped == max_off {
        travel
    } else {
        (clamped * travel + max_off / 2) / max_off
    };
    (start, thumb_len)
}

fn draw_scrollbar(
    buf: &mut Buffer,
    x: u16,
    y_top: u16,
    view: usize,
    total: usize,
    offset: usize,
    th: &super::theme::Theme,
) {
    let (start, len) = scrollbar_thumb(total, view, offset);
    if len == 0 {
        return;
    }
    let thumb_style = th.title();
    let track_style = th.dim_style();
    for row in 0..view {
        let (sym, st) = if row >= start && row < start + len {
            ("┃", thumb_style)
        } else {
            ("│", track_style)
        };
        let cell = &mut buf[(x, y_top + row as u16)];
        cell.set_symbol(sym);
        cell.set_style(st);
    }
}

type HelpGroup = (&'static str, Vec<(&'static str, &'static str)>);

fn help_groups(app: &FeedApp) -> Vec<HelpGroup> {
    if app.follows.is_some() {
        return vec![(
            "Follows browser",
            vec![
                ("← → / h l", "prev / next account"),
                ("Home / End", "first / last"),
                ("↑ ↓ / PgUp PgDn", "scroll posts"),
                ("Enter / o", "open profile"),
                ("R", "retry"),
                ("Esc / q", "close"),
            ],
        )];
    }
    let is_cand = app.active() == super::feed::TabId::Candidates;
    let mut nav = vec![(
        "↑ ↓ / PgUp PgDn",
        if is_cand {
            "scroll posts"
        } else {
            "move or scroll"
        },
    )];
    nav.push(("Home / End", "first / last"));
    if is_cand {
        if app.has_timeline {
            nav.push(("← →", "prev / next"));
        } else {
            nav.push(("← → / h l", "prev / next"));
        }
    } else {
        nav.push(("→ / Esc", "open / close post"));
        nav.push(("← →", "prev / next"));
    }
    if app.tabs.len() > 1 {
        nav.push(("Tab", "switch tab"));
    }
    if app.has_timeline {
        nav.push(("R", "refresh"));
    }

    let decide = if is_cand {
        ("b / f / k / s", "block/follow/keep/skip")
    } else {
        ("b / f / k", "block / follow / keep")
    };
    let moderate = vec![
        decide,
        ("u / U", "unfollow / undo"),
        ("F", "browse follows"),
    ];

    let mut groups = vec![("Navigate", nav), ("Moderate", moderate)];
    if app.has_timeline {
        let mut posts = vec![
            ("n", "new post"),
            ("r", "reply"),
            ("t", "share / quote / repost"),
            ("h", "like / unlike"),
        ];
        if !is_cand {
            posts.push(("d", "delete own post"));
        }
        posts.push(("Enter / o", "open link picker"));
        posts.push(("i", "open images"));
        groups.push(("Posts & Links", posts));
    }
    groups.push((
        "General",
        vec![("?", "toggle this help"), ("q / Ctrl+C", "quit")],
    ));
    groups
}

/// Compact single-column help groups for narrow/short terminals (e.g. 75x24).
fn compact_help_groups(app: &FeedApp) -> Vec<HelpGroup> {
    if app.follows.is_some() {
        return help_groups(app);
    }
    let is_cand = app.active() == super::feed::TabId::Candidates;
    let mut nav = vec![
        (
            "↑ ↓ / PgUp PgDn",
            if is_cand {
                "scroll posts"
            } else {
                "move or scroll"
            },
        ),
        ("Home / End", "first / last"),
        if is_cand {
            if app.has_timeline {
                ("← →", "prev / next")
            } else {
                ("← → / h l", "prev / next")
            }
        } else {
            ("← → / Esc", "step / open / close")
        },
    ];
    if app.tabs.len() > 1 && app.has_timeline {
        nav.push(("Tab / R", "switch tab / refresh"));
    } else if app.has_timeline {
        nav.push(("R", "refresh"));
    }

    let decide = if is_cand {
        ("b / f / k / s", "block/follow/keep/skip")
    } else {
        ("b / f / k", "block / follow / keep")
    };
    let moderate = vec![decide, ("u / U / F", "unfollow / undo / follows")];

    let mut groups = vec![("Navigate", nav), ("Moderate", moderate)];
    if app.has_timeline {
        let mut posts = vec![("n / r / t", "new / reply / share")];
        if is_cand {
            posts.push(("h", "like / unlike"));
        } else {
            posts.push(("h / d", "like / delete own"));
        }
        posts.push(("Enter / o / i", "links / images"));
        groups.push(("Posts & Links", posts));
    }
    groups.push(("General", vec![("? / q / Ctrl+C", "help / quit")]));
    groups
}

fn format_help_group(
    title: &str,
    rows: &[(&str, &str)],
    key_w: usize,
    th: &super::theme::Theme,
) -> Vec<(String, Style)> {
    let mut out = vec![(title.to_string(), th.heading_style())];
    for (k, desc) in rows {
        out.push((format!("{}  {desc}", pad(k, key_w)), th.base()));
    }
    out
}

fn single_col_help_lines(
    groups: &[HelpGroup],
    blank_between: bool,
    th: &super::theme::Theme,
) -> Vec<Line<'static>> {
    let key_w = groups
        .iter()
        .flat_map(|(_, rows)| rows.iter().map(|(k, _)| width(k)))
        .max()
        .unwrap_or(1);
    let mut lines = Vec::new();
    for (i, (title, rows)) in groups.iter().enumerate() {
        if blank_between && i > 0 {
            lines.push(Line::default());
        }
        for (s, st) in format_help_group(title, rows, key_w, th) {
            lines.push(Line::from(span(s, st)));
        }
    }
    lines
}

/// Renders the plain centered `?` keybinding help overlay over the buffer.
fn draw_help(app: &FeedApp, buf: &mut Buffer, area: Rect) {
    if area.width < 10 || area.height < 5 {
        return;
    }
    let th = &app.theme;
    let groups = help_groups(app);
    let close_hint = "Press any key to close";
    let has_close_row = area.height >= 5;
    let chrome_h = if has_close_row { 4 } else { 2 };
    let max_body = (area.height as usize).saturating_sub(chrome_h);

    let two_col_lines = if groups.len() >= 3 {
        // Put Navigate + Moderate on the left; Posts & Links + General on the right.
        let left_key_w = groups[..2]
            .iter()
            .flat_map(|(_, rows)| rows.iter().map(|(k, _)| width(k)))
            .max()
            .unwrap_or(1);
        let right_key_w = groups[2..]
            .iter()
            .flat_map(|(_, rows)| rows.iter().map(|(k, _)| width(k)))
            .max()
            .unwrap_or(1);
        let mut left = Vec::new();
        for (i, (title, rows)) in groups[..2].iter().enumerate() {
            if i > 0 {
                left.push((String::new(), th.base()));
            }
            left.extend(format_help_group(title, rows, left_key_w, th));
        }
        let mut right = Vec::new();
        for (i, (title, rows)) in groups[2..].iter().enumerate() {
            if i > 0 {
                right.push((String::new(), th.base()));
            }
            right.extend(format_help_group(title, rows, right_key_w, th));
        }
        let left_w = left
            .iter()
            .map(|(s, _)| width(s))
            .max()
            .unwrap_or(1)
            .max(18);
        let gap = 3usize;
        let n = left.len().max(right.len());
        let mut lines = Vec::with_capacity(n);
        for i in 0..n {
            let mut spans = Vec::new();
            if let Some((ls, lst)) = left.get(i) {
                spans.push(span(pad(ls, left_w), *lst));
            } else {
                spans.push(span(" ".repeat(left_w), th.base()));
            }
            if let Some((rs, rst)) = right.get(i) {
                spans.push(span(" ".repeat(gap), th.base()));
                spans.push(span(rs.clone(), *rst));
            }
            lines.push(Line::from(spans));
        }
        let two_w = lines
            .iter()
            .map(Line::width)
            .max()
            .unwrap_or(0)
            .max(width(close_hint))
            + 4;
        if two_w <= area.width as usize && lines.len() <= max_body {
            Some(lines)
        } else {
            None
        }
    } else {
        None
    };

    let mut inner_lines = if let Some(lines) = two_col_lines {
        lines
    } else {
        let full = single_col_help_lines(&groups, true, th);
        if full.len() <= max_body {
            full
        } else {
            let compact_groups = compact_help_groups(app);
            single_col_help_lines(&compact_groups, false, th)
        }
    };

    let truncated = inner_lines.len() > max_body;
    if truncated {
        let keep = max_body.saturating_sub(1);
        inner_lines.truncate(keep);
        if max_body > 0 {
            inner_lines.push(Line::from(span(
                "… (more keys; taller terminal needed)",
                th.dim_style(),
            )));
        }
    }

    let content_w = inner_lines
        .iter()
        .map(Line::width)
        .max()
        .unwrap_or(0)
        .max(width(close_hint));
    let box_w = ((content_w + 4) as u16).min(area.width).max(10);
    let body_h = inner_lines.len().min(max_body);
    let box_h = ((body_h + chrome_h) as u16).min(area.height);
    let x0 = area.x + (area.width.saturating_sub(box_w)) / 2;
    let y0 = area.y + (area.height.saturating_sub(box_h)) / 2;
    let inner_w = box_w.saturating_sub(2) as usize;

    let box_rect = Rect::new(x0, y0, box_w, box_h);
    buf.set_style(box_rect, th.base());
    for y in y0..y0 + box_h {
        for x in x0..x0 + box_w {
            buf[(x, y)].set_symbol(" ");
        }
    }

    let border = th.dim_style();
    let title_text = " Help ";
    let title_w = width(title_text);
    let top_line = if inner_w > title_w {
        Line::from(vec![
            span("┌─", border),
            span(title_text, th.title()),
            span("─".repeat(inner_w - title_w - 1), border),
            span("┐", border),
        ])
    } else {
        Line::from(span(format!("┌{}┐", "─".repeat(inner_w)), border))
    };
    buf.set_line(x0, y0, &top_line, box_w);

    for (row, line) in inner_lines.iter().take(body_h).enumerate() {
        let y = y0 + 1 + row as u16;
        buf.set_string(x0, y, "│", border);
        buf.set_line(x0 + 2, y, line, box_w.saturating_sub(4));
        buf.set_string(x0 + box_w - 1, y, "│", border);
    }
    if has_close_row {
        let blank_y = y0 + 1 + body_h as u16;
        buf.set_string(x0, blank_y, "│", border);
        buf.set_string(x0 + box_w - 1, blank_y, "│", border);

        let hint_y = blank_y + 1;
        buf.set_string(x0, hint_y, "│", border);
        let hint = truncate_width(close_hint, inner_w.saturating_sub(2));
        buf.set_string(x0 + 2, hint_y, hint, th.dim_style());
        buf.set_string(x0 + box_w - 1, hint_y, "│", border);
    }
    let bot_y = y0 + box_h - 1;
    buf.set_string(x0, bot_y, format!("└{}┘", "─".repeat(inner_w)), border);
}

/// Renders the single-line compose input with a visible cursor cell, horizontally
/// windowed so the cursor stays inside `max_w` display columns.
fn compose_input_line(app: &FeedApp, max_w: u16) -> Line<'static> {
    let th = &app.theme;
    let base = th.base();
    let cur_style = |st: Style| {
        if app.busy {
            st
        } else {
            st.add_modifier(Modifier::REVERSED)
        }
    };
    if app.input.value.is_empty() {
        let dim = th.dim_style();
        return if app.busy {
            Line::from(span("What's up?", dim))
        } else {
            Line::from(vec![span("W", cur_style(dim)), span("hat's up?", dim)])
        };
    }

    let avail = (max_w as usize).saturating_sub(4).max(1);
    let mut cells: Vec<(&str, usize)> = app
        .input
        .value
        .grapheme_indices(true)
        .map(|(_, g)| (g, width(g)))
        .collect();
    let cur_idx = app
        .input
        .value
        .grapheme_indices(true)
        .position(|(i, _)| i == app.input.cursor)
        .unwrap_or(cells.len());
    if cur_idx == cells.len() {
        cells.push((" ", 1));
    }

    // Keep the cursor cell visible by advancing `start` while width(start..=cur_idx) > avail.
    let mut start = 0usize;
    let mut span_w: usize = cells[..=cur_idx].iter().map(|(_, w)| *w).sum();
    while start < cur_idx && span_w > avail {
        span_w = span_w.saturating_sub(cells[start].1);
        start += 1;
    }
    let mut end = start;
    let mut used = 0usize;
    while end < cells.len() {
        let w = cells[end].1;
        if end > cur_idx && used + w > avail {
            break;
        }
        used += w;
        end += 1;
    }

    let before: String = cells[start..cur_idx].iter().map(|(g, _)| *g).collect();
    let cursor_g = cells[cur_idx].0;
    let after: String = cells[cur_idx + 1..end].iter().map(|(g, _)| *g).collect();
    let mut spans = Vec::new();
    if !before.is_empty() {
        spans.push(span(before, base));
    }
    spans.push(span(cursor_g, cur_style(base)));
    if !after.is_empty() {
        spans.push(span(after, base));
    }
    Line::from(spans)
}

/// The compose screen (`n` new post, `r` reply, `t` share/quote): context header,
/// input box, and live 300-grapheme counter (errors and hints live in the footer).
fn draw_compose(app: &FeedApp, buf: &mut Buffer, area: Rect, top: usize, rows: usize) {
    let th = &app.theme;
    let mut y = top;
    let mut put = |buf: &mut Buffer, line: Line<'static>| {
        if y < top + rows {
            buf.set_line(area.x, area.y + y as u16, &line, area.width);
        }
        y += 1;
    };
    let quote_limit = (area.width as usize).saturating_sub(4);
    let quoted = |text: &str| {
        let q = collapse_ws(&sanitize(text));
        if quote_limit > 10 {
            truncate_width(&q, quote_limit)
        } else {
            q
        }
    };
    if let Some(r) = &app.reply_to {
        put(
            buf,
            Line::from(span(
                format!("Reply to @{}", sanitize(&r.author.handle)),
                th.heading_style(),
            )),
        );
        put(
            buf,
            Line::from(span(format!("▎ {}", quoted(&r.post.text)), th.dim_style())),
        );
        put(buf, Line::default());
    } else if let Some(q) = &app.quoting {
        put(
            buf,
            Line::from(span(
                format!("Share @{}'s post", sanitize(&q.author.handle)),
                th.heading_style(),
            )),
        );
        put(
            buf,
            Line::from(span(format!("▎ {}", quoted(&q.post.text)), th.dim_style())),
        );
        put(
            buf,
            Line::from(span(
                "Add a comment to quote it, or leave it empty to repost as is.",
                th.dim_style(),
            )),
        );
        put(buf, Line::default());
    } else {
        put(buf, Line::from(span("New post", th.heading_style())));
        put(buf, Line::default());
    }

    put(buf, compose_input_line(app, area.width));
    put(buf, Line::default());

    let n = app.input.grapheme_count();
    let count = format!("{n}/{}", bsky::MAX_POST_GRAPHEMES);
    let count_style = if n > bsky::MAX_POST_GRAPHEMES {
        th.err_style()
    } else {
        th.dim_style()
    };
    put(buf, Line::from(span(count, count_style)));
}

/// Draws a panel line at (x, y), clipped to `max_w` columns, and records its hyperlinks.
fn draw_pline(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    max_w: u16,
    l: &PLine,
    links: &mut Vec<LinkRegion>,
) {
    let line = Line::from(l.spans.clone());
    buf.set_line(x, y, &line, max_w);
    for k in &l.links {
        // a link cut off by the panel edge stays a link over what is visible
        let col = k.col as u16;
        let len = (k.len as u16).min(max_w.saturating_sub(col));
        if len > 0 {
            links.push(LinkRegion {
                x: x + col,
                y,
                len,
                url: k.url.clone(),
            });
        }
    }
}

/// The two-column layout: profile beside (or above, on narrow terminals) the scrollable
/// right-hand panel (`rl`, from `right_lines`).
#[allow(clippy::too_many_arguments)]
fn draw_panels(
    app: &FeedApp,
    pos: &str,
    rl: &[PLine],
    buf: &mut Buffer,
    area: Rect,
    top: usize,
    rows: usize,
    now: Now,
    links: &mut Vec<LinkRegion>,
) {
    let (lw, _, stacked) = app.panel_widths();
    let left = app.profile_panel(lw, pos, now);
    let av = app.right_avail(now);
    let off = if av >= rl.len() {
        0
    } else {
        app.scroll.min(rl.len() - av)
    };
    let right: Vec<&PLine> = rl.iter().skip(off).take(av).collect();
    let mut y = top;
    let limit = top + rows;
    if stacked {
        let w = area.width;
        for l in &left {
            if y >= limit {
                break;
            }
            draw_pline(buf, area.x, area.y + y as u16, w, l, links);
            y += 1;
        }
        if y >= limit {
            return;
        }
        // blank separator row between profile and posts
        y += 1;
        let posts_top = y;
        let vis = limit.saturating_sub(posts_top).min(av);
        let has_bar = rl.len() > vis && vis > 0 && area.width >= 3;
        let max_w = if has_bar { area.width - 2 } else { area.width };
        for l in right.iter().take(vis) {
            if y >= limit {
                break;
            }
            draw_pline(buf, area.x, area.y + y as u16, max_w, l, links);
            y += 1;
        }
        if has_bar {
            draw_scrollbar(
                buf,
                area.x + area.width - 1,
                area.y + posts_top as u16,
                vis,
                rl.len(),
                off,
                &app.theme,
            );
        }
        return;
    }
    let rx = area.x + (lw + super::feed::PANEL_GAP) as u16;
    let rw = area.width.saturating_sub(rx - area.x);
    let vis = av.min(rows);
    for i in 0..left.len().max(right.len()) {
        if y >= limit {
            break;
        }
        if let Some(l) = left.get(i) {
            draw_pline(
                buf,
                area.x,
                area.y + y as u16,
                (lw as u16).min(area.width),
                l,
                links,
            );
        }
        if let Some(l) = right.get(i) {
            draw_pline(buf, rx, area.y + y as u16, rw, l, links);
        }
        y += 1;
    }
    if rl.len() > vis && vis > 0 {
        draw_scrollbar(
            buf,
            area.x + (lw + 2) as u16,
            area.y + top as u16,
            vis,
            rl.len(),
            off,
            &app.theme,
        );
    }
}

/// The buffer as plain text, one string per row with trailing spaces trimmed (for tests).
pub fn buffer_text(buf: &Buffer) -> Vec<String> {
    (0..buf.area.height)
        .map(|y| {
            (0..buf.area.width)
                .map(|x| buf[(buf.area.x + x, buf.area.y + y)].symbol().to_string())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bsky::{LinkCard, Profile};
    use crate::tui::feed::Msg;
    use crate::tui::theme::Theme;
    use chrono::{Duration as Cd, TimeZone, Utc};
    use ratatui::layout::Rect;
    use std::time::Duration;

    fn now() -> Now {
        Now {
            mono: std::time::Instant::now(),
            wall: Utc.with_ymd_and_hms(2026, 11, 4, 12, 0, 0).unwrap(),
        }
    }

    fn ago(n: Now, d: Cd) -> String {
        (n.wall - d).to_rfc3339()
    }

    fn post(rkey: &str, handle: &str, name: &str, text: &str, age: Cd) -> FeedItem {
        let mut it = FeedItem {
            uri: format!("at://did:{handle}/app.bsky.feed.post/{rkey}"),
            ..Default::default()
        };
        it.author = Profile {
            did: format!("did:{handle}"),
            handle: handle.into(),
            display_name: name.into(),
            ..Default::default()
        };
        it.post.text = text.into();
        it.post.created_at = ago(now(), age);
        it
    }

    fn app_with(items: Vec<FeedItem>, w: u16, h: u16) -> FeedApp {
        let mut a = FeedApp::new(
            Theme::named("dark", true, true),
            Duration::from_secs(30),
            "did:me",
            "me.test",
            crate::store::State::new(tempfile::tempdir().unwrap().keep().join("state.json")),
        );
        a.follow_loading = false;
        a.items = items;
        a.on_msg(Msg::Resize(w, h), now());
        a
    }

    fn draw(a: &FeedApp) -> (Vec<String>, Vec<LinkRegion>) {
        let mut buf = Buffer::empty(Rect::new(0, 0, a.width, a.height));
        let links = render(a, &mut buf, now());
        (buffer_text(&buf), links)
    }

    fn sample() -> Vec<FeedItem> {
        let n = now();
        let mut repost = post(
            "r1",
            "carol.test",
            "Carol",
            "A reposted thought that is long enough to need a second line when wrapped at this width",
            Cd::hours(5),
        );
        repost.by = "bob.test".into();
        repost.reposted_at = ago(n, Cd::minutes(8));
        let mut reply = post("p2", "dave.test", "", "replying here", Cd::minutes(3));
        reply.post.reply = true;
        reply.post.parent_handle = "alice.test".into();
        let mut quoted = post("q1", "erin.test", "Erin", "look at this", Cd::minutes(40));
        quoted.post.quote = "@frank.test: the quoted words\nacross lines".into();
        quoted.post.attach = vec!["▣ a cat".into()];
        quoted.post.link = Some(LinkCard {
            uri: "https://example.com/a".into(),
            title: "Example".into(),
        });
        quoted.like = "at://like".into();
        vec![
            post("p1", "alice.test", "Alice", "first post", Cd::minutes(1)),
            repost,
            reply,
            quoted,
        ]
    }

    #[test]
    fn list_layout_snapshot() {
        let a = app_with(sample(), 70, 24);
        let (rows, links) = draw(&a);
        let expected = [
            "🦀  rsbsky 🦋    Following   Reposts",
            "",
            "▸ 1m    Alice (@alice.test)",
            "        first post",
            "",
            "  8m    Carol (@carol.test) ↻ reposted by @bob.test · written 5h ago",
            "        A reposted thought that is long enough to need a second line",
            "        when wrapped at this width",
            "",
            "  3m    dave.test (@dave.test) ↳ replying to @alice.test",
            "        replying here",
            "",
            "  40m   Erin (@erin.test) ♥",
            "        look at this",
            "        ▣ a cat ↗ Example https://example.com/a",
            "        ▎ @frank.test: the quoted words across lines",
            "",
            "",
            "",
            "",
            "",
            "",
            "",
            "↑ ↓ move  → post  b/f/k decide  tab switch  R refresh  ? help  q quit",
        ];
        for (i, want) in expected.iter().enumerate() {
            assert_eq!(rows[i], *want, "row {i}");
        }
        // every row's age is a link to the post on bsky.app, at the age's columns
        assert_eq!(links.len(), 4);
        assert_eq!(
            links[0],
            LinkRegion {
                x: 2,
                y: 2,
                len: 2,
                url: "https://bsky.app/profile/alice.test/post/p1".into()
            }
        );
        assert_eq!(links[1].url, "https://bsky.app/profile/carol.test/post/r1");
        assert_eq!((links[2].x, links[2].y, links[2].len), (2, 9, 2));
        assert_eq!((links[3].y, links[3].len), (12, 3));
    }

    #[test]
    fn selected_row_is_highlighted_across_its_lines_only() {
        let a = app_with(sample(), 70, 24);
        let mut buf = Buffer::empty(Rect::new(0, 0, 70, 24));
        render(&a, &mut buf, now());
        let sel_bg = a.theme.sel_bg;
        for (y, expect) in [(2u16, true), (3, true), (4, false), (5, false)] {
            assert_eq!(buf[(40, y)].style().bg == sel_bg, expect, "row {y}");
        }
        // plain themes select with reverse video instead
        let mut b = app_with(sample(), 70, 24);
        b.theme = Theme::named("ansi", true, true);
        let mut buf = Buffer::empty(Rect::new(0, 0, 70, 24));
        render(&b, &mut buf, now());
        assert!(
            buf[(40, 2)]
                .style()
                .add_modifier
                .contains(Modifier::REVERSED)
        );
    }

    #[test]
    fn selected_row_uses_paired_fg_and_detail_contrast() {
        use ratatui::style::Color;
        let find_col = |row: &str, needle: &str| -> u16 {
            let idx = row.find(needle).expect(needle);
            width(&row[..idx]) as u16
        };

        // dark: explicit paired fg/bg on handle and · written (no heading override)
        let mut a = app_with(sample(), 70, 24);
        a.cur = 1;
        a.theme = Theme::named("dark", false, true);
        let mut buf = Buffer::empty(Rect::new(0, 0, 70, 24));
        render(&a, &mut buf, now());
        let rows = buffer_text(&buf);
        let handle_x = find_col(&rows[5], "(@carol.test)");
        let written_x = find_col(&rows[5], "· written 5h ago");
        assert_eq!(buf[(handle_x, 5)].style().fg, Some(Color::Indexed(255)));
        assert_eq!(buf[(handle_x, 5)].style().bg, Some(Color::Indexed(236)));
        assert_eq!(buf[(written_x, 5)].style().fg, Some(Color::Indexed(255)));
        assert_eq!(buf[(written_x, 5)].style().bg, Some(Color::Indexed(236)));
        assert!(
            buf[(written_x, 5)]
                .style()
                .add_modifier
                .contains(Modifier::ITALIC)
        );

        // light: explicit paired fg/bg on handle and · written
        a.theme = Theme::named("light", true, true);
        let mut buf = Buffer::empty(Rect::new(0, 0, 70, 24));
        render(&a, &mut buf, now());
        assert_eq!(buf[(handle_x, 5)].style().fg, Some(Color::Indexed(232)));
        assert_eq!(buf[(handle_x, 5)].style().bg, Some(Color::Indexed(254)));
        assert_eq!(buf[(written_x, 5)].style().fg, Some(Color::Indexed(232)));
        assert_eq!(buf[(written_x, 5)].style().bg, Some(Color::Indexed(254)));

        // dracula: sel_fg is None and sel_bg is Some, so detail uses heading fg
        let drac = Theme::named("dracula", true, true);
        a.theme = drac.clone();
        let mut buf = Buffer::empty(Rect::new(0, 0, 70, 24));
        render(&a, &mut buf, now());
        assert_eq!(buf[(handle_x, 5)].style().fg, drac.heading);
        assert_eq!(buf[(handle_x, 5)].style().bg, drac.sel_bg);
        assert_eq!(buf[(written_x, 5)].style().fg, drac.heading);
        assert_eq!(buf[(written_x, 5)].style().bg, drac.sel_bg);
        assert!(
            buf[(written_x, 5)]
                .style()
                .add_modifier
                .contains(Modifier::ITALIC)
        );

        // ansi: sel_bg is None (reverse video), so heading fg is not forced
        a.theme = Theme::named("ansi", true, true);
        let mut buf = Buffer::empty(Rect::new(0, 0, 70, 24));
        render(&a, &mut buf, now());
        assert_eq!(buf[(handle_x, 5)].style().fg, Some(Color::Reset));
        assert!(
            buf[(handle_x, 5)]
                .style()
                .add_modifier
                .contains(Modifier::REVERSED)
        );
    }

    #[test]
    fn new_post_indicator_and_refresh_warning_in_the_title() {
        let mut a = app_with(sample(), 70, 24);
        a.cur = 2;
        a.new_posts = vec![
            post("n1", "x.test", "X", "new", Cd::minutes(1)),
            post("n2", "y.test", "Y", "new", Cd::minutes(1)),
        ];
        assert_eq!(
            draw(&a).0[0],
            "🦀  rsbsky 🦋    Following (+2 new)   Reposts"
        );
        a.refresh_err = Some("down".into());
        assert_eq!(
            draw(&a).0[0],
            "🦀  rsbsky 🦋    Following (+2 new)   Reposts   ⚠ refresh failed"
        );
        a.new_posts.clear();
        assert_eq!(
            draw(&a).0[0],
            "🦀  rsbsky 🦋    Following   Reposts   ⚠ refresh failed"
        );
    }

    #[test]
    fn footer_shows_error_status_and_loading_more() {
        let mut a = app_with(sample(), 70, 24);
        a.err = Some("refresh: boom\x1b[31m".into());
        a.status = "checking for new posts…".into();
        let rows = draw(&a).0;
        assert_eq!(
            &rows[21..],
            [
                "error: refresh: boom",
                "checking for new posts…",
                "↑ ↓ move  → post  b/f/k decide  tab switch  R refresh  ? help  q quit"
            ]
        );
        a.more_busy = true;
        assert_eq!(draw(&a).0[22], "loading more…");
    }

    #[test]
    fn empty_and_loading_states() {
        let mut a = app_with(vec![], 70, 24);
        assert_eq!(draw(&a).0[2], "Your timeline is empty.");
        a.follow_loading = true;
        a.spin_frame = 1;
        assert_eq!(draw(&a).0[2], "⣽ loading timeline…");
    }

    #[test]
    fn replies_to_the_post_above_are_indented_as_a_thread() {
        let mut parent = post("t0", "amy.test", "Amy", "the original", Cd::minutes(9));
        parent.cid = "c".into();
        let mut child = post("t1", "ben.test", "Ben", "an answer", Cd::minutes(2));
        child.post.reply = true;
        child.post.parent_handle = "amy.test".into();
        child.parent.uri = parent.uri.clone();
        let mut stranger = post("t2", "cy.test", "Cy", "another answer", Cd::minutes(1));
        stranger.post.reply = true;
        stranger.parent.uri = "at://did:other/app.bsky.feed.post/zz".into();
        let a = app_with(vec![parent, child, stranger], 70, 24);
        let (rows, links) = draw(&a);
        assert_eq!(
            rows[5],
            "      2m    Ben (@ben.test) ↳ replying to @amy.test"
        );
        assert_eq!(rows[6], "            an answer");
        assert_eq!(
            rows[8], "  1m    Cy (@cy.test) reply",
            "a reply to anything else is not indented"
        );
        assert_eq!(links[1].x, 6, "the link column follows the indent");
    }

    #[test]
    fn narrow_terminals_truncate_names_and_wrap_hints() {
        let a = app_with(
            vec![post(
                "p",
                "averyveryverylonghandle.example.com",
                "A Very Long Display Name Indeed",
                "hello",
                Cd::minutes(1),
            )],
            42,
            14,
        );
        let (rows, _) = draw(&a);
        assert!(rows[2].ends_with('…'), "{}", rows[2]);
        assert!(rows[2].chars().count() <= 42);
        let hints = a.hint_lines();
        assert!(hints.len() >= 2, "{hints:?}");
        assert_eq!(
            &rows[14 - hints.len()..],
            hints.as_slice(),
            "hints are pinned to the bottom rows"
        );
        assert!(hints.iter().all(|l| l.chars().count() <= 42));
        assert_eq!(hints[0], "↑ ↓ move  → post  b/f/k decide  tab switch");
    }

    #[test]
    fn text_from_the_server_is_sanitized_before_it_reaches_the_screen() {
        let a = app_with(
            vec![post(
                "p",
                "evil.test",
                "Eve\x1b]0;x\x07",
                "hi \x1b[31mthere\x1b[0m\x07",
                Cd::minutes(1),
            )],
            70,
            24,
        );
        let (rows, _) = draw(&a);
        assert!(
            rows.iter()
                .all(|r| !r.contains('\x1b') && !r.contains('\x07'))
        );
        assert_eq!(rows[3], "        hi there");
    }

    #[test]
    fn decision_tags_come_from_saved_state() {
        let mut a = app_with(sample(), 70, 24);
        a.state.entries.insert(
            "did:alice.test".into(),
            crate::store::Entry::now("alice.test", "kept"),
        );
        a.state.entries.insert(
            "did:dave.test".into(),
            crate::store::Entry::now("dave.test", "blocked"),
        );
        let rows = draw(&a).0;
        assert_eq!(rows[2], "▸ 1m    Alice (@alice.test) kept");
        assert_eq!(
            rows[9],
            "  3m    dave.test (@dave.test) ↳ replying to @alice.test blocked"
        );
    }

    #[test]
    fn fancy_mode_marks_new_posts_while_they_fade() {
        let mut a = app_with(sample(), 70, 24);
        a.motion = true;
        let t0 = now();
        a.fresh.insert(a.items[1].key(), t0.mono);
        let (rows, _) = draw(&a);
        assert!(
            rows[5].starts_with("┃ ") && rows[5].ends_with(" new"),
            "{}",
            rows[5]
        );
        assert!(rows[6].starts_with("┃ "), "text lines carry the bar too");
        assert!(!rows[9].starts_with('┃'));
        let mut buf = Buffer::empty(Rect::new(0, 0, 70, 24));
        render(&a, &mut buf, t0.plus(Duration::from_millis(600)));
        assert_ne!(
            buf[(0, 5)].style().fg,
            a.theme.fresh.first().copied(),
            "colour has moved down the ramp"
        );
        let mut buf = Buffer::empty(Rect::new(0, 0, 70, 24));
        render(&a, &mut buf, t0.plus(Duration::from_millis(1100)));
        assert_eq!(buf[(0, 5)].symbol(), " ", "highlight gone after one second");
    }

    #[test]
    fn scrolled_list_only_shows_what_fits() {
        let items: Vec<FeedItem> = (0..30)
            .map(|i| {
                post(
                    &format!("p{i}"),
                    &format!("u{i}.test"),
                    &format!("User {i}"),
                    "text",
                    Cd::minutes(i + 1),
                )
            })
            .collect();
        let mut a = app_with(items, 60, 20);
        a.cur = 12;
        a.ensure_visible(now());
        let (rows, links) = draw(&a);
        assert!(a.list_top > 0);
        let selected = rows
            .iter()
            .position(|r| r.starts_with('▸'))
            .expect("selection visible");
        assert!(rows[selected].contains("User 12"));
        assert!(links.iter().all(|l| l.y < 20 - a.hint_lines().len() as u16));
    }

    #[test]
    fn list_body_wrap_width_is_capped_on_wide_terminals_and_links_stay_aligned() {
        let long_text = "word1 word2 word3 word4 word5 word6 word7 word8 word9 word10 \
                         word11 word12 word13 word14 word15 word16 word17 word18 word19 word20 \
                         word21 word22 word23 word24 word25 word26 word27 word28 word29 word30";
        let mut reply = post("p2", "bob.test", "Bob", long_text, Cd::minutes(2));
        reply.post.reply = true;
        reply.post.parent_handle = "alice.test".into();
        reply.parent.uri = "at://did:alice.test/app.bsky.feed.post/p1".into();
        let make_items = || {
            let mut first = post("p1", "alice.test", "Alice", long_text, Cd::minutes(1));
            first.post.quote = format!("@carol.test: {long_text}");
            vec![
                first,
                reply.clone(),
                post("p3", "dave.test", "Dave", "short follow-up", Cd::minutes(3)),
            ]
        };

        let body_lines_of =
            |rows: &[String], header_y: usize, next_header_y: usize| -> Vec<String> {
                let indent = format!("  {INDENT}");
                rows[header_y + 1..next_header_y]
                    .iter()
                    .filter(|r| !r.is_empty())
                    .map(|r| r.strip_prefix(&indent).unwrap_or(r).to_string())
                    .collect()
            };

        let check_width = |term_w: u16, max_body: usize| -> Vec<String> {
            let a = app_with(make_items(), term_w, 30);
            let (rows, links) = draw(&a);
            assert_eq!(links.len(), 3, "term_w={term_w}");
            let h0 = a.item_height(0, a.list_width(), now());
            let h1 = a.item_height(1, a.list_width(), now());
            let y0 = 2usize;
            let y1 = y0 + h0;
            let y2 = y1 + h1;
            assert_eq!(
                links[0],
                LinkRegion {
                    x: 2,
                    y: y0 as u16,
                    len: 2,
                    url: "https://bsky.app/profile/alice.test/post/p1".into(),
                }
            );
            assert_eq!(
                links[1],
                LinkRegion {
                    x: 6,
                    y: y1 as u16,
                    len: 2,
                    url: "https://bsky.app/profile/bob.test/post/p2".into(),
                }
            );
            assert_eq!(
                links[2],
                LinkRegion {
                    x: 2,
                    y: y2 as u16,
                    len: 2,
                    url: "https://bsky.app/profile/dave.test/post/p3".into(),
                }
            );
            assert!(
                rows[y0].contains("Alice (@alice.test)"),
                "w={term_w}: {}",
                rows[y0]
            );
            assert!(
                rows[y1].contains("Bob (@bob.test)"),
                "w={term_w}: {}",
                rows[y1]
            );
            assert!(
                rows[y2].contains("Dave (@dave.test)"),
                "w={term_w}: {}",
                rows[y2]
            );
            let first_body = body_lines_of(&rows, y0, y1);
            assert!(
                first_body.len() >= 2,
                "expected wrapped lines at w={term_w}: {first_body:?}"
            );
            for line in &first_body {
                assert!(
                    width(line) <= max_body,
                    "line wider than {max_body} at w={term_w}: ({}) {line:?}",
                    width(line)
                );
            }
            let reply_body: Vec<String> = rows[y1 + 1..y2]
                .iter()
                .filter(|r| !r.is_empty())
                .map(|r| {
                    r.strip_prefix(&format!("      {INDENT}"))
                        .unwrap_or(r)
                        .to_string()
                })
                .collect();
            for line in &reply_body {
                assert!(
                    width(line) <= max_body,
                    "reply line wider than {max_body} at w={term_w}: ({}) {line:?}",
                    width(line)
                );
            }
            first_body
        };

        // 80 columns: body width is 80 - 2 - 2 - 6 = 70 (unaffected by the 90-column cap).
        let b80 = check_width(80, 70);
        // 120 columns: capped at 90 instead of 110.
        let b120 = check_width(120, 90);
        // 160 and 180 columns: stay capped at 90 with identical wrapping.
        let b160 = check_width(160, 90);
        let b180 = check_width(180, 90);
        assert_eq!(b120, b160, "wrapping stabilizes once capped at 90 columns");
        assert_eq!(b160, b180, "wrapping stabilizes once capped at 90 columns");
        assert_ne!(b80, b120, "80 columns still wraps narrower than 120");
    }

    #[test]
    fn list_wrap_cache_invalidates_on_resize_across_cap() {
        let long_text = "alpha beta gamma delta epsilon zeta eta theta iota kappa \
                         lambda mu nu xi omicron pi rho sigma tau upsilon phi chi psi omega";
        let mut a = app_with(
            vec![post("p1", "alice.test", "Alice", long_text, Cd::minutes(1))],
            80,
            24,
        );
        let max_line_w = |app: &FeedApp| -> usize {
            let (rows, _) = draw(app);
            let indent = format!("  {INDENT}");
            rows[3..]
                .iter()
                .take_while(|r| !r.is_empty())
                .map(|r| width(r.strip_prefix(&indent).unwrap_or(r)))
                .max()
                .unwrap_or(0)
        };

        let w80 = max_line_w(&a);
        assert!(w80 <= 70, "w80={w80}");
        assert!(
            a.clips.borrow().keys().all(|(_, bw)| *bw == 70),
            "cached at width 70"
        );

        a.on_msg(Msg::Resize(160, 24), now());
        assert!(
            !a.clips.borrow().keys().any(|(_, bw)| *bw == 70),
            "resize drops old width 70 entry"
        );
        assert!(
            a.clips.borrow().keys().all(|(_, bw)| *bw == 90),
            "ensure_visible repopulates wrap cache at capped width 90"
        );
        let w160 = max_line_w(&a);
        assert!(w160 > w80 && w160 <= 90, "w80={w80} w160={w160}");

        a.on_msg(Msg::Resize(70, 24), now());
        assert!(
            !a.clips.borrow().keys().any(|(_, bw)| *bw == 90),
            "resize drops old capped width 90 entry"
        );
        assert!(
            a.clips.borrow().keys().all(|(_, bw)| *bw == 60),
            "ensure_visible repopulates wrap cache at width 60"
        );
        let w70 = max_line_w(&a);
        assert!(w70 <= 60, "w70={w70}");
    }

    #[test]
    fn long_repost_and_reply_headers_split_without_truncating_author() {
        let mut it = post(
            "r_long",
            "editorialboard.bsky.social",
            "The Editorial Board",
            "Goldenberg quote",
            Cd::minutes(29),
        );
        it.by = "hcrichardson.bsky.social".into();
        it.reposted_at = ago(now(), Cd::minutes(2));
        it.post.reply = true;
        it.post.parent_handle = "anotherlonghandle.bsky.social".into();
        it.like = "at://did:me/app.bsky.feed.like/1".into();

        for w in [80u16, 120] {
            let mut a = app_with(vec![it.clone()], w, 16);
            let (rows, _) = draw(&a);
            assert_eq!(
                rows[2], "▸ 2m    The Editorial Board (@editorialboard.bsky.social) ♥",
                "author and status stay untruncated at width {w}"
            );
            assert!(
                rows[3].starts_with(
                    "        ↻ reposted by @hcrichardson.bsky.social · written 29m ago"
                ),
                "context moves to indented line 2 at width {w}: {:?}",
                rows[3]
            );
            assert!(rows[4].starts_with("        Goldenberg quote"));

            // Also check unselected + NO_COLOR and all 6 themes.
            a.items
                .insert(0, post("p0", "a.test", "A", "top", Cd::minutes(1)));
            a.cur = 0;
            for name in crate::tui::theme::NAMES {
                for color in [true, false] {
                    a.theme = Theme::named(name, true, color);
                    let (rows, _) = draw(&a);
                    assert!(
                        rows[5].contains("The Editorial Board (@editorialboard.bsky.social) ♥"),
                        "{name} color={color} w={w}: {:?}",
                        rows[5]
                    );
                    assert!(
                        rows[6].contains("↻ reposted by @hcrichardson.bsky.social"),
                        "{name} color={color} w={w}: {:?}",
                        rows[6]
                    );
                }
            }
        }

        // At 120 cols the metadata row uses the full remaining terminal width (112 cols), not
        // the 90-col body wrap cap.
        let a120 = app_with(vec![it.clone()], 120, 12);
        let (rows120, _) = draw(&a120);
        assert_eq!(
            rows120[3],
            "        ↻ reposted by @hcrichardson.bsky.social · written 29m ago ↳ replying to @anotherlonghandle.bsky.social"
        );
    }

    #[test]
    fn ensure_visible_counts_split_header_row_at_bottom_of_viewport() {
        let mut split_it = post(
            "r_split",
            "editorialboard.bsky.social",
            "The Editorial Board",
            "body line",
            Cd::minutes(29),
        );
        split_it.by = "hcrichardson.bsky.social".into();
        split_it.reposted_at = ago(now(), Cd::minutes(2));
        // 3 normal items (3 rows each = 9 rows) + 1 split-header item (4 rows) = 13 rows.
        // At h = 16, content_rows = 12: without counting the split row, all 4 appear to fit
        // (12 <= 12) and the 4th item gets dropped by the draw loop.
        let items = vec![
            post("p0", "a.test", "A", "one", Cd::minutes(1)),
            post("p1", "b.test", "B", "two", Cd::minutes(2)),
            post("p2", "c.test", "C", "three", Cd::minutes(3)),
            split_it,
        ];
        let mut a = app_with(items, 80, 16);
        a.cur = 3;
        a.ensure_visible(now());
        assert_eq!(a.list_top, 1);
        let (rows, _) = draw(&a);
        assert!(
            rows.iter()
                .any(|r| r.contains("▸ 2m    The Editorial Board (@editorialboard.bsky.social)")),
            "selected split-header item must be rendered: {rows:?}"
        );
        assert!(
            rows.iter().any(|r| r.contains("body line")),
            "selected item body must be rendered: {rows:?}"
        );
    }
}

#[cfg(test)]
mod detail_tests {
    use super::*;
    use crate::bsky::{LinkCard, PostStats, Profile};
    use crate::tui::feed::{Msg, PostsSlot, ProfileSlot};
    use crate::tui::theme::Theme;
    use chrono::{Duration as Cd, TimeZone, Utc};
    use std::time::Duration;

    fn now() -> Now {
        Now {
            mono: std::time::Instant::now(),
            wall: Utc.with_ymd_and_hms(2026, 11, 4, 12, 0, 0).unwrap(),
        }
    }

    fn profile(did: &str, handle: &str) -> Profile {
        Profile {
            did: did.into(),
            handle: handle.into(),
            display_name: "Alice Example".into(),
            description: "Writes about birds. https://alice.example/birds and more words to make the bio wrap around.".into(),
            avatar: "https://cdn/a.jpg".into(),
            created_at: (now().wall - Cd::days(400)).to_rfc3339(),
            followers_count: 1200,
            follows_count: 300,
            posts_count: 800,
            ..Default::default()
        }
    }

    fn post(rkey: &str, text: &str, age: Cd) -> FeedItem {
        let mut it = FeedItem {
            uri: format!("at://did:a/app.bsky.feed.post/{rkey}"),
            ..Default::default()
        };
        it.author = Profile {
            did: "did:a".into(),
            handle: "alice.test".into(),
            display_name: "Alice".into(),
            ..Default::default()
        };
        it.post.text = text.into();
        it.post.created_at = (now().wall - age).to_rfc3339();
        it.stats = PostStats {
            likes: 3,
            reposts: 1,
            replies: 2,
            quotes: 0,
        };
        it
    }

    fn app(w: u16, h: u16) -> FeedApp {
        let mut a = FeedApp::new(
            Theme::named("dark", true, true),
            Duration::from_secs(30),
            "did:me",
            "me.test",
            crate::store::State::new(tempfile::tempdir().unwrap().keep().join("state.json")),
        );
        a.follow_loading = false;
        a.loading = false;
        a.items = vec![
            post(
                "p1",
                "First post with a link https://example.com/a/very/long/path/that/needs/wrapping/over/lines ok",
                Cd::minutes(5),
            ),
            post("p2", "Second post", Cd::hours(3)),
            post("p3", "Third post", Cd::hours(9)),
        ];
        a.on_msg(Msg::Resize(w, h), now());
        a
    }

    #[test]
    fn list_keeps_line_breaks_and_sets_attachments_apart() {
        let mut a = app(100, 30);
        a.items.truncate(1);
        a.cur = 0;
        a.items[0].post.text = "first line\n\n* bullet".into();
        a.items[0].post.attach = vec!["▣ a cat".into()];
        a.items[0].post.link = None;
        a.items[0].post.quote = String::new();
        a.clips.borrow_mut().clear();
        for selected in [true, false] {
            if !selected {
                let mut other = a.items[0].clone();
                other.uri.push('x');
                a.items.insert(0, other);
            }
            let mut buf = Buffer::empty(Rect::new(0, 0, a.width, a.height));
            render(&a, &mut buf, now());
            let text = buffer_text(&buf);
            // the last match is the second item once one is inserted, which is not selected
            let y = text.iter().rposition(|l| l.contains("▣ a cat")).unwrap();
            assert!(text[y - 2].ends_with("first line"), "{text:?}");
            assert!(text[y - 1].ends_with("* bullet"), "{text:?}");
            let italic = |row: usize| {
                let x = text[row]
                    .chars()
                    .position(|c| c != ' ' && c != '▸')
                    .unwrap();
                buf[(x as u16, row as u16)]
                    .modifier
                    .contains(Modifier::ITALIC)
            };
            assert!(italic(y), "selected={selected}");
            assert!(!italic(y - 1), "selected={selected}");
        }
    }

    fn rows(a: &FeedApp) -> (Vec<String>, Vec<LinkRegion>) {
        let mut buf = Buffer::empty(Rect::new(0, 0, a.width, a.height));
        let l = render(a, &mut buf, now());
        (buffer_text(&buf), l)
    }

    fn loaded_app(w: u16, h: u16) -> FeedApp {
        let mut a = app(w, h);
        a.in_post = true;
        a.profiles.insert(
            "did:a".into(),
            ProfileSlot::Loaded(Box::new(profile("did:a", "alice.test"))),
        );
        let mut older = post("old", "An older post by the same author", Cd::days(2)).post;
        older.reply = true;
        older.parent_handle = "bob.test".into();
        let same_as_current = a.items[0].post.clone();
        a.posts.insert(
            "did:a".into(),
            PostsSlot::Loaded(vec![
                older,
                same_as_current,
                post("old2", "Another", Cd::days(3)).post,
            ]),
        );
        a
    }

    #[test]
    fn two_panel_layout_snapshot() {
        let a = loaded_app(120, 30);
        let (r, links) = rows(&a);
        let expected = [
            ("🦀  rsbsky 🦋    Following   Reposts (0)", ""),
            ("", ""),
            ("Alice Example  1 of 3", "▸ This post · 1 of 3"),
            ("@alice.test", "┃ 5m ago"),
            ("open profile ↗", "┃   First post with a link"),
            (
                "",
                "┃   https://example.com/a/very/long/path/that/needs/wrapping/over/li",
            ),
            ("Account age  13mo", "┃   nes ok"),
            (
                "Joined       2025-09-30",
                "┃ 3 likes · 1 repost · 2 replies · 0 quotes · open post ↗",
            ),
            ("Avatar       yes", ""),
            ("Posts        800", &"─".repeat(67)),
            ("Followers    1200", ""),
            ("Following    300", "Recent posts"),
            ("Posts/day    2.0", ""),
            ("Fol. ratio   4.0", "2d ago · reply"),
            ("", "  An older post by the same author"),
            ("Writes about birds. https://alice.example/birds", ""),
            (
                "and more words to make the bio wrap around.",
                &"─".repeat(67),
            ),
            ("", ""),
            ("", "3d ago"),
            ("", "  Another"),
        ];
        for (i, (l, rt)) in expected.iter().enumerate() {
            let want = if rt.is_empty() {
                l.to_string()
            } else {
                format!("{l:<52}{rt}")
            };
            assert_eq!(r[i], want.trim_end(), "row {i}");
        }
        let hints = a.hint_lines();
        assert_eq!(&r[30 - hints.len()..], hints.as_slice());
        assert_eq!(
            hints,
            ["← → prev/next · ↑ ↓ scroll · esc back · o open · b/f/k decide · ? help · q quit"]
        );
        // the current post (also in the author's recent posts) is not repeated there
        assert_eq!(
            r.iter()
                .filter(|l| l.contains("First post with a link"))
                .count(),
            1
        );

        let url = "https://example.com/a/very/long/path/that/needs/wrapping/over/lines";
        let want = [
            LinkRegion {
                x: 0,
                y: 4,
                len: 14,
                url: "https://bsky.app/profile/alice.test".into(),
            },
            LinkRegion {
                x: 56,
                y: 5,
                len: 64,
                url: url.into(),
            },
            LinkRegion {
                x: 56,
                y: 6,
                len: 3,
                url: url.into(),
            },
            LinkRegion {
                x: 98,
                y: 7,
                len: 11,
                url: "https://bsky.app/profile/alice.test/post/p1".into(),
            },
            LinkRegion {
                x: 20,
                y: 15,
                len: 27,
                url: "https://alice.example/birds".into(),
            },
        ];
        // a wrapped URL keeps one link per fragment, all to the full URL
        assert_eq!(links, want);
    }

    #[test]
    fn narrow_terminals_stack_the_panels() {
        let a = loaded_app(70, 42);
        let (r, links) = rows(&a);
        assert_eq!(
            &r[2..5],
            ["Alice Example  1 of 3", "@alice.test", "open profile ↗"]
        );
        let bio = r
            .iter()
            .position(|l| l.starts_with("Writes about"))
            .unwrap();
        assert_eq!(
            r[bio + 2],
            "",
            "a blank row separates the profile from the posts"
        );
        assert_eq!(r[bio + 3], "▸ This post · 1 of 3");
        assert!(r.iter().all(|l| l.chars().count() <= 70));
        assert!(
            links
                .iter()
                .any(|l| l.url.ends_with("/post/p1") && l.x >= 40),
            "{links:?}"
        );
    }

    #[test]
    fn loading_placeholders_until_the_profile_and_posts_arrive() {
        let mut a = app(120, 30);
        a.in_post = true;
        let (r, _) = rows(&a);
        assert!(r.iter().any(|l| l.contains("⣾ loading profile…")));
        assert!(r.iter().any(|l| l.contains("⣾ loading posts…")));
        assert!(a.needs_spin());
        a.profiles.insert(
            "did:a".into(),
            ProfileSlot::Loaded(Box::new(profile("did:a", "alice.test"))),
        );
        a.posts.insert("did:a".into(), PostsSlot::Loaded(vec![]));
        let (r, _) = rows(&a);
        assert!(r.iter().any(|l| l.contains("(no posts)")));
        assert!(!a.needs_spin());
    }

    #[test]
    fn profile_facts_follow_the_data() {
        let mut a = loaded_app(120, 30);
        let mut p = profile("did:a", "alice.test");
        p.avatar.clear();
        p.follows_count = 0;
        p.description = "  ".into();
        p.viewer.followed_by = "at://x".into();
        p.viewer.following = "at://y".into();
        p.created_at = (now().wall - Cd::hours(5)).to_rfc3339();
        a.profiles
            .insert("did:a".into(), ProfileSlot::Loaded(Box::new(p)));
        let text = rows(&a).0.join("\n");
        assert!(text.contains("Avatar       no"));
        assert!(
            !text.contains("Fol. ratio") && !text.contains("Posts/day"),
            "no ratio without follows, no rate under a day"
        );
        assert!(
            text.contains("Relation     follows you")
                && text.contains("● you follow them")
                && text.contains("(no bio)")
        );
        assert!(text.contains("Account age  5h"));
        a.state
            .entries
            .insert("did:a".into(), crate::store::Entry::now("a", "kept"));
        assert!(
            rows(&a).0.join("\n").contains("● kept")
                && !rows(&a).0.join("\n").contains("you follow them")
        );
    }

    #[test]
    fn reply_quote_card_images_and_repost_context_in_the_post_panel() {
        let mut a = loaded_app(120, 40);
        {
            let it = &mut a.items[0];
            it.by = "bob.test".into();
            it.reposted_at = (now().wall - Cd::minutes(7)).to_rfc3339();
            it.like = "at://like".into();
            it.post.reply = true;
            it.post.parent_handle = "carl.test".into();
            it.post.parent_text = " the parent text ".into();
            it.post.quote = "@dee.test: quoted words".into();
            it.post.attach = vec!["▣×2 two cats".into()];
            it.post.link = Some(LinkCard {
                uri: "https://card.example/z".into(),
                title: "A Card".into(),
            });
            it.post.images = vec!["https://cdn/1.jpg".into(), "https://cdn/2.jpg".into()];
        }
        let text = rows(&a)
            .0
            .iter()
            .map(|l| l[52.min(l.len())..].to_string())
            .collect::<Vec<_>>()
            .join("\n");
        for want in [
            "↻ Reposted by @bob.test · 7m ago",
            "┃ 5m ago · reply",
            "┃   ↳ replying to @carl.test: the parent text",
            "┃   ▣×2 two cats",
            "┃   ↗ A Card https://card.example/z",
            "┃   ▎ @dee.test: quoted words",
            "┃   image 1: https://cdn/1.jpg",
            "┃   image 2: https://cdn/2.jpg",
            "┃ ♥ 3 likes (you liked this) · 1 repost · 2 replies",
        ] {
            assert!(text.contains(want), "missing {want:?} in:\n{text}");
        }
    }

    #[test]
    fn scroll_indicator_and_window() {
        let mut a = loaded_app(120, 16);
        a.posts.insert(
            "did:a".into(),
            PostsSlot::Loaded(
                (0..12)
                    .map(|i| {
                        post(
                            &format!("r{i}"),
                            &format!("recent number {i}"),
                            Cd::days(i + 2),
                        )
                        .post
                    })
                    .collect(),
            ),
        );
        let (r, _) = rows(&a);
        assert!(!r[0].contains('%'), "no [pct%] in title: {}", r[0]);
        assert!(r.iter().any(|l| l.contains("This post · 1 of 3")));
        let bar_x = (a.panel_widths().0 + 2) as u16;
        let mut buf_top = Buffer::empty(Rect::new(0, 0, a.width, a.height));
        render(&a, &mut buf_top, now());
        assert_eq!(buf_top[(bar_x, 2)].symbol(), "┃", "thumb starts at top");

        a.scroll = 6;
        let (r, _) = rows(&a);
        assert!(
            !r.iter().any(|l| l.contains("This post")),
            "scrolled past the top of the panel"
        );
        assert!(!r[0].contains('%'), "no [pct%] in title: {}", r[0]);
        a.scroll = 10_000;
        let (r, _) = rows(&a);
        assert!(!r[0].contains('%'), "no [pct%] in title: {}", r[0]);
        assert!(
            r.iter().any(|l| l.contains("recent number 11")),
            "the end is reachable"
        );
        let mut buf_end = Buffer::empty(Rect::new(0, 0, a.width, a.height));
        render(&a, &mut buf_end, now());
        let vis = a.right_avail(now()).min(16 - 4);
        assert_eq!(
            buf_end[(bar_x, 2 + vis as u16 - 1)].symbol(),
            "┃",
            "thumb reaches bottom"
        );
        assert_eq!(buf_end[(bar_x, 2)].symbol(), "│", "track shown above thumb");
    }

    #[test]
    fn picker_replaces_the_status_row_and_scrolls() {
        use crate::tui::picker::PickLink;
        let mut a = loaded_app(100, 30);
        a.status = "ignored while picking".into();
        a.picking = Some(
            (0..8)
                .map(|i| PickLink {
                    label: format!("link {i}"),
                    url: format!("https://e/{i}"),
                })
                .collect(),
        );
        a.pick_index = 0;
        let r = rows(&a).0;
        assert_eq!(
            &r[23..29],
            [
                "open:",
                "▸ link 0",
                "  link 1",
                "  link 2",
                "  link 3",
                "  link 4"
            ]
        );
        assert_eq!(r[29], "↑ ↓ select · enter open · esc cancel");
        a.pick_index = 6;
        let r = rows(&a).0;
        assert_eq!(
            &r[24..29],
            ["  link 2", "  link 3", "  link 4", "  link 5", "▸ link 6"]
        );
    }

    #[test]
    fn recent_posts_separates_consecutive_multi_paragraph_posts() {
        let mut a = loaded_app(120, 36);
        let p1 = crate::bsky::Post {
            text: "First paragraph.\n\nSecond paragraph.".into(),
            created_at: (now().wall - chrono::Duration::days(2)).to_rfc3339(),
            ..Default::default()
        };
        let p2 = crate::bsky::Post {
            text: "Next post.".into(),
            created_at: (now().wall - chrono::Duration::days(3)).to_rfc3339(),
            ..Default::default()
        };
        a.posts
            .insert("did:a".into(), PostsSlot::Loaded(vec![p1, p2]));

        for name in crate::tui::theme::NAMES {
            for color in [true, false] {
                a.theme = Theme::named(name, true, color);
                let (r, _) = rows(&a);
                let rp = r.iter().position(|l| l.ends_with("Recent posts")).unwrap();
                let sep_count = r[rp..]
                    .iter()
                    .filter(|l| l.contains(&"─".repeat(67)))
                    .count();
                assert_eq!(sep_count, 1, "{name} color={color}");
            }
        }
    }
}

#[cfg(test)]
mod action_tests {
    use super::*;
    use crate::bsky::Profile;
    use crate::tui::actions::{ActMsg, UndoEntry};
    use crate::tui::feed::{FollowsBrowser, Msg};
    use crate::tui::theme::Theme;
    use chrono::{TimeZone, Utc};
    use std::time::Duration;

    fn now() -> Now {
        Now {
            mono: std::time::Instant::now(),
            wall: Utc.with_ymd_and_hms(2026, 11, 4, 12, 0, 0).unwrap(),
        }
    }

    fn app() -> FeedApp {
        let mut a = FeedApp::new(
            Theme::named("dark", true, true),
            Duration::from_secs(30),
            "did:me",
            "me.test",
            crate::store::State::new(tempfile::tempdir().unwrap().keep().join("state.json")),
        );
        a.follow_loading = false;
        let mut it = FeedItem {
            uri: "at://did:a/app.bsky.feed.post/p".into(),
            ..Default::default()
        };
        it.author = Profile {
            did: "did:a".into(),
            handle: "alice.test".into(),
            display_name: "Alice".into(),
            ..Default::default()
        };
        it.post.text = "hello".into();
        it.post.created_at = (now().wall - chrono::Duration::minutes(2)).to_rfc3339();
        a.items = vec![it];
        a.on_msg(Msg::Resize(80, 24), now());
        a
    }

    fn rows(a: &FeedApp) -> Vec<String> {
        let mut buf = Buffer::empty(Rect::new(0, 0, a.width, a.height));
        render(a, &mut buf, now());
        buffer_text(&buf)
    }

    fn account(handle: &str, name: &str, bio: &str) -> Profile {
        Profile {
            did: format!("did:{handle}"),
            handle: format!("{handle}.test"),
            display_name: name.into(),
            description: bio.into(),
            ..Default::default()
        }
    }

    fn browser(accounts: Vec<Profile>, cursor: &str, selected: usize) -> FollowsBrowser {
        FollowsBrowser {
            req: 1,
            actor: Profile {
                did: "did:a".into(),
                handle: "alice.test".into(),
                ..Default::default()
            },
            accounts,
            cursor: cursor.into(),
            selected,
            loading: false,
            loaded: true,
        }
    }

    #[test]
    fn follows_browser_two_panel_layout_and_links() {
        use crate::tui::feed::{PostsSlot, ProfileSlot};
        let mut a = app();
        a.on_msg(Msg::Resize(120, 24), now());
        let mut p1 = account("x1", "Ex One", "Writes about birds.");
        p1.avatar = "https://cdn/x1.jpg".into();
        p1.created_at = (now().wall - chrono::Duration::days(400)).to_rfc3339();
        p1.followers_count = 42;
        p1.follows_count = 7;
        p1.posts_count = 100;
        let p2 = account("x2", "Ex Two", "Bio two");
        a.profiles
            .insert("did:x1".into(), ProfileSlot::Loaded(Box::new(p1.clone())));
        let recent = crate::bsky::Post {
            text: "A recent post by ex one".into(),
            created_at: (now().wall - chrono::Duration::hours(2)).to_rfc3339(),
            ..Default::default()
        };
        a.posts
            .insert("did:x1".into(), PostsSlot::Loaded(vec![recent]));
        a.follows = Some(browser(vec![p1, p2], "more", 0));

        let mut buf = Buffer::empty(Rect::new(0, 0, a.width, a.height));
        let links = render(&a, &mut buf, now());
        let r = buffer_text(&buf);
        assert_eq!(r[0], "🦀  rsbsky 🦋    Accounts followed by @alice.test");
        assert_eq!(r[2], format!("{:<52}Recent posts", "Ex One  1 of 2+"));
        assert_eq!(r[3], "@x1.test");
        assert_eq!(r[4], format!("{:<52}2h ago", "open profile ↗"));
        assert_eq!(r[5], format!("{:<52}  A recent post by ex one", ""));
        assert!(r.iter().any(|l| l.starts_with("Account age  13mo")));
        assert!(r.iter().any(|l| l.starts_with("Followers    42")));
        assert!(r.iter().any(|l| l.starts_with("Writes about birds.")));
        assert!(
            links
                .iter()
                .any(|l| { l.x == 0 && l.y == 4 && l.url == "https://bsky.app/profile/x1.test" })
        );
        assert_eq!(
            r.last().unwrap(),
            "← → move · ↑ ↓ scroll · enter open profile · esc back · ? help"
        );

        // Without a cursor, no trailing '+' is shown.
        a.follows.as_mut().unwrap().cursor.clear();
        assert!(rows(&a)[2].starts_with("Ex One  1 of 2  "));
    }

    #[test]
    fn follows_browser_states() {
        use crate::tui::feed::PostsSlot;
        let mut a = app();
        let mut b = browser(vec![], "", 0);
        b.loaded = false;
        b.loading = true;
        a.spin_frame = 0;
        a.follows = Some(b.clone());
        assert_eq!(rows(&a)[2], "⣾ loading…");
        b.loading = false;
        b.loaded = true;
        a.follows = Some(b.clone());
        assert_eq!(rows(&a)[2], "No accounts found.");

        // Scrollable recent posts draw the panel scrollbar without [pct%] in the header.
        a.on_msg(Msg::Resize(120, 16), now());
        a.follows = Some(browser(vec![account("x1", "One", "")], "", 0));
        a.posts.insert(
            "did:x1".into(),
            PostsSlot::Loaded(
                (0..12)
                    .map(|i| crate::bsky::Post {
                        text: format!("recent {i}"),
                        created_at: (now().wall - chrono::Duration::days(i + 1)).to_rfc3339(),
                        ..Default::default()
                    })
                    .collect(),
            ),
        );
        let r = rows(&a);
        assert!(!r[0].contains('%'), "no [pct%] in title: {}", r[0]);
        let mut buf = Buffer::empty(Rect::new(0, 0, a.width, a.height));
        render(&a, &mut buf, now());
        let bar_x = (a.panel_widths().0 + 2) as u16;
        assert_eq!(buf[(bar_x, 2)].symbol(), "┃");
        assert!(
            r.iter().any(|l| l.contains("loading profile…")),
            "profile placeholder shown until loaded"
        );

        a.err = Some("load following: boom".into());
        let r = rows(&a);
        assert!(r.iter().any(|l| l == "error: load following: boom"));
        assert_eq!(r.last().unwrap(), "R retry · esc back");
    }

    #[test]
    fn follows_browser_stacks_on_narrow_terminal() {
        use crate::tui::feed::{PostsSlot, ProfileSlot};
        let mut a = app();
        a.on_msg(Msg::Resize(70, 32), now());
        let p = account("x1", "Ex One", "Bio line");
        a.profiles
            .insert("did:x1".into(), ProfileSlot::Loaded(Box::new(p.clone())));
        let recent = crate::bsky::Post {
            text: "recent".into(),
            created_at: (now().wall - chrono::Duration::minutes(10)).to_rfc3339(),
            ..Default::default()
        };
        a.posts
            .insert("did:x1".into(), PostsSlot::Loaded(vec![recent]));
        a.follows = Some(browser(vec![p], "c", 0));
        let r = rows(&a);
        assert_eq!(r[0], "🦀  rsbsky 🦋    Accounts followed by @alice.test");
        assert_eq!(r[2], "Ex One  1 of 1+");
        let rp = r.iter().position(|l| l == "Recent posts").unwrap();
        assert!(rp > 2 && r[rp - 1].is_empty());
        assert!(r.iter().all(|l| l.chars().count() <= 70));
    }

    #[test]
    fn busy_shows_the_spinner_instead_of_the_status_and_pending_shows_the_retry_hint() {
        let mut a = app();
        a.status = "finishing action before quitting…".into();
        a.busy = true;
        a.spin_frame = 2;
        let r = rows(&a);
        assert!(r.iter().any(|l| l == "⣻ working…"));
        assert!(
            !r.iter().any(|l| l.contains("finishing action")),
            "as in Go, the spinner replaces the status"
        );
        a.busy = false;
        let e = UndoEntry {
            tab: crate::tui::feed::TabId::Following,
            idx: 0,
            profile: a.items[0].author.clone(),
            decision: "blocked".into(),
            record: String::new(),
            prev: None,
        };
        a.pending = Some(ActMsg {
            undo: e,
            is_undo: false,
            is_unfollow: false,
            new_uri: String::new(),
            lifted: false,
            err: None,
        });
        a.status = "action completed; decision has not been saved".into();
        a.err = Some("save decision: disk full (press r to retry saving)".into());
        let r = rows(&a);
        let n = r.len();
        assert_eq!(
            r[n - 3],
            "error: save decision: disk full (press r to retry saving)"
        );
        assert_eq!(r[n - 2], "action completed; decision has not been saved");
        assert_eq!(
            r[n - 1],
            "r retry saving (actions and quit wait for a successful save)"
        );
    }

    #[test]
    fn decision_tags_and_busy_selection() {
        let mut a = app();
        a.state.entries.insert(
            "did:a".into(),
            crate::store::Entry::now("alice.test", "followed"),
        );
        assert_eq!(rows(&a)[2], "▸ 2m    Alice (@alice.test) followed");
        a.state.entries.insert(
            "did:a".into(),
            crate::store::Entry::now("alice.test", "blocked"),
        );
        assert!(rows(&a)[2].ends_with(" blocked"));
    }
}

#[cfg(test)]
mod tab_and_review_tests {
    use super::*;
    use crate::app::RepostCtx;
    use crate::bsky::{Post, PostStats, Profile};
    use crate::store::Entry;
    use crate::tui::feed::{Msg, PostsSlot, ProfileSlot};
    use crate::tui::theme::Theme;
    use chrono::{Duration as Cd, TimeZone, Utc};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::collections::HashMap;
    use std::time::Duration;

    fn now() -> Now {
        Now {
            mono: std::time::Instant::now(),
            wall: Utc.with_ymd_and_hms(2026, 11, 4, 12, 0, 0).unwrap(),
        }
    }

    fn prof(did: &str, handle: &str, name: &str) -> Profile {
        Profile {
            did: did.into(),
            handle: handle.into(),
            display_name: name.into(),
            description: format!("Bio for {name}"),
            avatar: "https://cdn/av.jpg".into(),
            created_at: (now().wall - Cd::days(400)).to_rfc3339(),
            followers_count: 100,
            follows_count: 50,
            posts_count: 200,
            ..Default::default()
        }
    }

    fn draw_tb(a: &FeedApp) -> (Buffer, Vec<String>, Vec<LinkRegion>) {
        let backend = TestBackend::new(a.width, a.height);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut links = Vec::new();
        terminal
            .draw(|f| {
                links = render(a, f.buffer_mut(), now());
            })
            .unwrap();
        let buf = terminal.backend().buffer().clone();
        let lines = buffer_text(&buf);
        (buf, lines, links)
    }

    fn feed_app_with_reposts(w: u16, h: u16) -> FeedApp {
        let mut a = FeedApp::new_feed(
            Theme::named("dark", true, true),
            Duration::from_secs(30),
            false,
            "did:me",
            "me.test",
            crate::store::State::new(tempfile::tempdir().unwrap().keep().join("state.json")),
        );
        a.follow_loading = false;
        a.loading = false;
        a.on_msg(Msg::Resize(w, h), now());

        let p0 = prof("did:c0", "c0.test", "Carol");
        let p1 = prof("did:c1", "c1.test", "Dave");
        let mut it = FeedItem {
            uri: "at://did:c0/app.bsky.feed.post/rp1".into(),
            author: p0.clone(),
            stats: PostStats {
                likes: 4,
                reposts: 2,
                replies: 1,
                quotes: 0,
            },
            ..Default::default()
        };
        it.post.text = "A reposted post worth reviewing".into();
        it.post.created_at = (now().wall - Cd::minutes(15)).to_rfc3339();
        let older = Post {
            text: "An older post by Carol".into(),
            created_at: (now().wall - Cd::days(2)).to_rfc3339(),
            ..Default::default()
        };
        let mut ctxs = HashMap::new();
        ctxs.insert(
            "did:c0".into(),
            RepostCtx {
                post: it.post.clone(),
                item: it,
                by: vec!["r1.test".into(), "r2.test".into()],
            },
        );
        a.list = vec![p0.clone(), p1];
        a.ctxs = Some(ctxs);
        a.profiles
            .insert("did:c0".into(), ProfileSlot::Loaded(Box::new(p0.clone())));
        a.posts.insert(
            "did:c0".into(),
            PostsSlot::Loaded(vec![a.ctxs.as_ref().unwrap()["did:c0"].post.clone(), older]),
        );
        a
    }

    #[test]
    fn multi_tab_bar_styling_counts_and_scroll_pos() {
        let mut a = feed_app_with_reposts(120, 20);
        let mut extra = FeedItem {
            uri: "at://did:n/app.bsky.feed.post/n1".into(),
            ..Default::default()
        };
        extra.post.text = "n1".into();
        a.new_posts = vec![extra.clone(), extra];
        a.refresh_err = Some("down".into());

        // Following active: underlined heading, Reposts dim.
        let (buf, lines, _) = draw_tb(&a);
        assert_eq!(
            lines[0],
            "🦀  rsbsky 🦋    Following (+2 new)   Reposts (2)   ⚠ refresh failed"
        );
        // The snapshot includes one cell for each emoji's trailing padding.
        let column = |label| {
            let start = lines[0].find(label).unwrap();
            lines[0][..start].chars().count() as u16
        };
        let fol_x = column("Following");
        let rep_x = column("Reposts (2)");
        let warn_x = column("⚠ refresh failed");
        assert!(
            buf[(fol_x, 0)]
                .style()
                .add_modifier
                .contains(Modifier::UNDERLINED)
        );
        assert_eq!(buf[(fol_x, 0)].style().fg, a.theme.heading);
        assert!(
            !buf[(rep_x, 0)]
                .style()
                .add_modifier
                .contains(Modifier::UNDERLINED)
        );
        assert_eq!(buf[(rep_x, 0)].style().fg, a.theme.dim);
        assert_eq!(buf[(warn_x, 0)].style().fg, a.theme.warn);

        // Switching to Reposts flips underline/dim and shows the scrollbar instead of [pct%].
        a.tab = 1;
        a.posts.insert(
            "did:c0".into(),
            PostsSlot::Loaded(
                (0..10)
                    .map(|i| Post {
                        text: format!("older {i}"),
                        created_at: (now().wall - Cd::days(i + 2)).to_rfc3339(),
                        ..Default::default()
                    })
                    .collect(),
            ),
        );
        let (buf, lines, _) = draw_tb(&a);
        assert_eq!(
            lines[0],
            "🦀  rsbsky 🦋    Following (+2 new)   Reposts (2)   ⚠ refresh failed"
        );
        let bar_x = (a.panel_widths().0 + 2) as u16;
        assert_eq!(buf[(bar_x, 2)].symbol(), "┃");
        assert!(
            !buf[(fol_x, 0)]
                .style()
                .add_modifier
                .contains(Modifier::UNDERLINED)
        );
        assert_eq!(buf[(fol_x, 0)].style().fg, a.theme.dim);
        assert!(
            buf[(rep_x, 0)]
                .style()
                .add_modifier
                .contains(Modifier::UNDERLINED)
        );
        assert_eq!(buf[(rep_x, 0)].style().fg, a.theme.heading);
    }

    #[test]
    fn reposts_tab_loading_active_badges_and_caught_up() {
        let mut a = feed_app_with_reposts(120, 26);
        a.tab = 1;
        a.loading = true;
        let (_, lines, _) = draw_tb(&a);
        assert_eq!(lines[0], "🦀  rsbsky 🦋    Following   Reposts");
        assert_eq!(lines[2], "⣾ loading…");

        a.loading = false;
        let (_, lines, links) = draw_tb(&a);
        assert_eq!(lines[0], "🦀  rsbsky 🦋    Following   Reposts (2)");
        assert_eq!(
            lines[2],
            format!("{:<52}Reposted by @r1.test, @r2.test", "Carol  1 of 2")
        );
        assert!(lines.iter().any(|l| l.contains("▸ Reposted post")));
        assert!(
            lines
                .iter()
                .any(|l| l.contains("┃   A reposted post worth reviewing"))
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("┃ 4 likes · 2 reposts · 1 reply · 0 quotes · open post ↗"))
        );
        assert!(lines.iter().any(|l| l.contains("Recent posts")));
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.contains("A reposted post worth reviewing"))
                .count(),
            1,
            "reposted post is omitted from Recent posts"
        );
        assert!(lines.iter().any(|l| l.contains("An older post by Carol")));
        assert!(
            links
                .iter()
                .any(|l| l.url == "https://bsky.app/profile/c0.test/post/rp1")
        );
        let hints = a.hint_lines().join(" ");
        assert!(
            hints.contains("b/f/k/s decide")
                && hints.contains("tab switch")
                && hints.contains("? help")
        );

        // Handled-state badges render in the left panel.
        for (decision, badge) in [
            ("blocked", "● blocked"),
            ("followed", "● followed"),
            ("kept", "● kept"),
            ("skipped", "● skipped"),
        ] {
            a.state
                .entries
                .insert("did:c0".into(), Entry::now("c0.test", decision));
            let (_, lines, _) = draw_tb(&a);
            assert!(
                lines.iter().any(|l| l.starts_with(badge)),
                "missing {badge} in {lines:?}"
            );
        }

        // Caught-up state.
        a.idx = a.list.len();
        let (buf, lines, _) = draw_tb(&a);
        assert_eq!(lines[2], "All caught up — nothing new. (← to go back)");
        assert_eq!(buf[(0, 2)].style().fg, a.theme.ok);
    }

    #[test]
    fn review_mode_single_tab_loading_active_badges_and_caught_up() {
        let mut a = FeedApp::new_review(
            Theme::named("dark", true, true),
            false,
            "did:me",
            "me.test",
            crate::store::State::new(tempfile::tempdir().unwrap().keep().join("state.json")),
        );
        a.on_msg(Msg::Resize(120, 18), now());

        // Loading state
        let (_, lines, _) = draw_tb(&a);
        assert_eq!(lines[0], "🦀  rsbsky 🦋  review");
        assert_eq!(lines[2], "⣾ loading…");

        // Active follower: Recent posts only (no Reposted by / Reposted post)
        let f0 = prof("did:f0", "f0.test", "Fiona");
        let f1 = prof("did:f1", "f1.test", "Greg");
        a.loading = false;
        a.list = vec![f0.clone(), f1];
        a.profiles
            .insert("did:f0".into(), ProfileSlot::Loaded(Box::new(f0)));
        a.posts.insert(
            "did:f0".into(),
            PostsSlot::Loaded(
                (0..10)
                    .map(|i| Post {
                        text: format!("follower post {i}"),
                        created_at: (now().wall - Cd::hours(i + 1)).to_rfc3339(),
                        ..Default::default()
                    })
                    .collect(),
            ),
        );
        let (buf, lines, _) = draw_tb(&a);
        assert_eq!(lines[0], "🦀  rsbsky 🦋  review");
        let bar_x = (a.panel_widths().0 + 2) as u16;
        assert_eq!(buf[(bar_x, 2)].symbol(), "┃");
        assert_eq!(lines[2], format!("{:<50}┃ Recent posts", "Fiona  1 of 2"));
        let all = lines.join("\n");
        assert!(!all.contains("Reposted by") && !all.contains("Reposted post"));
        let hints = a.hint_lines().join(" ");
        assert!(
            hints.contains("b/f/k/s decide")
                && hints.contains("? help")
                && !hints.contains("tab switch")
                && !hints.contains("R refresh")
                && !hints.contains("open link"),
            "{hints}"
        );

        // Badges in review mode
        a.state
            .entries
            .insert("did:f0".into(), Entry::now("f0.test", "skipped"));
        let (_, lines, _) = draw_tb(&a);
        assert!(lines.iter().any(|l| l.starts_with("● skipped")));

        // Caught-up state
        a.idx = 2;
        let (buf, lines, _) = draw_tb(&a);
        assert_eq!(lines[2], "All caught up — nothing new. (← to go back)");
        assert_eq!(buf[(0, 2)].style().fg, a.theme.ok);
    }
}

#[cfg(test)]
mod commit_tests {
    use super::*;
    use crate::store::State;
    use crate::tui::theme::Theme;

    #[test]
    fn commit_is_right_aligned_and_dropped_when_the_title_needs_the_room() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = FeedApp::new_feed(
            Theme::named("dark", true, true),
            std::time::Duration::ZERO,
            false,
            "did:me",
            "me.test",
            State::new(dir.path().join("state.json")),
        );
        a.commit = "abc1234+";
        for (w, shown) in [(80u16, true), (36, false)] {
            let mut buf = Buffer::empty(Rect::new(0, 0, w, 10));
            a.width = w;
            a.height = 10;
            render(&a, &mut buf, Now::current());
            let first = &buffer_text(&buf)[0];
            assert!(first.starts_with("🦀  rsbsky 🦋    Following"), "{first}");
            assert_eq!(first.ends_with("abc1234+"), shown, "width {w}: {first}");
        }
    }
}

#[cfg(test)]
mod compose_and_posts_tests {
    use super::*;
    use crate::bsky::{Post, Profile};
    use crate::tui::feed::{CheckOutcome, Effect, Msg, PostsSlot};
    use crate::tui::theme::Theme;
    use chrono::{Duration as Cd, TimeZone, Utc};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::time::Duration;

    fn now() -> Now {
        Now {
            mono: std::time::Instant::now(),
            wall: Utc.with_ymd_and_hms(2026, 11, 4, 12, 0, 0).unwrap(),
        }
    }

    fn item(rkey: &str, did: &str, handle: &str, text: &str) -> FeedItem {
        let mut it = FeedItem {
            uri: format!("at://{did}/app.bsky.feed.post/{rkey}"),
            author: Profile {
                did: did.into(),
                handle: handle.into(),
                display_name: handle.into(),
                ..Default::default()
            },
            ..Default::default()
        };
        it.post.text = text.into();
        it.post.created_at = (now().wall - Cd::minutes(5)).to_rfc3339();
        it
    }

    fn draw_tb(a: &FeedApp) -> (Buffer, Vec<String>) {
        let backend = TestBackend::new(a.width, a.height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| {
                render(a, f.buffer_mut(), now());
            })
            .unwrap();
        let buf = terminal.backend().buffer().clone();
        let lines = buffer_text(&buf);
        (buf, lines)
    }

    fn feed_app(w: u16, h: u16) -> FeedApp {
        let mut a = FeedApp::new_feed(
            Theme::named("dark", true, true),
            Duration::from_secs(30),
            false,
            "did:me",
            "me.test",
            crate::store::State::new(tempfile::tempdir().unwrap().keep().join("state.json")),
        );
        a.follow_loading = false;
        a.loading = false;
        a.on_msg(Msg::Resize(w, h), now());
        a.items = vec![
            item("p1", "did:alice", "alice.test", "hello\nworld \x1b[31m!"),
            item("p2", "did:bob", "bob.test", "something to share"),
        ];
        a
    }

    #[test]
    fn compose_new_post_placeholder_typing_overflow_and_posting_spinner() {
        let mut a = feed_app(60, 16);
        a.start_compose(None, None);
        let (buf, lines) = draw_tb(&a);
        assert_eq!(lines[0], "🦀  rsbsky 🦋    Following   Reposts (0)");
        assert_eq!(lines[2], "New post");
        assert_eq!(lines[4], "What's up?");
        assert!(
            buf[(0, 4)]
                .style()
                .add_modifier
                .contains(Modifier::REVERSED)
        );
        assert_eq!(buf[(1, 4)].style().fg, a.theme.dim);
        assert_eq!(lines[6], "0/300");
        assert_eq!(buf[(0, 6)].style().fg, a.theme.dim);
        assert_eq!(lines[15], "enter post · esc cancel");

        // Typing updates text, cursor position, and counter.
        a.input.set_value("hello");
        a.input.move_left();
        let (buf, lines) = draw_tb(&a);
        assert_eq!(lines[4], "hello");
        assert!(
            buf[(4, 4)]
                .style()
                .add_modifier
                .contains(Modifier::REVERSED)
        );
        assert_eq!(lines[6], "5/300");

        // Over 300 graphemes turns counter red (err_style).
        a.input.set_value("a".repeat(301));
        let (buf, lines) = draw_tb(&a);
        assert_eq!(lines[6], "301/300");
        assert_eq!(buf[(0, 6)].style().fg, a.theme.error);
        assert!(
            lines[4].chars().count() <= 60,
            "long input windows horizontally: {}",
            lines[4]
        );

        // Busy while composing shows posting spinner, suppresses status, and omits [pct%].
        a.input.set_value("hi");
        a.status = "hidden while composing".into();
        a.busy = true;
        a.spin_frame = 1;
        a.in_post = true;
        let (_, lines) = draw_tb(&a);
        assert_eq!(lines[0], "🦀  rsbsky 🦋    Following   Reposts (0)");
        assert_eq!(lines[14], "⣽ posting…");
        assert!(!lines.iter().any(|l| l.contains("hidden while composing")));
    }

    #[test]
    fn compose_reply_and_share_headers_sanitization_and_hints() {
        let mut a = feed_app(80, 18);
        let reply_target = a.items[0].clone();
        a.start_compose(Some(reply_target), None);
        let (_, lines) = draw_tb(&a);
        assert_eq!(lines[2], "Reply to @alice.test");
        assert_eq!(lines[3], "▎ hello world !");
        assert_eq!(lines[5], "What's up?");
        assert_eq!(lines[7], "0/300");
        assert_eq!(lines[17], "enter reply · esc cancel");

        let share_target = a.items[1].clone();
        a.start_compose(None, Some(share_target));
        let (_, lines) = draw_tb(&a);
        assert_eq!(lines[2], "Share @bob.test's post");
        assert_eq!(lines[3], "▎ something to share");
        assert_eq!(
            lines[4],
            "Add a comment to quote it, or leave it empty to repost as is."
        );
        assert_eq!(lines[6], "What's up?");
        assert_eq!(lines[8], "0/300");
        assert_eq!(
            lines[17],
            "enter share (no comment: plain repost) · esc cancel"
        );
    }

    #[test]
    fn posts_single_tab_view_header_refresh_indicator_and_own_delete_hint() {
        let mut a = FeedApp::new_posts(
            Theme::named("dark", true, true),
            Duration::from_secs(30),
            "did:me",
            "me.test",
            crate::store::State::new(tempfile::tempdir().unwrap().keep().join("state.json")),
        );
        a.follow_loading = false;
        a.on_msg(Msg::Resize(120, 18), now());
        a.items = vec![item("own1", "did:me", "me.test", "my own post")];

        let (_, lines) = draw_tb(&a);
        assert_eq!(lines[0], "🦀  rsbsky 🦋  posts");
        let hints = a.hint_lines().join(" ");
        for want in ["d delete", "n new post", "R refresh", "? help", "q quit"] {
            assert!(hints.contains(want), "missing {want:?} in {hints}");
        }
        assert!(!hints.contains("tab switch"), "{hints}");

        // Refresh indicator appears on single-tab header.
        a.new_posts = vec![
            item("n1", "did:me", "me.test", "new 1"),
            item("n2", "did:me", "me.test", "new 2"),
        ];
        assert_eq!(draw_tb(&a).1[0], "🦀  rsbsky 🦋  posts (+2 new)");
        a.new_posts.clear();

        // Scrollable detail view shows scrollbar instead of [pct%] on single-tab header.
        a.in_post = true;
        a.posts.insert(
            "did:me".into(),
            PostsSlot::Loaded(
                (0..12)
                    .map(|i| Post {
                        text: format!("own recent {i}"),
                        created_at: (now().wall - Cd::hours(i + 1)).to_rfc3339(),
                        ..Default::default()
                    })
                    .collect(),
            ),
        );
        let (buf, lines) = draw_tb(&a);
        assert_eq!(lines[0], "🦀  rsbsky 🦋  posts");
        let bar_x = (a.panel_widths().0 + 2) as u16;
        assert_eq!(buf[(bar_x, 2)].symbol(), "┃");
    }

    #[test]
    fn posts_view_shows_and_clears_refresh_failed_warning() {
        let mut a = FeedApp::new_posts(
            Theme::named("dark", true, true),
            Duration::from_secs(30),
            "did:me",
            "me.test",
            crate::store::State::new(tempfile::tempdir().unwrap().keep().join("state.json")),
        );
        a.on_msg(Msg::Resize(120, 18), now());

        // Loading and empty states match docs/compat.md.
        assert_eq!(draw_tb(&a).1[2], "⣾ loading timeline…");
        a.follow_loading = false;
        assert_eq!(draw_tb(&a).1[2], "Your timeline is empty.");

        a.items = vec![item("own1", "did:me", "me.test", "my own post")];

        // Trigger a background check and fail it.
        let eff = a.on_msg(Msg::RefreshTick, now());
        let id = eff
            .iter()
            .find_map(|e| match e {
                Effect::Check {
                    id, manual: false, ..
                } => Some(*id),
                _ => None,
            })
            .expect("background check effect");
        a.on_msg(
            Msg::Check {
                id,
                manual: false,
                result: Err("down".into()),
            },
            now(),
        );
        let (buf, lines) = draw_tb(&a);
        assert_eq!(lines[0], "🦀  rsbsky 🦋  posts   ⚠ refresh failed");
        let warn_x = lines[0].chars().position(|c| c == '⚠').unwrap() as u16;
        assert_eq!(buf[(warn_x, 0)].style().fg, a.theme.warn);

        // Coexists with the (+N new) indicator.
        a.new_posts = vec![item("n1", "did:me", "me.test", "new 1")];
        assert_eq!(
            draw_tb(&a).1[0],
            "🦀  rsbsky 🦋  posts (+1 new)   ⚠ refresh failed"
        );

        // A subsequent successful background check clears the warning.
        let eff = a.on_msg(Msg::RefreshTick, now());
        let id = eff
            .iter()
            .find_map(|e| match e {
                Effect::Check {
                    id, manual: false, ..
                } => Some(*id),
                _ => None,
            })
            .expect("second background check effect");
        a.on_msg(
            Msg::Check {
                id,
                manual: false,
                result: Ok(CheckOutcome {
                    items: vec![],
                    gap: false,
                }),
            },
            now(),
        );
        assert!(a.refresh_err.is_none());
        let header = &draw_tb(&a).1[0];
        assert!(!header.contains("⚠ refresh failed"), "{header}");
        assert_eq!(header, "🦀  rsbsky 🦋  posts");
    }

    #[test]
    fn status_renders_warn_then_dim_then_clears_and_respects_motion_and_sticky() {
        let t0 = now();
        let draw_at = |a: &FeedApp, t: Now| {
            let mut buf = Buffer::empty(Rect::new(0, 0, a.width, a.height));
            render(a, &mut buf, t);
            let lines = buffer_text(&buf);
            (buf, lines)
        };
        let status_row =
            |lines: &[String], needle: &str| lines.iter().position(|l| l.contains(needle));

        // Motion on: warn at t0, dim at t0 + 3s, cleared at t0 + 4s.
        let mut a = FeedApp::new_feed(
            Theme::named("dark", true, true),
            Duration::from_secs(30),
            false,
            "did:me",
            "me.test",
            crate::store::State::new(tempfile::tempdir().unwrap().keep().join("state.json")),
        );
        a.follow_loading = false;
        a.loading = false;
        a.on_msg(Msg::Resize(100, 12), t0);
        a.items = vec![item("1", "did:a", "a.test", "hi")];
        a.set_status("liked", t0);
        let (buf, lines) = draw_at(&a, t0);
        let y = status_row(&lines, "liked").expect("status visible at t0");
        assert_eq!(buf[(0, y as u16)].style().fg, a.theme.warn);

        let t3 = t0.plus(crate::tui::feed::STATUS_DIM_AFTER);
        let (buf, lines) = draw_at(&a, t3);
        let y = status_row(&lines, "liked").expect("status still visible while dimmed at 3s");
        assert_eq!(buf[(0, y as u16)].style().fg, a.theme.dim);

        let t4 = t0.plus(crate::tui::feed::STATUS_DIM_AFTER + crate::tui::feed::STATUS_CLEAR_AFTER);
        let (_, lines) = draw_at(&a, t4);
        assert!(status_row(&lines, "liked").is_none());

        // Motion off: warn before 3s, disappears at 3s without dimming.
        a.motion = false;
        a.set_status("liked", t0);
        let (buf, lines) = draw_at(&a, t0.plus(Duration::from_secs(2)));
        let y = status_row(&lines, "liked").expect("status visible at 2s");
        assert_eq!(buf[(0, y as u16)].style().fg, a.theme.warn);
        let (_, lines) = draw_at(&a, t3);
        assert!(status_row(&lines, "liked").is_none());

        // Sticky confirmation prompt stays warn at t0 + 60s.
        a.motion = true;
        a.set_sticky_status("Unfollow @a.test? Press u again to confirm.");
        let (buf, lines) = draw_at(&a, t0.plus(Duration::from_secs(60)));
        let y = status_row(&lines, "Unfollow @a.test?").expect("sticky prompt stays visible");
        assert_eq!(buf[(0, y as u16)].style().fg, a.theme.warn);
    }

    #[test]
    fn like_pulse_renders_in_selected_unselected_and_detail_views() {
        let t0 = now();
        let draw_at = |a: &FeedApp, t: Now| {
            let mut buf = Buffer::empty(Rect::new(0, 0, a.width, a.height));
            render(a, &mut buf, t);
            let lines = buffer_text(&buf);
            (buf, lines)
        };
        let heart_pos = |lines: &[String], row_needle: &str| {
            let y = lines.iter().position(|l| l.contains(row_needle)).unwrap();
            let x = width(lines[y].split('♥').next().unwrap());
            (x as u16, y as u16)
        };

        let mut a = FeedApp::new_feed(
            Theme::named("dark", true, true),
            Duration::from_secs(30),
            false,
            "did:me",
            "me.test",
            crate::store::State::new(tempfile::tempdir().unwrap().keep().join("state.json")),
        );
        a.follow_loading = false;
        a.loading = false;
        a.on_msg(Msg::Resize(110, 24), t0);
        let mut p0 = item("p0", "did:a", "a.test", "selected");
        p0.like = "at://did:me/app.bsky.feed.like/l0".into();
        let mut p1 = item("p1", "did:b", "b.test", "unselected");
        p1.like = "at://did:me/app.bsky.feed.like/l1".into();
        a.items = vec![p0.clone(), p1.clone()];
        a.like_pulses.insert(p0.uri.clone(), t0.mono);
        a.like_pulses.insert(p1.uri.clone(), t0.mono);

        // At t0: selected and unselected rows pulse bright + bold; selected keeps sel_bg.
        let (buf, lines) = draw_at(&a, t0);
        let (x0, y0) = heart_pos(&lines, "a.test");
        let st0 = buf[(x0, y0)].style();
        assert_eq!(st0.fg, Some(a.theme.like_pulse[0]));
        assert_eq!(st0.bg, a.theme.sel_bg);
        assert!(st0.add_modifier.contains(Modifier::BOLD));

        let (x1, y1) = heart_pos(&lines, "b.test");
        let st1 = buf[(x1, y1)].style();
        assert_eq!(st1.fg, Some(a.theme.like_pulse[0]));
        assert!(st1.add_modifier.contains(Modifier::BOLD));

        // After LIKE_PULSE_FOR: both settle back to normal styles.
        let t_end = t0.plus(crate::tui::feed::LIKE_PULSE_FOR);
        let (buf, lines) = draw_at(&a, t_end);
        let (x0, y0) = heart_pos(&lines, "a.test");
        assert_eq!(buf[(x0, y0)].style().fg, a.theme.sel_style().fg);
        let (x1, y1) = heart_pos(&lines, "b.test");
        assert_eq!(buf[(x1, y1)].style().fg, a.theme.error);

        // Detail panel heart pulses at t0 and settles at t_end.
        a.in_post = true;
        let (buf, lines) = draw_at(&a, t0);
        let (xd, yd) = heart_pos(&lines, "(you liked this)");
        let std = buf[(xd, yd)].style();
        assert_eq!(std.fg, Some(a.theme.like_pulse[0]));
        assert!(std.add_modifier.contains(Modifier::BOLD));
        let (buf, lines) = draw_at(&a, t_end);
        let (xd, yd) = heart_pos(&lines, "(you liked this)");
        assert_eq!(buf[(xd, yd)].style().fg, a.theme.error);

        // Off with BSKYBAN_MOTION=0 and NO_COLOR.
        a.motion = false;
        let (buf, lines) = draw_at(&a, t0);
        let (xd, yd) = heart_pos(&lines, "(you liked this)");
        assert_eq!(buf[(xd, yd)].style().fg, a.theme.error);

        a.motion = true;
        a.theme = Theme::named("dark", true, false);
        let (buf, lines) = draw_at(&a, t0);
        let (xd, yd) = heart_pos(&lines, "(you liked this)");
        assert_eq!(buf[(xd, yd)].style().fg, Some(ratatui::style::Color::Reset));
    }
}

#[cfg(test)]
mod scrollbar_and_help_tests {
    use super::*;
    use crate::bsky::{Post, Profile};
    use crate::tui::feed::{FollowsBrowser, Msg, PostsSlot, ProfileSlot};
    use crate::tui::theme::{NAMES, Theme};
    use chrono::{Duration as Cd, TimeZone, Utc};
    use std::time::Duration;

    fn now() -> Now {
        Now {
            mono: std::time::Instant::now(),
            wall: Utc.with_ymd_and_hms(2026, 11, 4, 12, 0, 0).unwrap(),
        }
    }

    fn prof(did: &str, handle: &str, name: &str) -> Profile {
        Profile {
            did: did.into(),
            handle: handle.into(),
            display_name: name.into(),
            description: "Bio line with https://example.com/bio".into(),
            avatar: "https://cdn/av.jpg".into(),
            created_at: (now().wall - Cd::days(400)).to_rfc3339(),
            followers_count: 100,
            follows_count: 50,
            posts_count: 200,
            ..Default::default()
        }
    }

    fn long_posts(n: usize) -> Vec<Post> {
        (0..n)
            .map(|i| Post {
                text: format!(
                    "post {i} with a long URL https://example.com/very/long/path/segment/{i}/end/here/ok"
                ),
                created_at: (now().wall - Cd::hours(i as i64 + 1)).to_rfc3339(),
                ..Default::default()
            })
            .collect()
    }

    fn draw_buf(a: &FeedApp) -> (Buffer, Vec<String>, Vec<LinkRegion>) {
        let mut buf = Buffer::empty(Rect::new(0, 0, a.width, a.height));
        let links = render(a, &mut buf, now());
        let lines = buffer_text(&buf);
        (buf, lines, links)
    }

    fn detail_app(w: u16, h: u16, post_count: usize) -> FeedApp {
        let mut a = FeedApp::new_feed(
            Theme::named("dark", true, true),
            Duration::from_secs(30),
            false,
            "did:me",
            "me.test",
            crate::store::State::new(tempfile::tempdir().unwrap().keep().join("state.json")),
        );
        a.follow_loading = false;
        a.loading = false;
        let p = prof("did:a", "alice.test", "Alice");
        let mut it = FeedItem {
            uri: "at://did:a/app.bsky.feed.post/p1".into(),
            author: p.clone(),
            ..Default::default()
        };
        it.post.text = "Selected post".into();
        it.post.created_at = (now().wall - Cd::minutes(5)).to_rfc3339();
        a.items = vec![it];
        a.in_post = true;
        a.profiles
            .insert("did:a".into(), ProfileSlot::Loaded(Box::new(p)));
        a.posts
            .insert("did:a".into(), PostsSlot::Loaded(long_posts(post_count)));
        a.on_msg(Msg::Resize(w, h), now());
        a
    }

    #[test]
    fn scrollbar_thumb_math_covers_edges_and_small_viewports() {
        assert_eq!(scrollbar_thumb(10, 10, 0), (0, 0));
        assert_eq!(scrollbar_thumb(5, 10, 0), (0, 0));
        assert_eq!(scrollbar_thumb(10, 0, 0), (0, 0));
        // Minimal overflow keeps thumb strictly smaller than track when view >= 2.
        let (s0, len) = scrollbar_thumb(11, 10, 0);
        assert_eq!(s0, 0);
        assert!((1..=9).contains(&len), "len={len}");
        assert_eq!(scrollbar_thumb(11, 10, 1).0, 10 - len);
        // Single-row viewport clamps thumb length to 1.
        assert_eq!(scrollbar_thumb(5, 1, 0), (0, 1));
        assert_eq!(scrollbar_thumb(5, 1, 4), (0, 1));
        // Middle offset sits between top and bottom.
        let (mid, mlen) = scrollbar_thumb(100, 10, 45);
        assert_eq!(mlen, 1);
        assert!(mid > 0 && mid < 9, "mid={mid}");
    }

    #[test]
    fn scrollbar_side_by_side_and_stacked_never_cover_text_or_links() {
        // Side-by-side at 120 cols: bar sits in gap col lw + 2, absent when content fits.
        let a_fit = detail_app(120, 40, 1);
        let (buf, lines, _) = draw_buf(&a_fit);
        let bar_x = (a_fit.panel_widths().0 + 2) as u16;
        assert!(!lines[0].contains('%'));
        assert!(
            (2..35).all(|y| buf[(bar_x, y)].symbol() == " "),
            "no scrollbar when fitting"
        );

        let mut a_120 = detail_app(120, 20, 20);
        let (buf, lines, links) = draw_buf(&a_120);
        assert!(!lines[0].contains('%'));
        assert_eq!(buf[(bar_x, 2)].symbol(), "┃");
        assert!(
            links.iter().all(|l| bar_x < l.x || bar_x >= l.x + l.len),
            "scrollbar must not overlap links: bar_x={bar_x} links={links:?}"
        );
        a_120.scroll = 1000;
        let (buf, _, _) = draw_buf(&a_120);
        let vis = a_120.right_avail(now()).min(20 - 4);
        assert_eq!(buf[(bar_x, 2)].symbol(), "│");
        assert_eq!(buf[(bar_x, 2 + vis as u16 - 1)].symbol(), "┃");

        // Stacked at 80 cols: bar sits in col 79 beside posts only, never over profile or links.
        let mut a_80 = detail_app(80, 30, 20);
        let (buf, lines, links) = draw_buf(&a_80);
        assert!(!lines[0].contains('%'));
        let posts_top = lines
            .iter()
            .position(|l| l.starts_with("▸ This post"))
            .unwrap() as u16;
        assert!(
            (2..posts_top).all(|y| buf[(79, y)].symbol() == " "),
            "profile rows must not have a scrollbar"
        );
        assert_eq!(buf[(79, posts_top)].symbol(), "┃");
        assert!(
            links.iter().all(|l| l.x + l.len <= 78),
            "stacked links must stay clear of gap col 78 and scrollbar col 79: {links:?}"
        );
        assert!(
            (posts_top..27).all(|y| buf[(78, y)].symbol() == " "),
            "gap col 78 must stay empty beside posts"
        );
        a_80.scroll = 1000;
        let (buf, _, _) = draw_buf(&a_80);
        assert_eq!(buf[(79, posts_top)].symbol(), "│");
    }

    #[test]
    fn scrollbar_works_in_reposts_review_follows_and_all_themes_and_no_color() {
        // Follows browser stacked at 80 cols.
        let mut a = detail_app(80, 30, 20);
        a.in_post = false;
        a.follows = Some(FollowsBrowser {
            req: 1,
            actor: prof("did:a", "alice.test", "Alice"),
            accounts: vec![prof("did:a", "alice.test", "Alice")],
            cursor: String::new(),
            selected: 0,
            loading: false,
            loaded: true,
        });
        let (buf, lines, links) = draw_buf(&a);
        let rp_top = lines
            .iter()
            .position(|l| l.starts_with("Recent posts"))
            .unwrap() as u16;
        assert_eq!(buf[(79, rp_top)].symbol(), "┃");
        assert!(links.iter().all(|l| l.x + l.len <= 78));

        // Reposts tab side-by-side at 120 cols.
        a.follows = None;
        a.list = vec![prof("did:a", "alice.test", "Alice")];
        a.tab = 1;
        a.on_msg(Msg::Resize(120, 20), now());
        let (buf, lines, _) = draw_buf(&a);
        assert!(!lines[0].contains('%'));
        assert_eq!(buf[((a.panel_widths().0 + 2) as u16, 2)].symbol(), "┃");

        // Review mode stacked at 80 cols.
        let mut r = FeedApp::new_review(
            Theme::named("dark", true, true),
            false,
            "did:me",
            "me.test",
            crate::store::State::new(tempfile::tempdir().unwrap().keep().join("state.json")),
        );
        r.loading = false;
        r.list = vec![prof("did:f", "f.test", "Fiona")];
        r.profiles.insert(
            "did:f".into(),
            ProfileSlot::Loaded(Box::new(prof("did:f", "f.test", "Fiona"))),
        );
        r.posts
            .insert("did:f".into(), PostsSlot::Loaded(long_posts(20)));
        r.on_msg(Msg::Resize(80, 30), now());
        let (buf, lines, _) = draw_buf(&r);
        let rp_top = lines
            .iter()
            .position(|l| l.starts_with("Recent posts"))
            .unwrap() as u16;
        assert_eq!(buf[(79, rp_top)].symbol(), "┃");

        // All 6 themes and NO_COLOR draw bold ┃ thumb and │ track.
        for name in NAMES {
            for color in [true, false] {
                let mut t = detail_app(120, 20, 20);
                t.theme = Theme::named(name, true, color);
                let (buf, _, _) = draw_buf(&t);
                let bar_x = (t.panel_widths().0 + 2) as u16;
                let thumb = &buf[(bar_x, 2)];
                assert_eq!(thumb.symbol(), "┃", "{name} color={color}");
                assert!(
                    thumb.style().add_modifier.contains(Modifier::BOLD),
                    "{name} color={color}"
                );
                assert_eq!(buf[(bar_x, 15)].symbol(), "│", "{name} color={color}");
            }
        }
    }

    #[test]
    fn help_overlay_renders_at_80_and_120_and_clears_links() {
        // Following tab at 80 and 120 columns fits two columns with full descriptions.
        for w in [80u16, 120u16] {
            let mut a = detail_app(w, 24, 3);
            a.show_help = true;
            let (_buf, lines, links) = draw_buf(&a);
            assert!(links.is_empty(), "help overlay suppresses OSC 8 links");
            let joined = lines.join("\n");
            for want in [
                "┌─ Help ",
                "Navigate",
                "move or scroll",
                "open / close post",
                "switch tab",
                "Moderate",
                "block / follow / keep",
                "unfollow / undo",
                "browse follows",
                "Posts & Links",
                "share / quote / repost",
                "like / unlike",
                "delete own post",
                "open link picker",
                "open images",
                "General",
                "toggle this help",
                "quit",
                "Press any key to close",
            ] {
                assert!(
                    joined.contains(want),
                    "width={w} missing {want:?}:\n{joined}"
                );
            }
            assert!(!joined.contains("skip"), "Following tab has no skip");
            assert!(lines.iter().all(|l| width(l) <= w as usize));
        }

        // Reposts tab at 80 columns fits two columns without clipping and lists skip, not open/close or delete.
        let mut rep = detail_app(80, 24, 3);
        rep.list = vec![prof("did:a", "alice.test", "Alice")];
        rep.tab = 1;
        rep.show_help = true;
        let (_buf, lines, _) = draw_buf(&rep);
        let joined = lines.join("\n");
        for want in [
            "scroll posts",
            "block/follow/keep/skip",
            "share / quote / repost",
            "open link picker",
            "open images",
            "toggle this help",
            "quit",
            "Press any key to close",
        ] {
            assert!(
                joined.contains(want),
                "reposts 80x24 missing {want:?}:\n{joined}"
            );
        }
        assert!(!joined.contains("open / close post"));
        assert!(!joined.contains("delete own post"));

        // Narrow 75x24 uses compact single-column fallback so all groups and close hint fit.
        let mut narrow = detail_app(75, 24, 3);
        narrow.show_help = true;
        let (_buf, lines, _) = draw_buf(&narrow);
        let joined = lines.join("\n");
        for want in [
            "Navigate",
            "Moderate",
            "Posts & Links",
            "links / images",
            "General",
            "help / quit",
            "Press any key to close",
        ] {
            assert!(joined.contains(want), "75x24 missing {want:?}:\n{joined}");
        }

        // Very short terminal shows a visible truncation indicator and keeps the close hint.
        let mut short = detail_app(75, 12, 3);
        short.show_help = true;
        let (_buf, lines, _) = draw_buf(&short);
        let joined = lines.join("\n");
        assert!(joined.contains("… (more keys"), "short 75x12:\n{joined}");
        assert!(joined.contains("Press any key to close"));

        // Tiny terminal does not panic.
        let mut tiny = detail_app(6, 4, 1);
        tiny.show_help = true;
        let _ = draw_buf(&tiny);

        // Follows browser shows its own concise group.
        let mut f = detail_app(80, 24, 1);
        f.follows = Some(FollowsBrowser {
            req: 1,
            actor: prof("did:a", "alice.test", "Alice"),
            accounts: vec![],
            cursor: String::new(),
            selected: 0,
            loading: false,
            loaded: true,
        });
        f.show_help = true;
        let (_, lines, _) = draw_buf(&f);
        let joined = lines.join("\n");
        assert!(joined.contains("Follows browser") && joined.contains("open profile"));
    }

    #[test]
    fn post_body_uses_normal_foreground_contrast_while_metadata_stays_dim() {
        use ratatui::style::Color;
        for w in [80u16, 120u16] {
            for name in NAMES {
                for color in [true, false] {
                    // Unselected list-view post body uses base foreground; age, quote, and (no text) stay dim.
                    let mut a = detail_app(w, 24, 1);
                    a.in_post = false;
                    let mut second = a.items[0].clone();
                    second.uri = "at://did:b/post/2".into();
                    second.author = prof("did:b", "bob.test", "Bob");
                    second.post.text = "second post text".into();
                    second.post.quote = "quoted line".into();
                    second.post.created_at = (now().wall - Cd::minutes(2)).to_rfc3339();
                    let mut third = a.items[0].clone();
                    third.uri = "at://did:c/post/3".into();
                    third.author = prof("did:c", "carol.test", "Carol");
                    third.post.text = String::new();
                    third.post.quote = String::new();
                    a.items.push(second);
                    a.items.push(third);
                    a.theme = Theme::named(name, true, color);
                    let (buf, lines, _) = draw_buf(&a);

                    let expected_base = a.theme.text.or(Some(Color::Reset));
                    let expected_dim = a.theme.dim.or(Some(Color::Reset));

                    let body_y = lines
                        .iter()
                        .position(|l| l.contains("second post text"))
                        .unwrap() as u16;
                    let body_x = lines[body_y as usize].find("second").unwrap() as u16;
                    assert_eq!(
                        buf[(body_x, body_y)].style().fg,
                        expected_base,
                        "list body fg width={w} theme={name} color={color}"
                    );

                    let age_y = lines.iter().position(|l| l.contains("bob.test")).unwrap() as u16;
                    let age_x = lines[age_y as usize].find("2m").unwrap() as u16;
                    assert_eq!(
                        buf[(age_x, age_y)].style().fg,
                        expected_dim,
                        "list age fg width={w} theme={name} color={color}"
                    );

                    let quote_y = lines
                        .iter()
                        .position(|l| l.contains("quoted line"))
                        .unwrap() as u16;
                    let quote_x = lines[quote_y as usize].find("quoted").unwrap() as u16;
                    assert_eq!(
                        buf[(quote_x, quote_y)].style().fg,
                        expected_dim,
                        "list quote fg width={w} theme={name} color={color}"
                    );

                    let empty_y =
                        lines.iter().position(|l| l.contains("(no text)")).unwrap() as u16;
                    let empty_x = lines[empty_y as usize].find("(no text)").unwrap() as u16;
                    assert_eq!(
                        buf[(empty_x, empty_y)].style().fg,
                        expected_dim,
                        "list (no text) fg width={w} theme={name} color={color}"
                    );

                    // Detail view Recent posts body uses base foreground; post header stays dim.
                    let mut d = detail_app(w, 50, 3);
                    d.theme = Theme::named(name, true, color);
                    let (buf, lines, _) = draw_buf(&d);
                    let rp_body_y = lines
                        .iter()
                        .position(|l| l.contains("post 0 with a long URL"))
                        .unwrap() as u16;
                    let rp_body_x = lines[rp_body_y as usize].find("post 0").unwrap() as u16;
                    assert_eq!(
                        buf[(rp_body_x, rp_body_y)].style().fg,
                        expected_base,
                        "recent post body fg width={w} theme={name} color={color}"
                    );

                    let rp_head_y = rp_body_y - 1;
                    let rp_head_x = lines[rp_head_y as usize].find("ago").unwrap() as u16;
                    assert_eq!(
                        buf[(rp_head_x, rp_head_y)].style().fg,
                        expected_dim,
                        "recent post header fg width={w} theme={name} color={color}"
                    );
                }
            }
        }
    }
}
