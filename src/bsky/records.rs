//! Writing to your repo: posts, replies, quotes, reposts, likes, blocks, follows, and deletes.

use std::sync::OnceLock;

use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};
use unicode_segmentation::UnicodeSegmentation;

use super::client::{Client, Error};
use super::feed::{PostRef, ReplyRef};
use super::nz;

pub const BLOCK_COLLECTION: &str = "app.bsky.graph.block";
pub const FOLLOW_COLLECTION: &str = "app.bsky.graph.follow";
pub const POST_COLLECTION: &str = "app.bsky.feed.post";
pub const LIKE_COLLECTION: &str = "app.bsky.feed.like";
pub const REPOST_COLLECTION: &str = "app.bsky.feed.repost";

/// Bluesky's post length limit in extended grapheme clusters.
pub const MAX_POST_GRAPHEMES: usize = 300;

/// Optional parts of a new post.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PostOptions {
    /// Places the post as a reply in this thread.
    pub reply: Option<ReplyRef>,
    /// Embeds this post as a quote post.
    pub quote: Option<PostRef>,
}

/// Counts extended grapheme clusters (matching Go's `uniseg.GraphemeClusterCount`).
pub fn post_grapheme_count(text: &str) -> usize {
    text.graphemes(true).count()
}

/// Returns an error when `text` is blank or exceeds [`MAX_POST_GRAPHEMES`].
pub fn validate_post_text(text: &str) -> Result<(), String> {
    if text.trim().is_empty() {
        return Err("post needs some text".into());
    }
    let n = post_grapheme_count(text);
    if n > MAX_POST_GRAPHEMES {
        return Err(format!(
            "post is {n} characters; the limit is {MAX_POST_GRAPHEMES}"
        ));
    }
    Ok(())
}

fn url_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"https?://[^\s]+").expect("url regex"))
}

/// Marks URLs in `text` as link facets using UTF-8 byte offsets.
pub fn link_facets(text: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for m in url_re().find_iter(text) {
        let trimmed = m.as_str().trim_end_matches(|c| {
            matches!(
                c,
                '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '"' | '\''
            )
        });
        let end = m.start() + trimmed.len();
        out.push(json!({
            "index": {"byteStart": m.start(), "byteEnd": end},
            "features": [{"$type": "app.bsky.richtext.facet#link", "uri": trimmed}],
        }));
    }
    out
}

/// `2006-01-02T15:04:05Z`, as Go's `time.Now().UTC().Format(time.RFC3339)`.
fn now_rfc3339() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

impl Client {
    /// Creates `record` in `collection` of your repo and returns its AT URI.
    async fn create_record(&self, collection: &str, record: Value) -> Result<String, Error> {
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct Out {
            #[serde(deserialize_with = "nz")]
            uri: String,
        }
        let out: Out = self
            .post_json(
                "com.atproto.repo.createRecord",
                &json!({
                    "repo": self.did,
                    "collection": collection,
                    "record": record,
                }),
            )
            .await?;
        Ok(out.uri)
    }

    /// Creates an `app.bsky.graph.<block|follow>` record about `did` in your repo and
    /// returns its AT URI.
    async fn create_subject_record(&self, collection: &str, did: &str) -> Result<String, Error> {
        self.create_record(
            collection,
            json!({"$type": collection, "subject": did, "createdAt": now_rfc3339()}),
        )
        .await
    }

    /// Removes the record at `uri` (`at://did/collection/rkey`) from your repo.
    async fn delete_record(&self, collection: &str, uri: &str) -> Result<(), Error> {
        let Some(i) = uri.rfind('/') else {
            return Err(Error::Api(format!("bad record uri {uri:?}")));
        };
        self.post_raw(
            "com.atproto.repo.deleteRecord",
            &json!({"repo": self.did, "collection": collection, "rkey": &uri[i + 1..]}),
        )
        .await
        .map(|_| ())
    }

    /// Publishes a text post (optionally replying to `reply`) and returns its AT URI.
    pub async fn post(&self, text: &str, reply: Option<ReplyRef>) -> Result<String, Error> {
        self.post_with(text, PostOptions { reply, quote: None })
            .await
    }

    /// Publishes a text post with optional reply and quote-post references and returns its AT URI.
    pub async fn post_with(&self, text: &str, opts: PostOptions) -> Result<String, Error> {
        let mut rec = serde_json::Map::new();
        rec.insert("$type".into(), json!(POST_COLLECTION));
        rec.insert("text".into(), json!(text));
        rec.insert("createdAt".into(), json!(now_rfc3339()));
        if let Some(reply) = opts.reply {
            rec.insert("reply".into(), serde_json::to_value(reply).unwrap());
        }
        if let Some(quote) = opts.quote {
            rec.insert(
                "embed".into(),
                json!({"$type": "app.bsky.embed.record", "record": quote}),
            );
        }
        let facets = link_facets(text);
        if !facets.is_empty() {
            rec.insert("facets".into(), Value::Array(facets));
        }
        self.create_record(POST_COLLECTION, Value::Object(rec))
            .await
    }

