//! Timeline and author-feed requests, and the `feedViewPost` model.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::client::{Client, Error};
use super::nz;
use super::post::{
    Facet, Post, describe_embed, embed_link, expand_links, quote_link, view_context,
};
use super::profile::Profile;

#[derive(Deserialize, Default)]
#[serde(default)]
struct FeedEntry {
    #[serde(deserialize_with = "nz")]
    post: PostView,
    #[serde(deserialize_with = "nz")]
    reply: ReplyView,
    #[serde(deserialize_with = "nz")]
    reason: Reason,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct PostView {
    #[serde(deserialize_with = "nz")]
    uri: String,
    #[serde(deserialize_with = "nz")]
    cid: String,
    #[serde(rename = "likeCount", deserialize_with = "nz")]
    like_count: i64,
    #[serde(rename = "repostCount", deserialize_with = "nz")]
    repost_count: i64,
    #[serde(rename = "replyCount", deserialize_with = "nz")]
    reply_count: i64,
    #[serde(rename = "quoteCount", deserialize_with = "nz")]
    quote_count: i64,
    #[serde(deserialize_with = "nz")]
    viewer: PostViewer,
    #[serde(deserialize_with = "nz")]
    author: Profile,
    /// Hydrated embed view.
    embed: Option<Value>,
    #[serde(deserialize_with = "nz")]
    record: Record,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct PostViewer {
    #[serde(deserialize_with = "nz")]
    like: String,
    #[serde(deserialize_with = "nz")]
    repost: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Record {
    #[serde(deserialize_with = "nz")]
    text: String,
    #[serde(rename = "createdAt", deserialize_with = "nz")]
    created_at: String,
    reply: Option<Value>,
    embed: Option<Value>,
    #[serde(deserialize_with = "nz")]
    facets: Vec<Facet>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ReplyView {
    #[serde(deserialize_with = "nz")]
    parent: ParentView,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ParentView {
    #[serde(deserialize_with = "nz")]
    author: Profile,
    #[serde(deserialize_with = "nz")]
    record: ParentRecord,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ParentRecord {
    #[serde(deserialize_with = "nz")]
    text: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Reason {
    #[serde(rename = "$type", deserialize_with = "nz")]
    ty: String,
    #[serde(deserialize_with = "nz")]
    by: Profile,
    /// When it was reposted.
    #[serde(rename = "indexedAt", deserialize_with = "nz")]
    indexed_at: String,
}

/// A strong reference to a post: AT URI plus content hash.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PostRef {
    #[serde(deserialize_with = "nz")]
    pub uri: String,
    #[serde(deserialize_with = "nz")]
    pub cid: String,
}

/// Thread root and parent references required when creating a reply record.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReplyRef {
    #[serde(deserialize_with = "nz")]
    pub root: PostRef,
    #[serde(deserialize_with = "nz")]
    pub parent: PostRef,
}

/// A post's engagement counts as the server reported them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PostStats {
    pub likes: i64,
    pub reposts: i64,
    pub replies: i64,
    pub quotes: i64,
}

/// One timeline entry: a post, its author, and who reposted it (if anyone).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FeedItem {
    pub post: Post,
    pub author: Profile,
    /// Handle of the reposter, empty for original posts.
    pub by: String,
    pub uri: String,
    pub cid: String,
    /// Thread root when the post is a reply.
    pub root: PostRef,
    /// The post it answers, when it is a reply.
    pub parent: PostRef,
    /// AT URI of your like of this post, if you liked it.
    pub like: String,
    /// AT URI of your repost of this post, if you reposted it.
    pub repost: String,
    /// When `by` reposted it (RFC 3339).
    pub reposted_at: String,
    pub stats: PostStats,
}

impl FeedItem {
    /// The post's URI and CID, which is what a like, repost, or quote points at.
    pub fn ref_(&self) -> PostRef {
        PostRef {
            uri: self.uri.clone(),
            cid: self.cid.clone(),
        }
    }

    /// The reply reference for answering this post.
    pub fn reply_to(&self) -> ReplyRef {
        let parent = self.ref_();
        let root = if self.root.uri.is_empty() {
            parent.clone()
        } else {
            self.root.clone()
        };
        ReplyRef { root, parent }
    }

    /// The post's bsky.app address, using the author's handle when known.
    pub fn post_url(&self) -> String {
        if self.author.handle.is_empty() {
            return super::post_url(&self.uri);
        }
        format!(
            "{}/post/{}",
            super::profile_url(&self.author.handle),
            super::rkey(&self.uri)
        )
    }

    /// Identifies a timeline entry: the same post can appear once per reposter.
    pub fn key(&self) -> String {
        format!("{}|{}", self.uri, self.by)
    }
}

/// A post someone you follow reposted, with its original author.
#[derive(Debug, Clone)]
pub struct Repost {
    /// The reposted post itself, for liking or replying to it.
    pub item: FeedItem,
    pub post: Post,
    /// Original author.
    pub author: Profile,
    /// Who reposted it.
    pub by: Profile,
}

impl FeedEntry {
    fn is_repost(&self) -> bool {
        self.reason.ty.ends_with("reasonRepost")
    }

    fn to_post(&self) -> Post {
        let r = &self.post.record;
        let mut p = Post {
            text: expand_links(&r.text, &r.facets),
            created_at: r.created_at.clone(),
            repost: self.is_repost(),
            reply: r.reply.is_some(),
            attach: describe_embed(&r.embed),
            link: embed_link(&r.embed),
            parent_handle: self.reply.parent.author.handle.clone(),
            parent_text: self.reply.parent.record.text.clone(),
            ..Default::default()
        };
        (p.quote, p.quote_uri, p.images) = view_context(&self.post.embed);
        p.quote_link = quote_link(&self.post.embed);
        if !p.quote.is_empty() {
            // the quote text replaces the bare "[quote post]" marker
            p.attach.retain(|s| s != "[quote post]");
        }
        p
    }

    fn item(&self) -> FeedItem {
        let refs: ReplyRef = self
            .post
            .record
            .reply
            .as_ref()
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        let p = &self.post;
        FeedItem {
            post: self.to_post(),
            author: p.author.clone(),
            by: String::new(),
            uri: p.uri.clone(),
            cid: p.cid.clone(),
            root: refs.root,
            parent: refs.parent,
            like: p.viewer.like.clone(),
            repost: p.viewer.repost.clone(),
            reposted_at: String::new(),
            stats: PostStats {
                likes: p.like_count,
                reposts: p.repost_count,
                replies: p.reply_count,
                quotes: p.quote_count,
            },
        }
    }

    fn timeline_item(&self) -> FeedItem {
        let mut it = self.item();
        if self.is_repost() {
            it.by = self.reason.by.handle.clone();
            it.reposted_at = self.reason.indexed_at.clone();
            it.post.repost = false; // this is the original post; `by` says who reposted it
        }
        it
    }
}

impl Client {
    async fn feed_page(
        &self,
        nsid: &str,
        q: &[(&str, String)],
    ) -> Result<(Vec<FeedEntry>, String), Error> {
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct Out {
            #[serde(deserialize_with = "nz")]
            feed: Vec<FeedEntry>,
            #[serde(deserialize_with = "nz")]
            cursor: String,
        }
        let out: Out = self.get(nsid, q).await?;
        Ok((out.feed, out.cursor))
    }

    /// Up to `limit` of an account's latest posts, replies and reposts included.
    pub async fn get_recent_posts(&self, actor: &str, limit: usize) -> Result<Vec<Post>, Error> {
        let q = [
            ("actor", actor.to_string()),
            ("limit", limit.to_string()),
            ("filter", "posts_with_replies".to_string()),
        ];
        let (entries, _) = self.feed_page("app.bsky.feed.getAuthorFeed", &q).await?;
        Ok(entries.iter().map(FeedEntry::to_post).collect())
    }

    /// One page of your home timeline (accounts you follow), newest first, plus the
    /// cursor for the next page (empty when there is none).
    pub async fn get_timeline(
        &self,
        cursor: &str,
        limit: usize,
    ) -> Result<(Vec<FeedItem>, String), Error> {
        let mut q = vec![("limit", limit.to_string())];
        if !cursor.is_empty() {
            q.push(("cursor", cursor.to_string()));
        }
        let (entries, next) = self.feed_page("app.bsky.feed.getTimeline", &q).await?;
        let items = entries.iter().map(FeedEntry::timeline_item).collect();
        Ok((items, next))
    }

    /// One page of an account's feed (posts, replies, and reposts), newest first, plus the
    /// cursor for the next page (empty when there is none).
    pub async fn get_author_feed(
        &self,
        actor: &str,
        cursor: &str,
        limit: usize,
    ) -> Result<(Vec<FeedItem>, String), Error> {
        let mut q = vec![
            ("actor", actor.to_string()),
            ("limit", limit.to_string()),
            ("filter", "posts_with_replies".to_string()),
        ];
        if !cursor.is_empty() {
            q.push(("cursor", cursor.to_string()));
        }
        let (entries, next) = self.feed_page("app.bsky.feed.getAuthorFeed", &q).await?;
        let items = entries.iter().map(FeedEntry::timeline_item).collect();
        Ok((items, next))
    }

    /// One page of your own posts and replies (not your reposts of other people's posts),
    /// newest first, plus the cursor for the next page.
    pub async fn get_own_posts(
        &self,
        cursor: &str,
        limit: usize,
    ) -> Result<(Vec<FeedItem>, String), Error> {
        let mut q = vec![
            ("actor", self.did.clone()),
            ("limit", limit.to_string()),
            ("filter", "posts_with_replies".to_string()),
        ];
        if !cursor.is_empty() {
            q.push(("cursor", cursor.to_string()));
        }
        let (entries, next) = self.feed_page("app.bsky.feed.getAuthorFeed", &q).await?;
        let items = entries
            .iter()
            .filter(|e| !e.is_repost())
            .map(FeedEntry::item)
            .collect();
        Ok((items, next))
    }

    /// Scans up to `pages` pages (100 items each, at least one) of your home timeline,
    /// newest first, and returns the reposts in it.
    pub async fn get_timeline_reposts(&self, pages: usize) -> Result<Vec<Repost>, Error> {
        let mut reposts = Vec::new();
        let mut cursor = String::new();
        for _ in 0..pages.max(1) {
            let mut q = vec![("limit", "100".to_string())];
            if !cursor.is_empty() {
                q.push(("cursor", cursor.clone()));
            }
            let (entries, next) = self.feed_page("app.bsky.feed.getTimeline", &q).await?;
            for e in &entries {
                if e.is_repost() {
                    reposts.push(Repost {
                        item: e.item(),
                        post: e.to_post(),
                        author: e.post.author.clone(),
                        by: e.reason.by.clone(),
                    });
                }
            }
            if next.is_empty() || entries.is_empty() {
                break;
            }
            cursor = next;
        }
        Ok(reposts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feed_item_ref_reply_to_and_post_url() {
        let mut it = FeedItem {
            uri: "at://did:plc:x/app.bsky.feed.post/3k".into(),
            cid: "cid-parent".into(),
            ..Default::default()
        };
        assert_eq!(
            it.ref_(),
            PostRef {
                uri: "at://did:plc:x/app.bsky.feed.post/3k".into(),
                cid: "cid-parent".into(),
            }
        );
        // Top-level post uses itself as both root and parent.
        let r = it.reply_to();
        assert_eq!(r.root, it.ref_());
        assert_eq!(r.parent, it.ref_());

        // Reply preserves the existing thread root.
        let root = PostRef {
            uri: "at://did:plc:r/app.bsky.feed.post/1".into(),
            cid: "cid-root".into(),
        };
        it.root = root.clone();
        let r = it.reply_to();
        assert_eq!(r.root, root);
        assert_eq!(r.parent, it.ref_());

        assert_eq!(it.post_url(), "https://bsky.app/profile/did:plc:x/post/3k");
        it.author.handle = "a.example".into();
        assert_eq!(it.post_url(), "https://bsky.app/profile/a.example/post/3k");
    }
}
