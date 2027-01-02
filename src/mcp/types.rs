//! Typed, schema-described input and output models for the read-only MCP tools.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::bsky::{FeedItem, LinkCard, Post, PostStats, Profile};
use crate::store::audit::{AuditView, Snapshot};
use crate::termtext::sanitize;

// ---- Inputs ----

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListFollowersArgs {
    /// Maximum number of followers to examine on one PDS page (default 50, range 1..=100).
    pub limit: Option<usize>,
    /// Opaque continuation cursor returned by a previous call.
    pub cursor: Option<String>,
    /// Include already-followed and decided followers instead of filtering to new ones.
    pub all: Option<bool>,
    /// Include followers previously marked as skipped.
    pub backlog: Option<bool>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListRepostCandidatesArgs {
    /// Number of timeline pages (100 items each) to scan (default 3, range 1..=5).
    pub pages: Option<usize>,
    /// Opaque continuation cursor returned by a previous call.
    pub cursor: Option<String>,
    /// Include authors previously marked as skipped.
    pub backlog: Option<bool>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GetTimelineArgs {
    /// Maximum number of timeline items to request from the PDS (default 50, range 1..=100).
    pub limit: Option<usize>,
    /// Opaque continuation cursor returned by a previous call.
    pub cursor: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GetProfileArgs {
    /// Account handle or DID (a leading `@` is ignored).
    pub actor: String,
    /// Number of recent posts to include (default 5, range 0..=20; 0 skips fetching posts).
    pub recent_posts: Option<usize>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListOwnPostsArgs {
    /// Maximum number of feed items to examine on one PDS page (default 20, range 1..=100).
    pub limit: Option<usize>,
    /// Opaque continuation cursor returned by a previous call.
    pub cursor: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadAuditLogArgs {
    /// Maximum number of matching audit events to return (default 50, range 1..=100).
    pub limit: Option<usize>,
    /// Opaque continuation cursor returned by a previous call.
    pub cursor: Option<String>,
    /// Only events at or after this cutoff (e.g. `24h`, `7d`, or RFC 3339 timestamp).
    pub since: Option<String>,
    /// Exact action name filter (e.g. `block`, `follow`, `keep`).
    pub action: Option<String>,
    /// Handle substring or exact DID filter (a leading `@` is ignored).
    pub who: Option<String>,
}

// ---- Shared output models ----

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct McpLinkCard {
    pub uri: String,
    pub title: String,
}

impl From<&LinkCard> for McpLinkCard {
    fn from(c: &LinkCard) -> Self {
        Self {
            uri: sanitize(&c.uri),
            title: sanitize(&c.title),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct McpPostStats {
    pub likes: i64,
    pub reposts: i64,
    pub replies: i64,
    pub quotes: i64,
}

impl From<PostStats> for McpPostStats {
    fn from(s: PostStats) -> Self {
        Self {
            likes: s.likes,
            reposts: s.reposts,
            replies: s.replies,
            quotes: s.quotes,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct McpProfile {
    pub did: String,
    pub handle: String,
    pub display_name: String,
    pub description: String,
    pub avatar: String,
    pub created_at: String,
    pub followers_count: i64,
    pub follows_count: i64,
    pub posts_count: i64,
    pub following: bool,
    pub followed_by: bool,
    pub blocking: bool,
    pub local_decision: Option<String>,
}

impl McpProfile {
    pub fn from_profile(p: &Profile, local_decision: Option<String>) -> Self {
        Self {
            did: sanitize(&p.did),
            handle: sanitize(&p.handle),
            display_name: sanitize(&p.display_name),
            description: sanitize(&p.description),
            avatar: sanitize(&p.avatar),
            created_at: sanitize(&p.created_at),
            followers_count: p.followers_count,
            follows_count: p.follows_count,
            posts_count: p.posts_count,
            following: !p.viewer.following.is_empty(),
            followed_by: !p.viewer.followed_by.is_empty(),
            blocking: !p.viewer.blocking.is_empty(),
            local_decision: local_decision.map(|d| sanitize(&d)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct McpPostSummary {
    pub text: String,
    pub created_at: String,
    pub reply: bool,
    pub repost: bool,
    pub attachments: Vec<String>,
    pub link: Option<McpLinkCard>,
    pub quote: Option<String>,
    pub quote_uri: Option<String>,
    pub quote_link: Option<McpLinkCard>,
    pub images: Vec<String>,
    pub parent_handle: Option<String>,
    pub parent_text: Option<String>,
}

fn non_empty_sanitized(s: &str) -> Option<String> {
    if s.is_empty() {
        None
    } else {
        Some(sanitize(s))
    }
}

impl From<&Post> for McpPostSummary {
    fn from(p: &Post) -> Self {
        Self {
            text: sanitize(&p.text),
            created_at: sanitize(&p.created_at),
            reply: p.reply,
            repost: p.repost,
            attachments: p.attach.iter().map(|a| sanitize(a)).collect(),
            link: p.link.as_ref().map(McpLinkCard::from),
            quote: non_empty_sanitized(&p.quote),
            quote_uri: non_empty_sanitized(&p.quote_uri),
            quote_link: p.quote_link.as_ref().map(McpLinkCard::from),
            images: p.images.iter().map(|u| sanitize(u)).collect(),
            parent_handle: non_empty_sanitized(&p.parent_handle),
            parent_text: non_empty_sanitized(&p.parent_text),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct McpFeedItem {
    pub uri: String,
    pub cid: String,
    pub url: String,
    pub author_did: String,
    pub author_handle: String,
    pub author_display_name: String,
    pub reposted_by: Option<String>,
    pub reposted_at: Option<String>,
    pub liked: bool,
    pub reposted: bool,
    pub stats: McpPostStats,
    pub post: McpPostSummary,
}

impl From<&FeedItem> for McpFeedItem {
    fn from(it: &FeedItem) -> Self {
        Self {
            uri: sanitize(&it.uri),
            cid: sanitize(&it.cid),
            url: sanitize(&it.post_url()),
            author_did: sanitize(&it.author.did),
            author_handle: sanitize(&it.author.handle),
            author_display_name: sanitize(&it.author.display_name),
            reposted_by: non_empty_sanitized(&it.by),
            reposted_at: non_empty_sanitized(&it.reposted_at),
            liked: !it.like.is_empty(),
            reposted: !it.repost.is_empty(),
            stats: McpPostStats::from(it.stats),
            post: McpPostSummary::from(&it.post),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct McpRepostCandidate {
    pub did: String,
    pub handle: String,
    pub display_name: String,
    pub description: String,
    pub followers_count: i64,
    pub follows_count: i64,
    pub posts_count: i64,
    pub reposted_by: Vec<String>,
    pub post: McpPostSummary,
}

impl McpRepostCandidate {
    pub fn from_parts(p: &Profile, by: &[String], post: &Post) -> Self {
        Self {
            did: sanitize(&p.did),
            handle: sanitize(&p.handle),
            display_name: sanitize(&p.display_name),
            description: sanitize(&p.description),
            followers_count: p.followers_count,
            follows_count: p.follows_count,
            posts_count: p.posts_count,
            reposted_by: by.iter().map(|h| sanitize(h)).collect(),
            post: McpPostSummary::from(post),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct McpAuditSnapshot {
    pub created_at: String,
    pub posts: Option<i64>,
    pub followers: Option<i64>,
    pub following: Option<i64>,
    pub avatar: bool,
    pub bio: String,
}

impl From<Snapshot> for McpAuditSnapshot {
    fn from(s: Snapshot) -> Self {
        Self {
            created_at: sanitize(&s.created_at),
            posts: s.posts,
            followers: s.followers,
            following: s.following,
            avatar: s.avatar,
            bio: sanitize(&s.bio),
        }
    }
}

/// Sanitized audit event projection omitting free-form `detail` and `error` fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct McpAuditEvent {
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
    pub snapshot: Option<McpAuditSnapshot>,
}

impl From<AuditView> for McpAuditEvent {
    fn from(v: AuditView) -> Self {
        Self {
            ts: sanitize(&v.ts),
            action: sanitize(&v.action),
            did: sanitize(&v.did),
            handle: sanitize(&v.handle),
            source: sanitize(&v.source),
            via: sanitize(&v.via),
            record: sanitize(&v.record),
            prev: sanitize(&v.prev),
            dry_run: v.dry_run,
            ok: v.ok,
            snapshot: v.snapshot.map(McpAuditSnapshot::from),
        }
    }
}

// ---- Tool output envelopes (all root JSON objects) ----

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ListFollowersOutput {
    pub items: Vec<McpProfile>,
    pub next_cursor: Option<String>,
    pub truncated: bool,
    pub omitted_oversized: usize,
    pub warning: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ListRepostCandidatesOutput {
    pub items: Vec<McpRepostCandidate>,
    pub next_cursor: Option<String>,
    pub truncated: bool,
    pub omitted_oversized: usize,
    pub warning: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct GetTimelineOutput {
    pub items: Vec<McpFeedItem>,
    pub next_cursor: Option<String>,
    pub truncated: bool,
    pub omitted_oversized: usize,
    pub warning: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct GetProfileOutput {
    pub profile: McpProfile,
    pub recent_posts: Vec<McpPostSummary>,
    pub truncated: bool,
    pub warning: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ListOwnPostsOutput {
    pub items: Vec<McpFeedItem>,
    pub next_cursor: Option<String>,
    pub truncated: bool,
    pub omitted_oversized: usize,
    pub warning: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ReadAuditLogOutput {
    pub events: Vec<McpAuditEvent>,
    pub next_cursor: Option<String>,
    pub truncated: bool,
    pub omitted_oversized: usize,
    pub warning: Option<String>,
}
