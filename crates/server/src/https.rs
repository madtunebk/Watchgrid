//! Shared HTTP(S) client for outside services (exports, webhooks): rustls
//! with bundled roots (never the system's), one connection pool.

use std::sync::OnceLock;
use std::time::Duration;

/// Total timeout for short metadata/control HTTP calls (MKCOL, HEAD, DELETE, test).
pub const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);
/// Upper bound for streaming a recorded clip upload.
pub const UPLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);

pub fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
        reqwest::Client::builder()
            .user_agent("Watchgrid")
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(60))
            .build()
            .expect("HTTP client")
    })
}
