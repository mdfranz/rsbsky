use std::time::Duration;

use reqwest::StatusCode;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tracing::Instrument;

use crate::termtext::sanitize;

/// The PDS error codes we tell apart. Anything else is [`ErrorCode::Other`], so that text
/// chosen by the server never reaches telemetry or a tool error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    ExpiredToken,
    InvalidToken,
    AuthenticationRequired,
    AuthFactorTokenRequired,
    AccountTakedown,
    RateLimitExceeded,
    InvalidRequest,
    InvalidSwap,
    RecordNotFound,
    NotFound,
    BlockedActor,
    BlockedByActor,
    InternalServerError,
    UpstreamFailure,
    Other,
}

impl ErrorCode {
    const KNOWN: [ErrorCode; 14] = [
        ErrorCode::ExpiredToken,
        ErrorCode::InvalidToken,
        ErrorCode::AuthenticationRequired,
        ErrorCode::AuthFactorTokenRequired,
        ErrorCode::AccountTakedown,
        ErrorCode::RateLimitExceeded,
        ErrorCode::InvalidRequest,
        ErrorCode::InvalidSwap,
        ErrorCode::RecordNotFound,
        ErrorCode::NotFound,
        ErrorCode::BlockedActor,
        ErrorCode::BlockedByActor,
        ErrorCode::InternalServerError,
        ErrorCode::UpstreamFailure,
    ];

    fn parse(s: &str) -> ErrorCode {
        Self::KNOWN
            .into_iter()
            .find(|c| c.as_str() == s)
            .unwrap_or(ErrorCode::Other)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ErrorCode::ExpiredToken => "ExpiredToken",
            ErrorCode::InvalidToken => "InvalidToken",
            ErrorCode::AuthenticationRequired => "AuthenticationRequired",
            ErrorCode::AuthFactorTokenRequired => "AuthFactorTokenRequired",
            ErrorCode::AccountTakedown => "AccountTakedown",
            ErrorCode::RateLimitExceeded => "RateLimitExceeded",
            ErrorCode::InvalidRequest => "InvalidRequest",
            ErrorCode::InvalidSwap => "InvalidSwap",
            ErrorCode::RecordNotFound => "RecordNotFound",
            ErrorCode::NotFound => "NotFound",
            ErrorCode::BlockedActor => "BlockedActor",
            ErrorCode::BlockedByActor => "BlockedByActor",
            ErrorCode::InternalServerError => "InternalServerError",
            ErrorCode::UpstreamFailure => "UpstreamFailure",
            ErrorCode::Other => "other",
        }
    }
}

/// Errors from talking to the PDS. `Display` matches Go: `nsid: message (error)`.
#[derive(Debug, Clone, thiserror::Error)]
pub enum Error {
    /// A request that could not be made or answered as asked.
    #[error("{0}")]
    Api(String),
    /// The server answered with a non-200 status.
    #[error("{message}")]
    Status { code: ErrorCode, message: String },
    /// A paged read was handed back a cursor it had already followed.
    #[error("the server repeated a pagination cursor")]
    RepeatedCursor,
    #[error("{0}")]
    Transport(String),
    #[error("{0}")]
    Decode(String),
}

pub struct Client {
    base: String,
    http: reqwest::Client,
    jwt: String,
    refresh_jwt: String,
    pub did: String,
    /// Your handle as the server reports it.
    pub handle: String,
}

impl Client {
    pub fn new(base: &str) -> Client {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .expect("HTTP client");
        Client {
            base: base.trim_end_matches('/').to_string(),
            http,
            jwt: String::new(),
            refresh_jwt: String::new(),
            did: String::new(),
            handle: String::new(),
        }
    }

    fn url(&self, nsid: &str, query: &[(&str, String)]) -> String {
        let mut u = format!("{}/xrpc/{}", self.base, nsid);
        if !query.is_empty() {
            // Go's url.Values.Encode: keys sorted, values in insertion order.
            let mut q: Vec<&(&str, String)> = query.iter().collect();
            q.sort_by(|a, b| a.0.cmp(b.0));
            u.push('?');
            u.push_str(&encode_query(&q));
        }
        u
    }

    /// Sends a request. Telemetry (when a subscriber is installed) records only the operation
    /// name, status, outcome and, for API errors, the XRPC error *code*: never the URL, query,
    /// body, tokens or error messages, which can contain handles and DIDs.
    async fn send(&self, nsid: &str, req: reqwest::RequestBuilder) -> Result<Vec<u8>, Error> {
        let span = tracing::info_span!(
            "xrpc",
            logfire.msg = %format_args!("xrpc {nsid}"),
            nsid,
            http.response.status_code = tracing::field::Empty,
            outcome = tracing::field::Empty,
            error.code = tracing::field::Empty,
        );
        self.send_inner(nsid, req, &span)
            .instrument(span.clone())
            .await
    }

