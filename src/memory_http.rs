//! Optional private-memory authentication for the fixed HTTP reader.

use std::collections::HashMap;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, ready};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use http_body::{Body as HttpBody, Frame, SizeHint};
use obsidian_mcp::access::ReadScope;
use rmcp::transport::streamable_http_server::session::{
    SessionManager, local::LocalSessionManager,
};
use sha2::{Digest, Sha256};

const MAX_SESSIONS: usize = 1024;
const URL_ENV: &str = "OBSIDIAN_MEMORY_AUTHORIZER_URL";
const KEY_ENV: &str = "OBSIDIAN_MEMORY_KEY_FILE";

tokio::task_local! {
    pub static REQUEST_READ_SCOPE: ReadScope;
}

#[derive(Clone)]
pub struct Authorizer {
    url: reqwest::Url,
    key: Arc<str>,
    client: reqwest::Client,
    sessions: Arc<Mutex<HashMap<String, SessionBinding>>>,
}

struct SessionBinding {
    token: [u8; 32],
    policy: [u8; 32],
    expires_at: f64,
}

impl Authorizer {
    pub fn from_env() -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let url = std::env::var_os(URL_ENV)
            .map(std::ffi::OsString::into_string)
            .transpose()
            .map_err(|_| "private memory authorizer URL must be UTF-8")?;
        let key_file = std::env::var_os(KEY_ENV)
            .map(std::ffi::OsString::into_string)
            .transpose()
            .map_err(|_| "private memory key path must be UTF-8")?;
        let (url, key_file) = match (url, key_file) {
            (None, None) => return Ok(None),
            (Some(url), Some(key)) => (url, key),
            _ => return Err("private memory authorization needs both URL and key file".into()),
        };
        let url = reqwest::Url::parse(&url)?;
        if url.scheme() != "http"
            || !matches!(url.host_str(), Some("127.0.0.1" | "[::1]"))
            || !url.username().is_empty()
            || url.password().is_some()
            || url.path() != "/vault/memory/authorize"
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err("private memory authorizer must be the fixed loopback endpoint".into());
        }
        let path = Path::new(&key_file);
        let info = std::fs::symlink_metadata(path)?;
        if !path.is_absolute() || !info.is_file() || info.len() > 4096 {
            return Err("private memory key must be a regular absolute file".into());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if info.permissions().mode() & 0o037 != 0 {
                return Err("private memory key permissions are unsafe".into());
            }
        }
        let key = std::fs::read_to_string(path)?;
        let key = key.trim();
        if key.is_empty() || key.len() > 4096 || key.bytes().any(|b| b.is_ascii_control()) {
            return Err("private memory key is invalid".into());
        }
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_millis(300))
            .timeout(Duration::from_secs(2))
            .build()?;
        Ok(Some(Self {
            url,
            key: Arc::from(key),
            client,
            sessions: Default::default(),
        }))
    }

    async fn authorize(&self, token: &str) -> Result<ReadScope, StatusCode> {
        let body = serde_json::to_vec(&serde_json::json!({"version":1,"token":token}))
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let mut response = self
            .client
            .post(self.url.clone())
            .header("X-Vault-Key", self.key.as_ref())
            .header("Content-Type", "application/json")
            .body(body)
            .send()
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        if matches!(response.status().as_u16(), 401 | 403 | 404) {
            return Err(StatusCode::UNAUTHORIZED);
        }
        if !response.status().is_success() {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        if response.content_length().is_some_and(|size| size > 65536) {
            return Err(StatusCode::BAD_GATEWAY);
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| StatusCode::BAD_GATEWAY)?
        {
            if bytes.len() + chunk.len() > 65536 {
                return Err(StatusCode::BAD_GATEWAY);
            }
            bytes.extend_from_slice(&chunk);
        }
        let scope: ReadScope =
            serde_json::from_slice(&bytes).map_err(|_| StatusCode::BAD_GATEWAY)?;
        scope.validate().map_err(|_| StatusCode::UNAUTHORIZED)?;
        Ok(scope)
    }
}

fn grant_active(expires_at: f64) -> bool {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .is_ok_and(|now| now.as_secs_f64() < expires_at)
}