    /// Shares a post without a comment and returns the AT URI of the repost record.
    pub async fn repost(&self, post: &PostRef) -> Result<String, Error> {
        self.create_record(
            REPOST_COLLECTION,
            json!({"$type": REPOST_COLLECTION, "subject": post, "createdAt": now_rfc3339()}),
        )
        .await
    }

    /// Deletes the post at `uri` from your account.
    pub async fn delete_post(&self, uri: &str) -> Result<(), Error> {
        self.delete_record(POST_COLLECTION, uri).await
    }

    /// Likes a post and returns the AT URI of the like record.
    pub async fn like(&self, post: &PostRef) -> Result<String, Error> {
        self.create_record(
            LIKE_COLLECTION,
            json!({"$type": LIKE_COLLECTION, "subject": post, "createdAt": now_rfc3339()}),
        )
        .await
    }

    /// Deletes the like record identified by its AT URI.
    pub async fn unlike(&self, like_uri: &str) -> Result<(), Error> {
        self.delete_record(LIKE_COLLECTION, like_uri).await
    }

    /// Looks up one post by AT URI: returns its strong ref and your like URI (if any).
    pub async fn get_post(&self, uri: &str) -> Result<(PostRef, String), Error> {
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct Viewer {
            #[serde(deserialize_with = "nz")]
            like: String,
        }
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct PostEntry {
            #[serde(deserialize_with = "nz")]
            uri: String,
            #[serde(deserialize_with = "nz")]
            cid: String,
            #[serde(deserialize_with = "nz")]
            viewer: Viewer,
        }
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct Out {
            #[serde(deserialize_with = "nz")]
            posts: Vec<PostEntry>,
        }
        let out: Out = self
            .get("app.bsky.feed.getPosts", &[("uris", uri.to_string())])
            .await?;
        let Some(p) = out.posts.into_iter().next() else {
            return Err(Error::Api("post not found".into()));
        };
        Ok((
            PostRef {
                uri: p.uri,
                cid: p.cid,
            },
            p.viewer.like,
        ))
    }

    /// Creates a block record and returns its AT URI.
    pub async fn block(&self, did: &str) -> Result<String, Error> {
        self.create_subject_record(BLOCK_COLLECTION, did).await
    }

    /// Deletes the block record identified by its AT URI.
    pub async fn unblock(&self, block_uri: &str) -> Result<(), Error> {
        self.delete_record(BLOCK_COLLECTION, block_uri).await
    }

    /// Creates a follow record and returns its AT URI.
    pub async fn follow(&self, did: &str) -> Result<String, Error> {
        self.create_subject_record(FOLLOW_COLLECTION, did).await
    }

    /// Deletes the follow record identified by its AT URI.
    pub async fn unfollow(&self, follow_uri: &str) -> Result<(), Error> {
        self.delete_record(FOLLOW_COLLECTION, follow_uri).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_post_text_uses_grapheme_clusters() {
        assert!(validate_post_text("").is_err());
        assert!(validate_post_text("   \n\t ").is_err());
        assert!(validate_post_text(&"é".repeat(MAX_POST_GRAPHEMES)).is_ok());
        // Combining acute accent + 'e' is 1 grapheme cluster per repeat (2 chars).
        assert!(validate_post_text(&"e\u{0301}".repeat(MAX_POST_GRAPHEMES)).is_ok());
        // ZWJ family emoji counts as 1 grapheme cluster.
        assert!(validate_post_text(&"👨‍👩‍👧‍👦".repeat(MAX_POST_GRAPHEMES)).is_ok());

        let err = validate_post_text(&"x".repeat(MAX_POST_GRAPHEMES + 1)).unwrap_err();
        assert!(err.contains("301 characters"), "err={err}");
        let err = validate_post_text(&"👨‍👩‍👧‍👦".repeat(MAX_POST_GRAPHEMES + 1)).unwrap_err();
        assert!(err.contains("301 characters"), "err={err}");
    }

    #[test]
    fn link_facets_use_utf8_byte_offsets_and_trim_punctuation() {
        let text = "héllo https://example.com/a, and https://two.test/b!) done";
        let f = link_facets(text);
        assert_eq!(f.len(), 2);

        for (v, want) in [
            (&f[0], "https://example.com/a"),
            (&f[1], "https://two.test/b"),
        ] {
            let s = v["index"]["byteStart"].as_u64().unwrap() as usize;
            let e = v["index"]["byteEnd"].as_u64().unwrap() as usize;
            assert_eq!(&text[s..e], want);
            assert_eq!(v["features"][0]["uri"], want);
        }
        assert_eq!(f[0]["features"][0]["$type"], "app.bsky.richtext.facet#link");
        assert!(link_facets("no links here").is_empty());
    }
}
