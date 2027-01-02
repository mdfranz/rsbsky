//! Bluesky XRPC client and the data model parsed from its responses.

pub mod client;
pub mod feed;
pub mod post;
pub mod profile;
pub mod records;
pub mod session;

pub use client::{Client, Error, ErrorCode};
pub use feed::{FeedItem, PostRef, PostStats, ReplyRef, Repost};
pub use post::{LinkCard, Post};
pub use profile::{Profile, Viewer};
pub use records::{
    LIKE_COLLECTION, MAX_POST_GRAPHEMES, POST_COLLECTION, PostOptions, REPOST_COLLECTION,
    link_facets, post_grapheme_count, validate_post_text,
};
pub use session::{Credentials, Session, SessionError};

use serde::{Deserialize, Deserializer};

/// Go's JSON decoding treats `null` like a missing field; so do we.
pub fn nz<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

/// The record key at the end of an `at://` URI.
pub fn rkey(uri: &str) -> &str {
    uri.rfind('/').map_or(uri, |i| &uri[i + 1..])
}

/// An account's bsky.app page; `actor` is a handle or a DID.
pub fn profile_url(actor: &str) -> String {
    format!("https://bsky.app/profile/{actor}")
}

/// Turns `at://did/app.bsky.feed.post/rkey` into its bsky.app link.
pub fn post_url(uri: &str) -> String {
    if let Some(rest) = uri.strip_prefix("at://") {
        let parts: Vec<&str> = rest.split('/').collect();
        if parts.len() == 3 {
            return format!("{}/post/{}", profile_url(parts[0]), rkey(uri));
        }
    }
    uri.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls() {
        const URI: &str = "at://did:plc:x/app.bsky.feed.post/3k";
        assert_eq!(rkey(URI), "3k");
        assert_eq!(rkey("plain"), "plain");
        assert_eq!(
            profile_url("a.example"),
            "https://bsky.app/profile/a.example"
        );
        assert_eq!(post_url(URI), "https://bsky.app/profile/did:plc:x/post/3k");
        assert_eq!(post_url("at://x/y"), "at://x/y");
        assert_eq!(post_url("other"), "other");
    }
}