// Intermediaries can combine repeated fields into one comma-separated value.
fn single_header<'a>(headers: &'a HeaderMap, name: &'static str) -> Result<Option<&'a str>, ()> {
    let mut values = headers.get_all(name).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    let value = value.to_str().map_err(|_| ())?;
    if values.next().is_some() || value.is_empty() || value.contains(',') {
        return Err(());
    }
    Ok(Some(value))
}

fn digest(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

pub async fn middleware(
    State((authorizer, manager)): State<(Authorizer, Arc<LocalSessionManager>)>,
    request: Request,
    next: Next,
) -> Response {
    let token = single_header(request.headers(), "Authorization")
        .ok()
        .flatten()
        .and_then(|v| v.strip_prefix("Bearer "))
        .filter(|token| {
            !token.is_empty()
                && token.len() <= 8192
                && !token
                    .bytes()
                    .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
        });
    let Some(token) = token else {
        return (
            StatusCode::UNAUTHORIZED,
            "private memory requires a read grant",
        )
            .into_response();
    };
    let incoming = match single_header(request.headers(), "Mcp-Session-Id") {
        Ok(None) => None,
        Ok(Some(id)) if id.bytes().all(|byte| byte.is_ascii_graphic()) => Some(id.to_owned()),
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                "invalid private memory session header",
            )
                .into_response();
        }
    };
    let scope = match authorizer.authorize(token).await {
        Ok(scope) => scope,
        Err(status) => return (status, "private memory authorization failed").into_response(),
    };
    let token = digest(token.as_bytes());
    let policy = match serde_json::to_vec(&scope) {
        Ok(bytes) => digest(&bytes),
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    if let Some(id) = &incoming {
        let Ok(sessions) = authorizer.sessions.lock() else {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        };
        if !sessions.get(id).is_some_and(|binding| {
            binding.token == token && binding.policy == policy && grant_active(binding.expires_at)
        }) {
            return (StatusCode::NOT_FOUND, "unknown private memory session").into_response();
        }
    }
    let deleting = request.method() == axum::http::Method::DELETE;
    let expires_at = scope.expires_at;
    let response = REQUEST_READ_SCOPE.scope(scope, next.run(request)).await;
    if response.status().is_success() {
        if deleting && let Some(id) = &incoming {
            let Ok(mut sessions) = authorizer.sessions.lock() else {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            };
            sessions.remove(id);
        } else if incoming.is_none() {
            let id = response
                .headers()
                .get("Mcp-Session-Id")
                .and_then(|v| v.to_str().ok());
            let binding = SessionBinding {
                token,
                policy,
                expires_at,
            };
            if let Err(status) =
                bind_session(&manager, &authorizer.sessions, id, binding, MAX_SESSIONS).await
            {
                return status.into_response();
            }
        }
    }
    if !grant_active(expires_at) {
        return (
            StatusCode::UNAUTHORIZED,
            "private memory authorization failed",
        )
            .into_response();
    }
    response.map(|inner| Body::new(PrivateBody { inner, expires_at }))
}

