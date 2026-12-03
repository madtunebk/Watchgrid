//! WebSocket connection guard: Origin validation (against cross-site
//! WebSocket hijacking), per-user connection caps, and live revocation when
//! a session is signed out or revoked.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::http::{HeaderMap, header};
use tokio::sync::watch;

use crate::error::{ApiError, ApiResult};

const MAX_PUSH_PER_USER: usize = 16;
const MAX_LIVE_PER_USER: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WsKind {
    Push,
    Live,
}

impl WsKind {
    fn limit(self) -> usize {
        match self {
            Self::Push => MAX_PUSH_PER_USER,
            Self::Live => MAX_LIVE_PER_USER,
        }
    }
}

/// Reject cross-origin WebSocket upgrades (RFC 6455 §10.2). Browsers always
/// send `Origin` on WebSocket upgrades; it must match the request's `Host`.
pub fn check_origin(headers: &HeaderMap) -> ApiResult<()> {
    if origin_matches_host(headers) {
        Ok(())
    } else {
        Err(ApiError::forbidden("WebSocket origin not allowed"))
    }
}

fn origin_matches_host(headers: &HeaderMap) -> bool {
    let Some(origin_raw) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let Some(host_raw) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let Ok(origin) = url::Url::parse(origin_raw) else {
        return false;
    };
    if !matches!(origin.scheme(), "http" | "https") || origin.host_str().is_none() {
        return false;
    }
    // Parse `Host` as an authority so IPv4, IPv6 brackets, case-folding, and
    // explicit ports are handled identically to `Origin`.
    let Ok(host) = url::Url::parse(&format!("http://{host_raw}")) else {
        return false;
    };
    if host.host_str().is_none() || !host.username().is_empty() || host.password().is_some() || host.path() != "/" || host.query().is_some() || host.fragment().is_some() {
        return false;
    }
    if origin.host_str() != host.host_str() {
        return false;
    }
    match host.port() {
        Some(port) => origin.port_or_known_default() == Some(port),
        // No explicit port in Host (standard 80/443 or nginx `Host $host`).
        None => origin.port().is_none(),
    }
}

struct Entry {
    user_id: i64,
    session_id: String,
    kind: WsKind,
    stop: watch::Sender<bool>,
}

#[derive(Default)]
struct Inner {
    next_id: u64,
    conns: HashMap<u64, Entry>,
    counts: HashMap<(i64, WsKind), usize>,
}

#[derive(Default)]
pub struct WsRegistry(Mutex<Inner>);

impl WsRegistry {
    pub fn register(self: &Arc<Self>, user_id: i64, session_id: String, kind: WsKind) -> ApiResult<WsGuard> {
        let mut inner = self.0.lock().expect("ws registry lock");
        let count = inner.counts.get(&(user_id, kind)).copied().unwrap_or(0);
        if count >= kind.limit() {
            return Err(ApiError::too_many("Too many open live connections"));
        }
        inner.next_id = inner.next_id.wrapping_add(1);
        let id = inner.next_id;
        let (stop, rx) = watch::channel(false);
        inner.conns.insert(id, Entry { user_id, session_id: session_id.clone(), kind, stop });
        *inner.counts.entry((user_id, kind)).or_insert(0) += 1;
        Ok(WsGuard { registry: Arc::clone(self), id, session_id, rx })
    }

    pub fn revoke_session(&self, session_id: &str) {
        let inner = self.0.lock().expect("ws registry lock");
        for entry in inner.conns.values() {
            if entry.session_id == session_id {
                let _ = entry.stop.send(true);
            }
        }
    }

    #[allow(dead_code)]
    pub fn revoke_user(&self, user_id: i64) {
        let inner = self.0.lock().expect("ws registry lock");
        for entry in inner.conns.values() {
            if entry.user_id == user_id {
                let _ = entry.stop.send(true);
            }
        }
    }

    /// Close every active WebSocket (used on graceful server shutdown so
    /// Axum does not hang waiting for browser connections).
    pub fn revoke_all(&self) {
        let inner = self.0.lock().expect("ws registry lock");
        for entry in inner.conns.values() {
            let _ = entry.stop.send(true);
        }
    }

    fn release(&self, id: u64) {
        let mut inner = self.0.lock().expect("ws registry lock");
        if let Some(entry) = inner.conns.remove(&id)
            && let Some(c) = inner.counts.get_mut(&(entry.user_id, entry.kind))
        {
            *c = c.saturating_sub(1);
            if *c == 0 {
                inner.counts.remove(&(entry.user_id, entry.kind));
            }
        }
    }
}

/// Active WebSocket registration; dropping releases the user's slot.
pub struct WsGuard {
    registry: Arc<WsRegistry>,
    id: u64,
    session_id: String,
    rx: watch::Receiver<bool>,
}

impl WsGuard {
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Resolves once the owning session or user is revoked.
    pub async fn revoked(&mut self) {
        loop {
            if *self.rx.borrow_and_update() {
                return;
            }
            if self.rx.changed().await.is_err() {
                return;
            }
        }
    }
}

impl Drop for WsGuard {
    fn drop(&mut self) {
        self.registry.release(self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(origin: Option<&str>, host: Option<&str>) -> HeaderMap {
        let mut h = HeaderMap::new();
        if let Some(o) = origin {
            h.insert(header::ORIGIN, HeaderValue::from_str(o).unwrap());
        }
        if let Some(ho) = host {
            h.insert(header::HOST, HeaderValue::from_str(ho).unwrap());
        }
        h
    }

    #[test]
    fn origin_validation_accepts_same_origin_and_rejects_cross_origin() {
        assert!(origin_matches_host(&headers(Some("http://192.168.1.50:8090"), Some("192.168.1.50:8090"))));
        assert!(origin_matches_host(&headers(Some("https://nvr.example.home"), Some("nvr.example.home"))));
        assert!(origin_matches_host(&headers(Some("https://NVR.example.home:443"), Some("nvr.example.home"))));
        assert!(origin_matches_host(&headers(Some("http://[::1]:8090"), Some("[::1]:8090"))));

        assert!(!origin_matches_host(&headers(None, Some("192.168.1.50:8090"))));
        assert!(!origin_matches_host(&headers(Some("null"), Some("192.168.1.50:8090"))));
        assert!(!origin_matches_host(&headers(Some("https://evil.example"), Some("nvr.example.home"))));
        assert!(!origin_matches_host(&headers(Some("http://192.168.1.50:9999"), Some("192.168.1.50:8090"))));
        assert!(!origin_matches_host(&headers(Some("http://nvr.example.home:8090"), Some("nvr.example.home"))));
        assert!(!origin_matches_host(&headers(Some("file:///etc/passwd"), Some("localhost"))));
    }

    #[tokio::test]
    async fn registry_enforces_limits_and_notifies_revocation() {
        let reg = Arc::new(WsRegistry::default());
        let mut guards = Vec::new();
        for i in 0..MAX_PUSH_PER_USER {
            guards.push(reg.register(1, format!("s-{i}"), WsKind::Push).unwrap());
        }
        assert!(reg.register(1, "s-extra".into(), WsKind::Push).is_err(), "per-user cap enforced");
        assert!(reg.register(2, "s-other".into(), WsKind::Push).is_ok(), "other user unaffected");

        let mut watched = guards.pop().unwrap();
        let sid = watched.session_id().to_string();
        reg.revoke_session(&sid);
        tokio::time::timeout(std::time::Duration::from_millis(50), watched.revoked()).await.expect("revoked immediately");
        drop(watched);
        assert!(reg.register(1, "s-reclaimed".into(), WsKind::Push).is_ok(), "drop frees slot");
    }
}
