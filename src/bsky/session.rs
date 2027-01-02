//! A logged-in session for a long-lived process: lazy login, and one shared token refresh.
//!
//! Each login or refresh produces a new immutable [`Client`], so a token pair is replaced
//! all at once and requests already in flight keep the client they started with.

use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};

use futures_util::FutureExt;
use futures_util::future::{BoxFuture, Shared};
use tokio::time::{Instant, timeout_at};
use tracing::Instrument;

use super::client::{Client, Error, ErrorCode};

/// What `createSession` needs. Deliberately not `Debug`.
#[derive(Clone)]
pub struct Credentials {
    pub identifier: String,
    pub password: String,
}

/// Why a read through a [`Session`] failed. Apart from `Request`, the messages are fixed
/// text plus a known category, safe to show to a caller.
#[derive(Debug, Clone, thiserror::Error)]
pub enum SessionError {
    #[error("no usable Bluesky credentials")]
    Credentials,
    #[error("login failed ({0})")]
    Login(&'static str),
    #[error("session refresh failed ({0})")]
    Refresh(&'static str),
    #[error("the request exceeded its deadline")]
    Deadline,
    #[error(transparent)]
    Request(Error),
}

type Supplier = dyn Fn() -> Option<Credentials> + Send + Sync;
type Pending = Shared<BoxFuture<'static, Result<Arc<Client>, SessionError>>>;

#[derive(Default)]
struct Inner {
    current: Option<Arc<Client>>,
    /// The login or refresh every caller is waiting on.
    pending: Option<Pending>,
}

pub struct Session {
    base: String,
    credentials: Arc<Supplier>,
    inner: Arc<Mutex<Inner>>,
}

fn lock(inner: &Mutex<Inner>) -> MutexGuard<'_, Inner> {
    inner.lock().unwrap_or_else(|e| e.into_inner())
}

fn category(e: &Error) -> &'static str {
    match e {
        Error::Status { code, .. } => code.as_str(),
        Error::Transport(_) => "unreachable",
        _ => ErrorCode::Other.as_str(),
    }
}

impl Session {
    /// Nothing is read or sent until the first [`Session::read`]. `credentials` is called on
    /// a blocking thread for each login, so it may read files or a keyring.
    pub fn new(
        base: impl Into<String>,
        credentials: impl Fn() -> Option<Credentials> + Send + Sync + 'static,
    ) -> Session {
        Session {
            base: base.into(),
            credentials: Arc::new(credentials),
            inner: Arc::default(),
        }
    }

    /// Runs the read-only `op` with a logged-in client, all before `deadline`. If the PDS
    /// says the access token expired, refreshes it and runs `op` once more, from the start.
    /// Never pass an `op` that writes: a retry would repeat it.
    pub async fn read<T, F, Fut>(&self, deadline: Instant, op: F) -> Result<T, SessionError>
    where
        F: Fn(Arc<Client>) -> Fut,
        Fut: Future<Output = Result<T, Error>>,
    {
        timeout_at(deadline, async {
            let client = self.client().await?;
            match op(client.clone()).await {
                Err(e) if code_of(&e) == Some(ErrorCode::ExpiredToken) => {
                    let client = self.replace(&client).await?;
                    op(client).await.map_err(SessionError::Request)
                }
                Err(e) => {
                    if code_of(&e) == Some(ErrorCode::InvalidToken) {
                        self.forget(&client); // the next call logs in again
                    }
                    Err(SessionError::Request(e))
                }
                Ok(v) => Ok(v),
            }
        })
        .await
        .unwrap_or(Err(SessionError::Deadline))
    }

    /// The current client, logging in if there is none.
    async fn client(&self) -> Result<Arc<Client>, SessionError> {
        let pending = {
            let mut inner = lock(&self.inner);
            match (&inner.pending, &inner.current) {
                (Some(p), _) => p.clone(),
                (None, Some(c)) => return Ok(c.clone()),
                (None, None) => self.start(&mut inner, None),
            }
        };
        pending.await
    }

    /// A client newer than `expired`, refreshing only if nobody has already.
    async fn replace(&self, expired: &Arc<Client>) -> Result<Arc<Client>, SessionError> {
        let pending = {
            let mut inner = lock(&self.inner);
            match (&inner.pending, &inner.current) {
                (Some(p), _) => p.clone(),
                (None, Some(c)) if !Arc::ptr_eq(c, expired) => return Ok(c.clone()),
                (None, Some(_)) => self.start(&mut inner, Some(expired.clone())),
                (None, None) => self.start(&mut inner, None),
            }
        };
        pending.await
    }

    fn forget(&self, client: &Arc<Client>) {
        let mut inner = lock(&self.inner);
        if inner
            .current
            .as_ref()
            .is_some_and(|c| Arc::ptr_eq(c, client))
        {
            inner.current = None;
        }
    }

    /// Starts a login, or a refresh of `old`, on its own task: a caller that gives up must
    /// not cancel it, because the PDS may already have rotated the tokens.
    fn start(&self, inner: &mut Inner, old: Option<Arc<Client>>) -> Pending {
        let refreshing = old.is_some();
        let failed = move |category| {
            if refreshing {
                SessionError::Refresh(category)
            } else {
                SessionError::Login(category)
            }
        };
        let (base, credentials) = (self.base.clone(), self.credentials.clone());
        let attempt = tokio::spawn(
            async move {
                if let Some(old) = old {
                    return old.refreshed().await.map_err(|e| failed(category(&e)));
                }
                let creds = tokio::task::spawn_blocking(move || credentials())
                    .await
                    .ok()
                    .flatten()
                    .ok_or(SessionError::Credentials)?;
                let mut client = Client::new(&base);
                client
                    .login(&creds.identifier, &creds.password)
                    .await
                    .map_err(|e| failed(category(&e)))?;
                Ok(client)
            }
            .in_current_span(),
        );
        let state = self.inner.clone();
        let settle = tokio::spawn(async move {
            let result = attempt
                .await
                .unwrap_or_else(|_| Err(failed(ErrorCode::Other.as_str())))
                .map(Arc::new);
            let mut inner = lock(&state);
            inner.pending = None;
            match &result {
                Ok(c) => inner.current = Some(c.clone()),
                // A refresh token the PDS rejects is useless; after a network or server
                // failure the same pair may still work.
                Err(SessionError::Refresh(c)) if rejected(c) => inner.current = None,
                Err(_) => {}
            }
            result
        });
        let pending = async move {
            settle
                .await
                .unwrap_or_else(|_| Err(failed(ErrorCode::Other.as_str())))
        }
        .boxed()
        .shared();
        inner.pending = Some(pending.clone());
        pending
    }
}

fn code_of(e: &Error) -> Option<ErrorCode> {
    match e {
        Error::Status { code, .. } => Some(*code),
        _ => None,
    }
}

fn rejected(category: &str) -> bool {
    [
        ErrorCode::ExpiredToken,
        ErrorCode::InvalidToken,
        ErrorCode::AuthenticationRequired,
        ErrorCode::AccountTakedown,
    ]
    .iter()
    .any(|c| c.as_str() == category)
}