    async fn send_inner(
        &self,
        nsid: &str,
        req: reqwest::RequestBuilder,
        span: &tracing::Span,
    ) -> Result<Vec<u8>, Error> {
        let req = if self.jwt.is_empty() {
            req
        } else {
            req.bearer_auth(&self.jwt)
        };
        let resp = req.send().await.map_err(|e| {
            span.record("outcome", "transport_error");
            Error::Transport(chain(&e))
        })?;
        let status = resp.status();
        span.record("http.response.status_code", status.as_u16());
        let data = resp.bytes().await.map_err(|e| {
            span.record("outcome", "transport_error");
            Error::Transport(chain(&e))
        })?;
        if status != StatusCode::OK {
            let v: Value = serde_json::from_slice(&data).unwrap_or(Value::Null);
            let field = |name: &str| -> String {
                v.as_object()
                    .and_then(|o| o.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)))
                    .and_then(|(_, v)| v.as_str())
                    .unwrap_or("")
                    .to_string()
            };
            let (err, msg) = (field("error"), field("message"));
            span.record("outcome", "api_error");
            let code = ErrorCode::parse(&err);
            if !err.is_empty() {
                span.record("error.code", code.as_str());
            }
            let message = if err.is_empty() {
                format!("{nsid}: HTTP {}", status.as_u16())
            } else {
                format!("{nsid}: {} ({})", sanitize(&msg), sanitize(&err))
            };
            return Err(Error::Status { code, message });
        }
        span.record("outcome", "ok");
        Ok(data.to_vec())
    }

    pub(crate) async fn get<T: DeserializeOwned>(
        &self,
        nsid: &str,
        query: &[(&str, String)],
    ) -> Result<T, Error> {
        let data = self
            .send(nsid, self.http.get(self.url(nsid, query)))
            .await?;
        serde_json::from_slice(&data).map_err(|e| Error::Decode(e.to_string()))
    }

    /// POSTs `body` as JSON to `nsid`; returns the raw 200 response.
    pub(crate) async fn post_raw(
        &self,
        nsid: &str,
        body: &serde_json::Value,
    ) -> Result<Vec<u8>, Error> {
        let req = self
            .http
            .post(self.url(nsid, &[]))
            .header("Content-Type", "application/json")
            .body(body.to_string());
        self.send(nsid, req).await
    }

    pub(crate) async fn post_json<T: DeserializeOwned>(
        &self,
        nsid: &str,
        body: &serde_json::Value,
    ) -> Result<T, Error> {
        let data = self.post_raw(nsid, body).await?;
        serde_json::from_slice(&data).map_err(|e| Error::Decode(e.to_string()))
    }

    pub async fn login(&mut self, identifier: &str, password: &str) -> Result<(), Error> {
        let nsid = "com.atproto.server.createSession";
        let body = serde_json::json!({"identifier": identifier, "password": password});
        let req = self
            .http
            .post(self.url(nsid, &[]))
            .header("Content-Type", "application/json")
            .body(body.to_string());
        let data = self.send(nsid, req).await?;
        let out = Tokens::parse(&data)?;
        self.jwt = out.access_jwt;
        self.refresh_jwt = out.refresh_jwt;
        self.did = out.did;
        self.handle = out.handle;
        Ok(())
    }

    /// A copy of this client holding the token pair that replaces this one's.
    pub(crate) async fn refreshed(&self) -> Result<Client, Error> {
        let nsid = "com.atproto.server.refreshSession";
        // refreshSession authenticates with the refresh token and takes no body.
        let bearer = self.with_tokens(self.refresh_jwt.clone(), String::new());
        let data = bearer
            .send(nsid, bearer.http.post(bearer.url(nsid, &[])))
            .await?;
        let out = Tokens::parse(&data)?;
        if out.access_jwt.is_empty() || out.refresh_jwt.is_empty() {
            return Err(Error::Decode(format!("{nsid}: no tokens in the response")));
        }
        Ok(self.with_tokens(out.access_jwt, out.refresh_jwt))
    }

    fn with_tokens(&self, jwt: String, refresh_jwt: String) -> Client {
        Client {
            base: self.base.clone(),
            http: self.http.clone(),
            jwt,
            refresh_jwt,
            did: self.did.clone(),
            handle: self.handle.clone(),
        }
    }
}

/// What `createSession` and `refreshSession` answer with.
#[derive(serde::Deserialize, Default)]
#[serde(default)]
struct Tokens {
    #[serde(rename = "accessJwt", deserialize_with = "super::nz")]
    access_jwt: String,
    #[serde(rename = "refreshJwt", deserialize_with = "super::nz")]
    refresh_jwt: String,
    #[serde(deserialize_with = "super::nz")]
    did: String,
    #[serde(deserialize_with = "super::nz")]
    handle: String,
}

impl Tokens {
    fn parse(data: &[u8]) -> Result<Tokens, Error> {
        serde_json::from_slice(data).map_err(|e| Error::Decode(e.to_string()))
    }
}

fn chain(e: &dyn std::error::Error) -> String {
    let mut s = e.to_string();
    let mut cur = e.source();
    while let Some(c) = cur {
        s.push_str(": ");
        s.push_str(&c.to_string());
        cur = c.source();
    }
    s
}

/// Percent-encodes like Go's `url.QueryEscape` (space becomes `+`).
fn encode_query(pairs: &[&(&str, String)]) -> String {
    fn esc(s: &str, out: &mut String) {
        for b in s.bytes() {
            match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    out.push(b as char)
                }
                b' ' => out.push('+'),
                _ => out.push_str(&format!("%{b:02X}")),
            }
        }
    }
    let mut out = String::new();
    for (i, (k, v)) in pairs.iter().map(|p| (&p.0, &p.1)).enumerate() {
        if i > 0 {
            out.push('&');
        }
        esc(k, &mut out);
        out.push('=');
        esc(v, &mut out);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_encoding_matches_go() {
        let c = Client::new("http://x/");
        let u = c.url(
            "a.b",
            &[
                ("limit", "100".into()),
                ("cursor", "a b/c+d".into()),
                ("actors", "x".into()),
                ("actors", "y".into()),
            ],
        );
        assert_eq!(
            u,
            "http://x/xrpc/a.b?actors=x&actors=y&cursor=a+b%2Fc%2Bd&limit=100"
        );
    }
}
