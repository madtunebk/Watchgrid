//! "Test connection" / "Test stream" from the camera form. They use the
//! same RTSP code as the supervisor, so a passing test means Watchgrid can
//! really connect. Stored passwords are used server-side only.

use std::time::{Duration, Instant};

use tokio::net::TcpStream;
use tokio::time::timeout;
use watchgrid_model::{ConnectionProbe, ConnectionTest, OnvifConfig, OnvifProbe, StreamProbe, StreamTest};

use super::{service, url_credentials, validate};
use crate::error::ApiResult;
use crate::rtsp::probe;
use crate::state::AppState;

const RTSP_PORT: u16 = 554;
const RTSPS_PORT: u16 = 322;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const STREAM_TIMEOUT: Duration = Duration::from_secs(12);
const MEASURE: Duration = Duration::from_secs(3);

/// First line only: some RTSP errors carry multi-line protocol dumps.
fn short(e: &str) -> String {
    e.lines().next().unwrap_or(e).trim().to_string()
}

fn url_host(url: &str) -> Option<String> {
    url::Url::parse(url.trim()).ok()?.host_str().map(str::to_ascii_lowercase)
}

fn matches_saved_host(url: &str, saved: &service::ConnectionInfo) -> bool {
    let Some(target) = url_host(url) else { return false };
    url_host(&saved.main_url).is_some_and(|h| h == target)
        || saved.sub_url.as_deref().and_then(url_host).is_some_and(|h| h == target)
}

/// Host and RTSP port to test: a port typed after the host wins, then the
/// main stream URL's port, then 554 (322 for rtsps).
fn target(host: &str, main_url: Option<&str>) -> (String, u16) {
    let host = host.trim();
    if host.parse::<std::net::IpAddr>().is_err() {
        let typed = match host.strip_prefix('[') {
            Some(v6) => v6.split_once("]:"),
            None => host.rsplit_once(':').filter(|(h, _)| !h.contains(':')),
        };
        if let Some((h, port)) = typed.and_then(|(h, p)| p.parse().ok().map(|p| (h, p))) {
            return (h.to_string(), port);
        }
    }
    let from_url = main_url
        .and_then(|u| url::Url::parse(&url_credentials::split(u).url).ok())
        .and_then(|u| match u.scheme() {
            "rtsp" => Some(u.port().unwrap_or(RTSP_PORT)),
            "rtsps" => Some(u.port().unwrap_or(RTSPS_PORT)),
            _ => None,
        });
    (host.trim_start_matches('[').trim_end_matches(']').to_string(), from_url.unwrap_or(RTSP_PORT))
}

pub async fn connection(req: ConnectionTest) -> ApiResult<ConnectionProbe> {
    let fail = |message: String| Ok(ConnectionProbe { ok: false, message, latency_ms: None, device: None });
    let raw = req.host.trim();
    if raw.is_empty() {
        return fail("Enter a host or IP address first".into());
    }
    if raw.contains("://") {
        return fail("Host must be a host name or IP address, without a scheme".into());
    }
    let (host, port) = target(raw, req.main_stream_url.as_deref());
    if port == 0 || !validate::host_ok(&host) {
        return fail("Host must be an IP address or a host name, e.g. 192.168.1.20 or camera.local".into());
    }
    let started = Instant::now();
    match timeout(CONNECT_TIMEOUT, TcpStream::connect((host.as_str(), port))).await {
        Err(_) => fail(format!("No answer from {host} on port {port} within 5 s")),
        Ok(Err(e)) => fail(format!("Cannot reach {host} on port {port}: {e}")),
        Ok(Ok(_)) => Ok(ConnectionProbe {
            ok: true,
            message: format!("RTSP port {port} is reachable. Use Test main stream to check the login."),
            latency_ms: Some(started.elapsed().as_millis() as u32),
            device: None,
        }),
    }
}

pub async fn stream(state: &AppState, req: StreamTest) -> ApiResult<StreamProbe> {
    let fail = |message: String| {
        Ok(StreamProbe { ok: false, message, codec: None, width: None, height: None, fps: None, audio_codec: None, latency_ms: None })
    };
    let split = url_credentials::split(&req.url);
    if !validate::url_with(&split.url, &["rtsp", "rtsps"]) {
        return fail("URL must be an rtsp:// or rtsps:// address with a host".into());
    }
    // Precedence: what the form sends, then credentials in the URL, then
    // (for an existing camera) what is stored — ONLY when the target URL
    // points to the camera's saved host (never send a saved password elsewhere).
    let stored = match req.camera_id.as_deref() {
        Some(id) => service::connection_info(&state.db, &state.credentials, id).await.ok().flatten(),
        None => None,
    };
    let explicit_password = req.password.filter(|p| !p.is_empty()).or(split.password);
    let stored_for_host = stored.as_ref().filter(|s| matches_saved_host(&split.url, s));
    if explicit_password.is_none()
        && let Some(s) = &stored
        && s.password.is_some()
        && stored_for_host.is_none()
    {
        return fail("Enter the password again: a saved password is only sent to the camera it was saved for".into());
    }
    let username = Some(req.username.trim().to_string())
        .filter(|u| !u.is_empty())
        .or(split.username)
        .or_else(|| stored_for_host.map(|s| s.username.clone()))
        .unwrap_or_default();
    let password = explicit_password.or_else(|| stored_for_host.and_then(|s| s.password.clone()));

    match timeout(STREAM_TIMEOUT, probe::probe(&split.url, &username, password.as_deref(), MEASURE)).await {
        Err(_) => fail("The camera did not deliver video within 12 s".into()),
        Ok(Err(e)) => fail(short(&e)),
        Ok(Ok(r)) => Ok(StreamProbe {
            ok: true,
            message: "Stream opened successfully".into(),
            codec: r.facts.video_codec.clone(),
            width: r.facts.width,
            height: r.facts.height,
            fps: Some(r.fps() as f32),
            audio_codec: r.facts.audio_codec.clone(),
            latency_ms: Some(r.connect_latency.as_millis() as u32),
        }),
    }
}

