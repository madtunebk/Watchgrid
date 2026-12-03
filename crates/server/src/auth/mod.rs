//! Authentication and authorization.
//!
//! Users exist only through the CLI (`watchgrid user …`); the browser can
//! sign in and out, list sessions and revoke them — never create, delete
//! or reset users. Every API request except health/login/session needs a
//! valid session; viewers are read-only.

mod client_ip;
pub mod cli;
mod guard;
mod limiter;
mod password;
mod prompt;
mod routes;
mod sessions;
mod tokens;
mod users;
mod ws_sessions;

pub use guard::{CurrentUser, require_admin, require_session};
pub use limiter::LoginLimiter;
pub use routes::router;
pub use sessions::is_active as session_is_active;
pub use ws_sessions::{WsGuard, WsKind, WsRegistry, check_origin as check_ws_origin};

/// Name of the session cookie.
pub const COOKIE: &str = "wg_session";

#[cfg(test)]
mod tests;
