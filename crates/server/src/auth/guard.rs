//! Request guard: every API call needs a valid session, except a few
//! public endpoints; viewers may only read.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{Method, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use chrono::Duration;
use watchgrid_model::Role;

use super::{COOKIE, sessions};
use crate::error::ApiError;
use crate::state::AppState;

/// The signed-in user, available to handlers as an extension.
#[derive(Debug, Clone)]
pub struct CurrentUser {
    pub session_id: String,
    pub user_id: i64,
    pub username: String,
    pub role: Role,
}

pub fn require_admin(me: &CurrentUser) -> crate::error::ApiResult<()> {
    if me.role == Role::Admin { Ok(()) } else { Err(ApiError::forbidden("Only administrators can see this")) }
}

/// Paths (under `/api/v1`) reachable without a session.
const PUBLIC: [&str; 4] = ["/health", "/auth/login", "/auth/logout", "/auth/session"];

/// Writes a viewer may still do (their own sign-out, sessions, and
/// per-user notification read/unread; destructive bulk deletes are still
/// rejected as Admin-only inside `notifications::routes::bulk`).
fn viewer_may_write(path: &str) -> bool {
    path == "/auth/logout"
        || path.starts_with("/auth/sessions/")
        || path == "/notifications/read"
        || path == "/notifications/bulk"
}

pub fn cookie_token(req: &Request) -> Option<String> {
    req.headers().get_all(header::COOKIE).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(';')).find_map(|kv| {
        let (k, v) = kv.trim().split_once('=')?;
        (k == COOKIE && !v.is_empty()).then(|| v.to_string())
    })
}

pub async fn session_lifetime(state: &AppState) -> Duration {
    let minutes = crate::settings::load_app(&state.db, state.bind).await.map(|s| s.auth.session_timeout_minutes).unwrap_or(720);
    Duration::minutes(i64::from(minutes))
}

pub async fn require_session(State(state): State<AppState>, mut req: Request, next: Next) -> Response {
    // Mounted under /api/v1, so the path here is relative to it.
    let path = req.uri().path().to_string();
    if PUBLIC.contains(&path.as_str()) {
        return next.run(req).await;
    }
    let Some(token) = cookie_token(&req) else {
        return ApiError::unauthenticated().into_response();
    };
    let active = match sessions::find(&state.db, &token).await {
        Ok(Some(a)) => a,
        Ok(None) => return ApiError::unauthenticated().into_response(),
        Err(e) => return ApiError::internal(e).into_response(),
    };
    let writes = !matches!(*req.method(), Method::GET | Method::HEAD);
    if writes && active.role != Role::Admin && !viewer_may_write(&path) {
        return ApiError::forbidden("Viewers can't change anything").into_response();
    }
    // Sliding expiry, written at most once a minute, and reflected back to
    // the browser cookie so its Max-Age doesn't lag behind the database.
    let mut refreshed_cookie = None;
    if (chrono::Utc::now() - active.last_seen).num_seconds() >= 60 {
        let lifetime = session_lifetime(&state).await;
        match sessions::touch(&state.db, &active.session_id, lifetime).await {
            Ok(()) => {
                let peer = req.extensions().get::<ConnectInfo<SocketAddr>>().map_or(IpAddr::V4(Ipv4Addr::LOCALHOST), |ConnectInfo(a)| a.ip());
                let https = super::client_ip::via_https(peer, req.headers());
                refreshed_cookie = Some(super::routes::session_cookie(&token, lifetime.num_seconds(), https));
            }
            Err(e) => tracing::warn!("cannot refresh session: {e}"),
        }
    }
    req.extensions_mut().insert(CurrentUser { session_id: active.session_id, user_id: active.user_id, username: active.username, role: active.role });
    let mut resp = next.run(req).await;
    if let Some(cookie) = refreshed_cookie {
        resp.headers_mut().append(header::SET_COOKIE, cookie);
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewer_write_whitelist_covers_notification_read_state() {
        assert!(viewer_may_write("/auth/logout"));
        assert!(viewer_may_write("/auth/sessions/s-1"));
        assert!(viewer_may_write("/notifications/read"));
        assert!(viewer_may_write("/notifications/bulk"));
        assert!(!viewer_may_write("/notifications/test"));
        assert!(!viewer_may_write("/cameras"));
        assert!(!viewer_may_write("/settings"));
    }
}