/// ONVIF device and event check. A blank password falls back to the one
/// stored for the camera with this ONVIF URL.
pub async fn onvif(state: &AppState, config: OnvifConfig) -> ApiResult<OnvifProbe> {
    let split = url_credentials::split(&config.url);
    let url = split.url;
    let onvif_fail = |message: &str| {
        Ok(OnvifProbe {
            ok: false,
            message: message.into(),
            event_topics: Vec::new(),
            detections: Vec::new(),
            delivery: None,
        })
    };
    if url.trim().starts_with("https://") {
        return onvif_fail("ONVIF over https:// isn't supported yet: use the camera's http:// ONVIF address");
    }
    if !validate::url_with(&url, &["http"]) {
        return onvif_fail("ONVIF URL must be an http:// address with a host, e.g. http://192.168.1.20/onvif/device_service");
    }
    let mut username = Some(config.username.trim().to_string())
        .filter(|u| !u.is_empty())
        .or(split.username)
        .unwrap_or_default();
    let mut password = config.password.filter(|p| !p.is_empty()).or(split.password);
    if !validate::login_ok(&username) || password.as_deref().is_some_and(|p| !validate::login_ok(p)) {
        return onvif_fail("Usernames and passwords can be at most 256 characters, without control characters");
    }
    if password.is_none()
        && let Some((stored_user, stored_pw)) = service::stored_onvif_login(state, &url).await?
    {
        if username.is_empty() {
            username = stored_user;
        }
        password = stored_pw;
    }
    // The saved camera with this address, if Watchgrid already pulls its events.
    let delivering = match super::repo::onvif_by_url(&state.db, &url).await? {
        Some((id, ..)) => state.onvif.delivering_since(&id),
        None => None,
    };
    Ok(crate::onvif::probe(&url, &username, password, delivering).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_line_errors_are_shortened() {
        assert_eq!(short("RTSP framing error: Unexpected RTSP response Response {\n  status: 400\n}"), "RTSP framing error: Unexpected RTSP response Response {");
    }

    #[test]
    fn tests_the_port_the_camera_uses() {
        let t = |host, url| target(host, url);
        assert_eq!(t("192.168.1.65", None), ("192.168.1.65".into(), 554));
        assert_eq!(t("192.168.1.65", Some("rtsp://192.168.1.65:8554/cam1")), ("192.168.1.65".into(), 8554));
        assert_eq!(t("192.168.1.65", Some("rtsp://admin:p%40ss@192.168.1.65/cam1")), ("192.168.1.65".into(), 554));
        assert_eq!(t("cam.local", Some("rtsps://cam.local/s")), ("cam.local".into(), 322));
        assert_eq!(t("192.168.1.65", Some("not a url")), ("192.168.1.65".into(), 554));
        // A port typed after the host wins.
        assert_eq!(t(" 192.168.1.65:8554 ", Some("rtsp://192.168.1.65/cam1")), ("192.168.1.65".into(), 8554));
        assert_eq!(t("[fe80::1]:8554", None), ("fe80::1".into(), 8554));
        assert_eq!(t("fe80::1", None), ("fe80::1".into(), 554));
    }

    #[test]
    fn saved_password_only_matches_saved_camera_host() {
        let info = service::ConnectionInfo {
            enabled: true,
            main_url: "rtsp://192.168.1.50:554/stream1".into(),
            sub_url: Some("rtsp://192.168.1.50:554/stream2".into()),
            username: "admin".into(),
            password: Some("secret".into()),
        };
        assert!(matches_saved_host("rtsp://192.168.1.50:8554/other", &info));
        assert!(!matches_saved_host("rtsp://192.168.1.99:554/stream1", &info));
        assert!(!matches_saved_host("rtsp://attacker.example:554/leak", &info));
    }

    #[tokio::test]
    async fn empty_host_is_reported_not_attempted() {
        let r = connection(ConnectionTest { host: " ".into(), username: String::new(), password: None, camera_id: None, main_stream_url: None }).await.unwrap();
        assert!(!r.ok);
    }

    #[tokio::test]
    async fn invalid_hosts_are_rejected_before_connecting() {
        for bad in ["rtsp://192.168.1.1", "192.168.1.999", "bad host!", "192.168.1.1:0"] {
            let r = connection(ConnectionTest { host: bad.into(), username: String::new(), password: None, camera_id: None, main_stream_url: None }).await.unwrap();
            assert!(!r.ok, "should reject {bad}");
        }
    }

    #[tokio::test]
    async fn unreachable_host_fails_cleanly() {
        // TEST-NET-1 is never routed.
        let r = connection(ConnectionTest { host: "192.0.2.1".into(), username: String::new(), password: None, camera_id: None, main_stream_url: None }).await.unwrap();
        assert!(!r.ok);
    }
}