async fn bind_session(
    manager: &LocalSessionManager,
    bindings: &Mutex<HashMap<String, SessionBinding>>,
    id: Option<&str>,
    binding: SessionBinding,
    limit: usize,
) -> Result<(), StatusCode> {
    // Only RMCP knows whether this request created a legacy session.
    // Stateless responses have no session ID and never consume a slot.
    let Some(id) = id else {
        return Ok(());
    };
    let result = async {
        let expired: Vec<_> = bindings
            .lock()
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
            .extract_if(|_, entry| !grant_active(entry.expires_at))
            .map(|(id, _)| id)
            .collect();
        for expired_id in expired {
            close_session(manager, &expired_id).await;
        }

        // Idle SDK sessions may have stopped independently of the grant. Keep
        // the live-set check and final slot assignment in one critical section.
        let live = manager.sessions.read().await;
        let mut bindings = bindings
            .lock()
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        bindings.retain(|id, _| live.contains_key(id.as_str()));
        if !grant_active(binding.expires_at) {
            return Err(StatusCode::UNAUTHORIZED);
        }
        if bindings.len() >= limit || !live.contains_key(id) {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        bindings.insert(id.to_owned(), binding);
        Ok(())
    }
    .await;
    if result.is_err() {
        close_session(manager, id).await;
    }
    result
}

async fn close_session(manager: &LocalSessionManager, id: &str) {
    if manager.close_session(&Arc::from(id)).await.is_err() {
        tracing::warn!("private memory session cleanup failed");
    }
}

struct PrivateBody {
    inner: Body,
    expires_at: f64,
}

impl HttpBody for PrivateBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        // A tool or replay stream can produce a frame long after the headers.
        // Check the original grant at handoff, including after backpressure.
        let frame = ready!(Pin::new(&mut self.inner).poll_frame(cx));
        if matches!(frame, Some(Ok(_))) && !grant_active(self.expires_at) {
            self.inner = Body::empty();
            return Poll::Ready(Some(Err(axum::Error::new("private memory grant expired"))));
        }
        Poll::Ready(frame)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{StreamExt, stream};

    #[tokio::test]
    async fn only_live_legacy_sessions_consume_private_capacity() {
        let manager = LocalSessionManager::default();
        let bindings = Mutex::new(HashMap::new());
        let binding = || SessionBinding {
            token: [1; 32],
            policy: [2; 32],
            expires_at: 4_000_000_000.0,
        };
        let (a, _a) = manager.create_session().await.unwrap();
        let (b, _b) = manager.create_session().await.unwrap();
        let (left, right) = tokio::join!(
            bind_session(&manager, &bindings, Some(&a), binding(), 1),
            bind_session(&manager, &bindings, Some(&b), binding(), 1),
        );
        let (active, refused) = match (left, right) {
            (Ok(()), Err(StatusCode::SERVICE_UNAVAILABLE)) => (a, b),
            (Err(StatusCode::SERVICE_UNAVAILABLE), Ok(())) => (b, a),
            results => panic!("expected exactly one admitted session, got {results:?}"),
        };
        assert!(manager.has_session(&active).await.unwrap());
        assert!(!manager.has_session(&refused).await.unwrap());
        bind_session(&manager, &bindings, None, binding(), 1)
            .await
            .unwrap();
        assert_eq!(bindings.lock().unwrap().len(), 1);

        // A live grant can outlast an idle SDK session, and vice versa.
        manager.close_session(&active).await.unwrap();
        let (next, _next) = manager.create_session().await.unwrap();
        bind_session(&manager, &bindings, Some(&next), binding(), 1)
            .await
            .unwrap();
        bindings
            .lock()
            .unwrap()
            .get_mut(next.as_ref())
            .unwrap()
            .expires_at = 0.0;
        let (last, _last) = manager.create_session().await.unwrap();
        bind_session(&manager, &bindings, Some(&last), binding(), 1)
            .await
            .unwrap();
        assert!(!manager.has_session(&next).await.unwrap());
        assert!(manager.has_session(&last).await.unwrap());
        assert_eq!(bindings.lock().unwrap().len(), 1);

        let (late, _late) = manager.create_session().await.unwrap();
        let expired = SessionBinding {
            expires_at: 0.0,
            ..binding()
        };
        assert_eq!(
            bind_session(&manager, &bindings, Some(&late), expired, 1).await,
            Err(StatusCode::UNAUTHORIZED)
        );
        assert!(!manager.has_session(&late).await.unwrap());
        manager.close_session(&last).await.unwrap();
    }

    async fn frame(body: &mut PrivateBody) -> Option<Result<Frame<Bytes>, axum::Error>> {
        std::future::poll_fn(|cx| Pin::new(&mut *body).poll_frame(cx)).await
    }

    #[tokio::test]
    async fn expiry_blocks_the_first_delayed_frame_and_later_buffered_frames() {
        for release_first in [false, true] {
            let (send, receive) = tokio::sync::oneshot::channel();
            let stream =
                stream::once(async move { Ok::<_, std::io::Error>(receive.await.unwrap()) })
                    .chain(stream::iter([Ok(Bytes::from_static(b"buffered"))]));
            let mut body = PrivateBody {
                inner: Body::from_stream(stream),
                expires_at: 4_000_000_000.0,
            };
            let mut cx = Context::from_waker(std::task::Waker::noop());
            assert!(Pin::new(&mut body).poll_frame(&mut cx).is_pending());
            send.send(Bytes::from_static(b"delayed")).unwrap();
            if release_first {
                let first = frame(&mut body).await.unwrap().unwrap();
                assert_eq!(first.into_data().unwrap(), "delayed");
            }
            body.expires_at = 0.0;
            assert!(frame(&mut body).await.unwrap().is_err());
            assert!(frame(&mut body).await.is_none());
        }
    }
}
